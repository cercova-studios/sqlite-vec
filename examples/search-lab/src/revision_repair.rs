use super::{
    Adapter, Corpus, Result, bounded, identifier, only, reject,
    source_span::{DigestCache, SourceSpan, stale_span},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    ops::Range,
    path::Path,
    sync::Arc,
};
use tokenizers::Tokenizer;

const TOKENS: usize = 128;
const SPANS: usize = 4;
const EDGE_HITS: i64 = 6;
const CANDIDATES: i64 = 12;
const PACKET_BYTES: usize = 16 * 1024;
const MAX_ALIASES: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Current,
    Compare,
}

impl Intent {
    fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Compare => "compare",
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    edge_corpus: String,
    claims: String,
    tokenizer: String,
    #[serde(skip)]
    registry: Arc<HashMap<i64, Claim>>,
    #[serde(skip)]
    counter: Option<Arc<Tokenizer>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    edge_id: i64,
    claim_id: String,
    subject: String,
    #[serde(default)]
    subject_aliases: Vec<String>,
    old: Anchor,
    approved: Anchor,
    approved_signature: Option<SignatureRange>,
    #[serde(skip)]
    match_terms: Vec<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Anchor {
    repository: String,
    revision: String,
    path: String,
    file_sha256: String,
    byte_start: usize,
    byte_end: usize,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SignatureRange {
    byte_start: usize,
    byte_end: usize,
}

fn query_tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(str::to_owned)
        .collect()
}

fn contains_token_seq(haystack: &[String], needle: &[String]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn valid_label(value: &str) -> Option<Vec<String>> {
    if value.trim().is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
        return None;
    }
    let tokens = query_tokens(value);
    (!tokens.is_empty()).then_some(tokens)
}

impl Claim {
    fn compile(&mut self, repository: &str) -> bool {
        if self.claim_id.trim().is_empty()
            || self.claim_id.len() > 256
            || self.subject_aliases.len() > MAX_ALIASES
            || !self.old.valid(repository)
            || !self.approved.valid(repository)
            || self.old.revision == self.approved.revision
            || self.approved_signature.is_some_and(|signature| {
                signature.byte_end <= signature.byte_start
                    || signature.byte_end - signature.byte_start > 4096
                    || signature.byte_end > self.approved.byte_start
            })
        {
            return false;
        }
        let Some(subject_tokens) = valid_label(&self.subject) else {
            return false;
        };
        let mut terms = Vec::with_capacity(1 + self.subject_aliases.len());
        terms.push(subject_tokens);
        for alias in &self.subject_aliases {
            let Some(tokens) = valid_label(alias) else {
                return false;
            };
            terms.push(tokens);
        }
        self.match_terms = terms;
        true
    }

    fn matches_query(&self, tokens: &[String]) -> bool {
        self.match_terms
            .iter()
            .any(|term| contains_token_seq(tokens, term))
    }
}

impl Anchor {
    fn valid(&self, repository: &str) -> bool {
        self.repository == repository
            && !self.revision.trim().is_empty()
            && self.revision.len() <= 512
            && self.path.len() <= 4096
            && !self.path.contains('\0')
            && !self.path.split('/').any(|p| matches!(p, "" | "." | ".."))
            && self.file_sha256.len() == 64
            && self
                .file_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && self.byte_end > self.byte_start
            && self.byte_end - self.byte_start <= 4096
    }

    fn is_within(&self, span: &SourceSpan) -> bool {
        self.repository == span.repository
            && self.revision == span.revision
            && self.path == span.path
            && self.file_sha256 == span.file_sha256
            && span.byte_start <= self.byte_start
            && self.byte_end <= span.byte_end
    }

    fn excerpt(
        &self,
        span: SourceSpan,
        body: &str,
        subject: &str,
        supersedes: Option<i64>,
    ) -> Result<Evidence> {
        if !self.is_within(&span) {
            return Err(stale_span());
        }
        let quote = body
            .get(self.byte_start - span.byte_start..self.byte_end - span.byte_start)
            .ok_or_else(stale_span)?;
        let label = match supersedes {
            Some(id) => format!("text:{} supersedes text:{id}", span.id),
            None => format!("text:{}", span.id),
        };
        Ok(Evidence {
            span,
            label: format!("[{label}] {subject}: "),
            body: quote.to_owned(),
            excerpt: Some(self.byte_start..self.byte_end),
            signature: None,
        })
    }
}

fn read_asset(path: &Path, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(reject(
            "configuration",
            "revision repair asset exceeds its byte limit",
        ));
    }
    Ok(bytes)
}

impl Config {
    pub(super) fn load(&mut self, parent: &Path, repository: &str) -> Result<()> {
        identifier(&self.edge_corpus)?;
        let bytes = read_asset(&parent.join(&self.claims), 1024 * 1024)?;
        let claims: Vec<Claim> = serde_json::from_slice(&bytes).map_err(|e| {
            reject(
                "configuration",
                format!("invalid revision repair claims: {e}"),
            )
        })?;
        if claims.is_empty() || claims.len() > 1024 {
            return Err(reject(
                "configuration",
                "configure 1 to 1024 verified revision claims",
            ));
        }
        let mut registry = HashMap::with_capacity(claims.len());
        for mut claim in claims {
            if !claim.compile(repository) || registry.insert(claim.edge_id, claim).is_some() {
                return Err(reject(
                    "configuration",
                    "invalid revision claim or duplicate edge ID",
                ));
            }
        }
        let mut ids = HashSet::new();
        if registry.values().any(|claim| !ids.insert(&claim.claim_id)) {
            return Err(reject("configuration", "revision claim IDs must be unique"));
        }
        let tokenizer = read_asset(&parent.join(&self.tokenizer), 32 * 1024 * 1024)?;
        let mut tokenizer = Tokenizer::from_bytes(tokenizer)
            .map_err(|e| reject("configuration", format!("invalid revision tokenizer: {e}")))?;
        tokenizer.with_truncation(None).map_err(|e| {
            reject(
                "configuration",
                format!("cannot disable tokenizer truncation: {e}"),
            )
        })?;
        tokenizer.with_padding(None);
        self.registry = Arc::new(registry);
        self.counter = Some(Arc::new(tokenizer));
        Ok(())
    }

    fn count(&self, packet: &str, encodes: &mut usize) -> Result<usize> {
        if packet.is_empty() {
            return Ok(0);
        }
        *encodes += 1;
        self.counter
            .as_ref()
            .expect("loaded revision tokenizer")
            .encode(packet, false)
            .map(|encoding| encoding.len())
            .map_err(|e| reject("tokenizer_error", e.to_string()))
    }

    fn fit_tokens(&self, packet: &str, encodes: &mut usize) -> Result<Option<usize>> {
        if packet.len() > PACKET_BYTES {
            return Ok(None);
        }
        let tokens = self.count(packet, encodes)?;
        Ok((tokens <= TOKENS).then_some(tokens))
    }
}

pub(super) fn limits() -> Value {
    json!({"packet_tokens": TOKENS, "spans": SPANS, "branch_candidates": CANDIDATES,
           "edge_hits": EDGE_HITS, "packet_bytes": PACKET_BYTES})
}

pub(super) fn edge_corpus<'a>(
    corpora: &'a [(String, Corpus)],
    name: &str,
    corpus: &Corpus,
    config: &Config,
) -> Result<&'a Corpus> {
    corpora
        .iter()
        .find(|(n, c)| {
            n == &config.edge_corpus
                && n != name
                && c.tenant == corpus.tenant
                && c.as_of == corpus.as_of
                && c.dimensions == corpus.dimensions
        })
        .map(|(_, c)| c)
        .ok_or_else(|| {
            reject(
                "configuration",
                "revision edge corpus must be separate and match scope and dimensions",
            )
        })
}

#[derive(Clone)]
struct Evidence {
    span: SourceSpan,
    label: String,
    body: String,
    excerpt: Option<Range<usize>>,
    signature: Option<(SignatureRange, String)>,
}

impl Evidence {
    fn full(span: SourceSpan, body: String, supersedes: Option<i64>) -> Self {
        let label = match supersedes {
            Some(id) => format!("[text:{} supersedes text:{id}] ", span.id),
            None => format!("[text:{}] ", span.id),
        };
        Self {
            span,
            label,
            body,
            excerpt: None,
            signature: None,
        }
    }

    fn as_result(&self) -> Value {
        let mut value = json!({"id": self.span.id, "span": self.span});
        if let Some(range) = &self.excerpt {
            value["excerpt"] = json!({"byte_start": range.start, "byte_end": range.end});
        }
        if let Some((range, _)) = &self.signature {
            value["signature"] = json!(range);
        }
        value
    }
}

fn render(evidence: &[Evidence]) -> String {
    let mut packet = String::new();
    for (index, item) in evidence.iter().enumerate() {
        if index != 0 {
            packet.push_str("\n\n");
        }
        packet.push_str(&item.label);
        if let Some((_, text)) = &item.signature {
            packet.push_str(text);
            packet.push('\n');
        }
        packet.push_str(&item.body);
    }
    packet
}

fn ids(result: &Value) -> impl Iterator<Item = i64> + Clone + '_ {
    result["rows"]
        .as_array()
        .expect("search rows")
        .iter()
        .map(|row| row["id"].as_i64().expect("document ID"))
}

struct Edge {
    id: i64,
    src: i64,
    dst: i64,
}

struct MatchedClaim<'a> {
    link: &'a Edge,
    claim: &'a Claim,
    old_positions: Vec<usize>,
    approved_positions: Vec<usize>,
}

struct ParsedArgs {
    intent: Intent,
    evictable: HashSet<i64>,
    q_tokens: Vec<String>,
    enrich_signature: bool,
}

fn parse_args(args: &Map<String, Value>) -> Result<ParsedArgs> {
    only(
        args,
        &[
            "preset",
            "mode",
            "text",
            "vector",
            "embedding_id",
            "candidates",
            "limit",
            "revision_intent",
            "evictable_span_ids",
            "enrich_signature",
        ],
        "unknown revision_repair argument",
    )?;
    if args.get("mode").is_some_and(|v| v != "hybrid") {
        return Err(reject(
            "invalid_input",
            "revision_repair requires hybrid mode",
        ));
    }
    let intent = match args.get("revision_intent").and_then(Value::as_str) {
        Some("current") => Intent::Current,
        Some("compare") => Intent::Compare,
        _ => {
            return Err(reject(
                "invalid_input",
                "revision_repair requires revision_intent set to current or compare",
            ));
        }
    };
    let mut evictable = HashSet::new();
    if let Some(value) = args.get("evictable_span_ids") {
        if intent != Intent::Compare {
            return Err(reject(
                "invalid_input",
                "evictable_span_ids is only allowed when revision_intent is compare",
            ));
        }
        let arr = value
            .as_array()
            .filter(|a| a.len() <= SPANS)
            .ok_or_else(|| {
                reject(
                    "invalid_input",
                    "evictable_span_ids must be an array of at most 4 span IDs",
                )
            })?;
        for entry in arr {
            let id = entry.as_i64().ok_or_else(|| {
                reject("invalid_input", "evictable_span_ids must contain integers")
            })?;
            if !evictable.insert(id) {
                return Err(reject(
                    "invalid_input",
                    "evictable_span_ids must be unique",
                ));
            }
        }
    }
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.len() <= 2048)
        .ok_or_else(|| reject("invalid_input", "hybrid search requires text"))?;
    bounded(args, "candidates", CANDIDATES, CANDIDATES, CANDIDATES)?;
    bounded(args, "limit", SPANS as i64, SPANS as i64, SPANS as i64)?;
    let enrich_signature = match args.get("enrich_signature") {
        Some(value) => value
            .as_bool()
            .ok_or_else(|| reject("invalid_input", "enrich_signature must be a boolean"))?,
        None => false,
    };
    Ok(ParsedArgs {
        intent,
        evictable,
        q_tokens: query_tokens(text),
        enrich_signature,
    })
}

fn match_claims<'a>(
    config: &'a Config,
    links: &'a [Edge],
    packed: &[Evidence],
    q_tokens: &[String],
    intent: Intent,
) -> Vec<MatchedClaim<'a>> {
    let mut matched = Vec::new();
    for link in links {
        let Some(claim) = config.registry.get(&link.id) else {
            continue;
        };
        if !claim.matches_query(q_tokens) {
            continue;
        }
        let old_positions: Vec<usize> = packed
            .iter()
            .enumerate()
            .filter(|(_, item)| claim.old.is_within(&item.span))
            .map(|(idx, _)| idx)
            .collect();
        let approved_positions: Vec<usize> = packed
            .iter()
            .enumerate()
            .filter(|(_, item)| claim.approved.is_within(&item.span))
            .map(|(idx, _)| idx)
            .collect();
        let qualifies = match intent {
            Intent::Current => !old_positions.is_empty() && approved_positions.is_empty(),
            Intent::Compare => !old_positions.is_empty() || !approved_positions.is_empty(),
        };
        if qualifies {
            matched.push(MatchedClaim {
                link,
                claim,
                old_positions,
                approved_positions,
            });
        }
    }
    matched
}

fn build_replaced_current(
    packed: &[Evidence],
    old_positions: &[usize],
    replacement: Evidence,
) -> Vec<Evidence> {
    let first = old_positions[0];
    let mut out = Vec::with_capacity(packed.len());
    for (idx, item) in packed.iter().enumerate() {
        if idx == first {
            out.push(replacement.clone());
        } else if !old_positions.contains(&idx) {
            out.push(item.clone());
        }
    }
    out
}

fn build_compare_packet(
    packed: &[Evidence],
    matched_positions: &[usize],
    evicted: &[usize],
    old_ev: &Evidence,
    approved_ev: &Evidence,
) -> Vec<Evidence> {
    let first = matched_positions[0];
    let mut out = Vec::with_capacity(packed.len() + 1);
    for (idx, item) in packed.iter().enumerate() {
        if idx == first {
            out.push(old_ev.clone());
            out.push(approved_ev.clone());
        } else if !matched_positions.contains(&idx) && !evicted.contains(&idx) {
            out.push(item.clone());
        }
    }
    out
}

struct RepairOutcome {
    packed: Vec<Evidence>,
    tokens: usize,
    status: Value,
}

impl Adapter {
    pub(super) fn search_revisions(
        &self,
        name: &str,
        corpus: &Corpus,
        args: &Map<String, Value>,
    ) -> Result<Value> {
        let config = corpus.revision_repair.as_ref().ok_or_else(|| {
            reject(
                "preset_unavailable",
                "configure revision_repair for this corpus",
            )
        })?;
        let parsed = parse_args(args)?;
        let edges = edge_corpus(&self.corpora, name, corpus, config)?;
        self.check_corpus_size(edges)?;

        let mut base_query = args.clone();
        base_query.remove("preset");
        base_query.remove("revision_intent");
        base_query.remove("evictable_span_ids");
        base_query.remove("enrich_signature");
        base_query.insert("candidates".into(), json!(CANDIDATES));
        base_query.insert("limit".into(), json!(SPANS));
        let base = self.search(corpus, &base_query, &mut None)?;

        let mut edge_query = base_query;
        edge_query.insert("limit".into(), json!(EDGE_HITS));
        // Stored embedding IDs belong to the document corpus, even when querying the edge index.
        if edge_query.contains_key("embedding_id") {
            let bytes = self.vector(corpus, args)?;
            let coordinates: Vec<_> = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(f32::from_ne_bytes)
                .collect();
            edge_query.remove("embedding_id");
            edge_query.insert("vector".into(), json!(coordinates));
        }
        let hits = self.search(edges, &edge_query, &mut None)?;
        let links = self.revision_links(edges, ids(&hits))?;

        let candidates: Vec<i64> = ids(&base).collect();
        let files = corpus
            .source_spans
            .as_ref()
            .expect("configured source spans");
        let mut digests = DigestCache::default();
        let mut packet_encodes = 0usize;
        let mut fetched = Vec::with_capacity(candidates.len());
        let mut packed = Vec::with_capacity(SPANS);
        let mut packed_tokens = 0usize;
        for &id in &candidates {
            let item = self.read_span_cached(
                name,
                corpus,
                files,
                id,
                Some(&mut digests),
                |span, body| {
                    Ok((body.len() <= PACKET_BYTES)
                        .then(|| Evidence::full(span, body.to_owned(), None)))
                },
            )?;
            if let Some(item) = item {
                packed.push(item.clone());
                fetched.push(item);
                if let Some(tokens) = config.fit_tokens(&render(&packed), &mut packet_encodes)? {
                    packed_tokens = tokens;
                } else {
                    packed.pop();
                }
            }
        }
        let skipped = candidates.len() - packed.len();
        let mut outcome = self.repair_packet(
            name,
            corpus,
            config,
            &parsed,
            &links,
            &fetched,
            packed,
            packed_tokens,
            &mut digests,
            &mut packet_encodes,
        )?;
        outcome.status["bytes_hashed"] = json!(digests.bytes_hashed);
        outcome.status["packet_encodes"] = json!(packet_encodes);

        let packet = render(&outcome.packed);
        let rows: Vec<_> = outcome.packed.iter().map(Evidence::as_result).collect();
        let action = outcome.status["action"].as_str().unwrap_or("");
        let truncated = skipped != 0 || matches!(action, "dropped_old" | "comparison_incomplete");
        Ok(json!({
            "preset": "revision_repair",
            "mode": "hybrid",
            "rows": rows,
            "returned": rows.len(),
            "packet": packet,
            "packet_tokens": outcome.tokens,
            "candidate_ids": candidates,
            "edge_hit_ids": links.iter().map(|edge| edge.id).collect::<Vec<_>>(),
            "revision_repair": outcome.status,
            "truncated": truncated,
            "complete": !truncated,
            "approximation": false,
            "completeness_domain": "revision_evidence_shortlist"
        }))
    }

    fn revision_links(&self, corpus: &Corpus, ids: impl Iterator<Item = i64>) -> Result<Vec<Edge>> {
        let sql = format!(
            "select src,dst from {} where id=? limit 2",
            identifier(&corpus.edges)?
        );
        let mut statement = self.db.prepare(&sql)?;
        ids.map(|id| {
            let mut rows = statement.query([id])?;
            let row = rows
                .next()?
                .ok_or_else(|| reject("schema_error", "edge hit has no link row"))?;
            let link = Edge {
                id,
                src: row.get(0)?,
                dst: row.get(1)?,
            };
            if rows.next()?.is_some() {
                return Err(reject("schema_error", "edge hit has multiple link rows"));
            }
            Ok(link)
        })
        .collect()
    }

    fn load_doc(
        &self,
        name: &str,
        corpus: &Corpus,
        fetched: &[Evidence],
        id: i64,
        digests: &mut DigestCache,
    ) -> Result<(SourceSpan, String, bool)> {
        if let Some(item) = fetched.iter().find(|item| item.span.id == id) {
            return Ok((item.span.clone(), item.body.clone(), false));
        }
        let files = corpus
            .source_spans
            .as_ref()
            .expect("configured source spans");
        let (span, body) =
            self.read_span_cached(name, corpus, files, id, Some(digests), |span, body| {
                Ok((span, body.to_owned()))
            })?;
        Ok((span, body, true))
    }

    #[allow(clippy::too_many_arguments)]
    fn repair_packet(
        &self,
        name: &str,
        corpus: &Corpus,
        config: &Config,
        parsed: &ParsedArgs,
        links: &[Edge],
        fetched: &[Evidence],
        packed: Vec<Evidence>,
        packed_tokens: usize,
        digests: &mut DigestCache,
        encodes: &mut usize,
    ) -> Result<RepairOutcome> {
        let matched = match_claims(config, links, &packed, &parsed.q_tokens, parsed.intent);
        if matched.is_empty() {
            return Ok(RepairOutcome {
                packed,
                tokens: packed_tokens,
                status: json!({
                    "intent": parsed.intent.as_str(),
                    "action": "unchanged",
                    "supplemental_fetch": false
                }),
            });
        }
        if matched.len() > 1 {
            return Ok(RepairOutcome {
                packed,
                tokens: packed_tokens,
                status: json!({
                    "intent": parsed.intent.as_str(),
                    "action": "ambiguous",
                    "supplemental_fetch": false
                }),
            });
        }
        let single = &matched[0];
        let mut outcome = match parsed.intent {
            Intent::Current => self.repair_current(
                name, corpus, config, single, fetched, packed, digests, encodes,
            ),
            Intent::Compare => self.repair_compare(
                name,
                corpus,
                config,
                single,
                &parsed.evictable,
                fetched,
                packed,
                packed_tokens,
                digests,
                encodes,
            ),
        }?;
        if parsed.enrich_signature
            && let Some(range) = single.claim.approved_signature
            && matches!(
                outcome.status["action"].as_str(),
                Some("replaced" | "paired")
            )
        {
            self.enrich_approval(
                name,
                corpus,
                config,
                &single.claim.approved,
                range,
                &mut outcome,
                digests,
                encodes,
            )?;
        }
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    fn enrich_approval(
        &self,
        name: &str,
        corpus: &Corpus,
        config: &Config,
        anchor: &Anchor,
        range: SignatureRange,
        outcome: &mut RepairOutcome,
        digests: &mut DigestCache,
        encodes: &mut usize,
    ) -> Result<()> {
        let Some(index) = outcome
            .packed
            .iter()
            .position(|item| anchor.is_within(&item.span))
        else {
            return Ok(());
        };
        let approved = &outcome.packed[index].span;
        if outcome.packed.iter().any(|item| {
            let bytes = item
                .excerpt
                .clone()
                .unwrap_or(item.span.byte_start..item.span.byte_end);
            item.span.revision == approved.revision
                && item.span.path == approved.path
                && item.span.file_sha256 == approved.file_sha256
                && range.byte_start < bytes.end
                && bytes.start < range.byte_end
        }) {
            return Ok(());
        }
        let files = corpus
            .source_spans
            .as_ref()
            .expect("configured source spans");
        let text = self.read_span_with_source(
            name,
            corpus,
            files,
            approved.id,
            Some(digests),
            |span, _, content| {
                if &span != approved {
                    return Err(stale_span());
                }
                content
                    .get(range.byte_start..range.byte_end)
                    .and_then(|bytes| std::str::from_utf8(bytes).ok())
                    .filter(|text| !text.trim().is_empty())
                    .map(str::to_owned)
                    .ok_or_else(stale_span)
            },
        )?;
        outcome.packed[index].signature = Some((range, text));
        if let Some(tokens) = config.fit_tokens(&render(&outcome.packed), encodes)? {
            outcome.tokens = tokens;
        } else {
            outcome.packed[index].signature = None;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn repair_current(
        &self,
        name: &str,
        corpus: &Corpus,
        config: &Config,
        m: &MatchedClaim<'_>,
        fetched: &[Evidence],
        packed: Vec<Evidence>,
        digests: &mut DigestCache,
        encodes: &mut usize,
    ) -> Result<RepairOutcome> {
        let old_id = packed[m.old_positions[0]].span.id;
        let (app_span, app_body, supplemental) =
            self.load_doc(name, corpus, fetched, m.link.dst, digests)?;
        if !m.claim.approved.is_within(&app_span) {
            return Err(stale_span());
        }
        let full = Evidence::full(app_span.clone(), app_body.clone(), Some(old_id));
        let excerpt =
            m.claim
                .approved
                .excerpt(app_span, &app_body, &m.claim.subject, Some(old_id))?;

        for (form, candidate_ev) in [("full", full), ("excerpt", excerpt)] {
            let candidate = build_replaced_current(&packed, &m.old_positions, candidate_ev);
            if candidate.len() <= SPANS
                && let Some(tokens) = config.fit_tokens(&render(&candidate), encodes)?
            {
                return Ok(RepairOutcome {
                    packed: candidate,
                    tokens,
                    status: json!({
                        "intent": "current",
                        "action": "replaced",
                        "approved_form": form,
                        "claim_id": m.claim.claim_id,
                        "supplemental_fetch": supplemental
                    }),
                });
            }
        }

        let dropped: Vec<Evidence> = packed
            .into_iter()
            .enumerate()
            .filter(|(idx, _)| !m.old_positions.contains(idx))
            .map(|(_, item)| item)
            .collect();
        let tokens = config.count(&render(&dropped), encodes)?;
        Ok(RepairOutcome {
            packed: dropped,
            tokens,
            status: json!({
                "intent": "current",
                "action": "dropped_old",
                "budget_outcome": "approved_overflow",
                "claim_id": m.claim.claim_id,
                "supplemental_fetch": supplemental
            }),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn repair_compare(
        &self,
        name: &str,
        corpus: &Corpus,
        config: &Config,
        m: &MatchedClaim<'_>,
        evictable: &HashSet<i64>,
        fetched: &[Evidence],
        packed: Vec<Evidence>,
        packed_tokens: usize,
        digests: &mut DigestCache,
        encodes: &mut usize,
    ) -> Result<RepairOutcome> {
        if !m.old_positions.is_empty() && !m.approved_positions.is_empty() {
            return Ok(RepairOutcome {
                packed,
                tokens: packed_tokens,
                status: json!({
                    "intent": "compare",
                    "action": "unchanged",
                    "claim_id": m.claim.claim_id,
                    "supplemental_fetch": false
                }),
            });
        }

        let (matched_positions, old_doc, approved_doc, supplemental) = if !m.old_positions.is_empty()
        {
            let first = &packed[m.old_positions[0]];
            let (app_span, app_body, supp) =
                self.load_doc(name, corpus, fetched, m.link.dst, digests)?;
            if !m.claim.approved.is_within(&app_span) {
                return Err(stale_span());
            }
            (
                &m.old_positions,
                (first.span.clone(), first.body.clone()),
                (app_span, app_body),
                supp,
            )
        } else {
            let first = &packed[m.approved_positions[0]];
            let (old_span, old_body, supp) =
                self.load_doc(name, corpus, fetched, m.link.src, digests)?;
            if !m.claim.old.is_within(&old_span) {
                return Err(stale_span());
            }
            (
                &m.approved_positions,
                (old_span, old_body),
                (first.span.clone(), first.body.clone()),
                supp,
            )
        };

        let old_id = old_doc.0.id;
        let old_full = Evidence::full(old_doc.0.clone(), old_doc.1.clone(), None);
        let old_excerpt = m
            .claim
            .old
            .excerpt(old_doc.0, &old_doc.1, &m.claim.subject, None)?;
        let app_full = Evidence::full(
            approved_doc.0.clone(),
            approved_doc.1.clone(),
            Some(old_id),
        );
        let app_excerpt = m.claim.approved.excerpt(
            approved_doc.0,
            &approved_doc.1,
            &m.claim.subject,
            Some(old_id),
        )?;

        let forms = [
            (&old_full, &app_full, "full", "full"),
            (&old_excerpt, &app_full, "excerpt", "full"),
            (&old_excerpt, &app_excerpt, "excerpt", "excerpt"),
        ];

        // Evict marked base spans from lowest to highest base rank; never evict matched pair spans.
        let evictable_indices: Vec<usize> = packed
            .iter()
            .enumerate()
            .rev()
            .filter(|(idx, item)| {
                !matched_positions.contains(idx) && evictable.contains(&item.span.id)
            })
            .map(|(idx, _)| idx)
            .collect();

        for evict_count in 0..=evictable_indices.len() {
            let evicted = &evictable_indices[..evict_count];
            for &(old_ev, app_ev, old_form, app_form) in &forms {
                let candidate =
                    build_compare_packet(&packed, matched_positions, evicted, old_ev, app_ev);
                if candidate.len() <= SPANS
                    && let Some(tokens) = config.fit_tokens(&render(&candidate), encodes)?
                {
                    let evicted_ids: Vec<i64> =
                        evicted.iter().map(|&idx| packed[idx].span.id).collect();
                    return Ok(RepairOutcome {
                        packed: candidate,
                        tokens,
                        status: json!({
                            "intent": "compare",
                            "action": "paired",
                            "old_form": old_form,
                            "approved_form": app_form,
                            "evicted_span_ids": evicted_ids,
                            "claim_id": m.claim.claim_id,
                            "supplemental_fetch": supplemental
                        }),
                    });
                }
            }
        }

        Ok(RepairOutcome {
            packed,
            tokens: packed_tokens,
            status: json!({
                "intent": "compare",
                "action": "comparison_incomplete",
                "budget_outcome": "comparison_incomplete",
                "evicted_span_ids": [],
                "claim_id": m.claim.claim_id,
                "supplemental_fetch": supplemental
            }),
        })
    }
}
