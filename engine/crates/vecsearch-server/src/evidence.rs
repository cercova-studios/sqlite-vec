use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, atomic::AtomicBool};
use vecsearch_core::Engine;
use vecsearch_dsl::{
    DslError, Hit, OutputFormat, Query, RenderOptions, SearchRequest, SearchResponse, TermsQuery,
    render_search,
};

pub fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Citation {
    pub index: String,
    pub id: String,
    pub revision: String,
    pub path: String,
    pub file_sha256: String,
    pub span_sha256: String,
    pub byte_start: usize,
    pub byte_end: usize,
    pub line_start: usize,
    pub line_end: usize,
}

pub(crate) fn stale() -> DslError {
    DslError::Conflict {
        reason: "stale or invalid code citation".into(),
        hint: "search the current index again".into(),
    }
}

impl Citation {
    fn check(&self) -> String {
        digest(&serde_json::to_string(self).expect("serialize citation"))
    }
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Locator {
    Full(Citation),
    Compact {
        index: String,
        id: String,
        check: String,
    },
}

impl Locator {
    fn key(&self) -> (&str, &str) {
        match self {
            Self::Full(span) => (&span.index, &span.id),
            Self::Compact { index, id, .. } => (index, id),
        }
    }

    fn matches(&self, actual: &Citation) -> bool {
        match self {
            Self::Full(span) => span == actual,
            Self::Compact { check, .. } => *check == actual.check(),
        }
    }
}

pub(crate) fn checked(hit: &Hit) -> Result<(Citation, &str), DslError> {
    let doc = hit.source.as_ref().ok_or_else(stale)?;
    let span: Citation = serde_json::from_value(doc["code_span"].clone()).map_err(|_| stale())?;
    let body = doc["body"].as_str().ok_or_else(stale)?;
    if hit.index != span.index
        || hit.id != span.id
        || doc["code_id"] != hit.id
        || doc["path"] != span.path
        || body.is_empty()
        || body.len() > 4096
        || span.line_start == 0
        || span.line_end.checked_sub(span.line_start) != Some(body.lines().count() - 1)
        || span.byte_end.checked_sub(span.byte_start) != Some(body.len())
        || span.span_sha256 != digest(body)
    {
        return Err(stale());
    }
    Ok((span, body))
}

fn coverage(resp: &SearchResponse, req: &SearchRequest) -> Value {
    let total = resp.hits.total.value;
    let returned = resp.hits.hits.len();
    let truncated = (returned as u64) < total;
    let exhaustive = matches!(
        &req.query,
        None | Some(
            Query::MatchAll(_)
                | Query::Term(_)
                | Query::Terms(_)
                | Query::Range(_)
                | Query::Exists(_)
                | Query::Match(_)
                | Query::MultiMatch(_),
        )
    );
    let complete = exhaustive
        && req.knn.is_none()
        && resp.shards.total == 1
        && resp.shards.successful == 1
        && !truncated
        && !resp.timed_out
        && !resp.strategy.approximate
        && resp.hits.total.relation == "eq";
    json!({"returned":returned,"complete":complete,"truncated":truncated,"missing_ids":[]})
}

fn line_query<'a>(req: &'a SearchRequest, opts: &RenderOptions) -> Option<&'a str> {
    if opts.full
        || opts.fields.is_some()
        || req.source.is_some()
        || req.knn.is_some()
        || !req.aggs.is_empty()
        || req.rescore.is_some()
        || !req.sort.is_empty()
    {
        return None;
    }
    let Query::Match(fields) = req.query.as_ref()? else {
        return None;
    };
    let term = fields.get("body")?;
    let text = term.text();
    (term.fuzziness().is_none() && !text.is_empty() && !text.contains(char::is_whitespace))
        .then_some(text)
}

fn line_page(resp: &SearchResponse, req: &SearchRequest, needle: &str) -> Result<Value, DslError> {
    let mut hits = Vec::new();
    let mut citations = Vec::new();
    let mut coverage = coverage(resp, req);
    let folded = needle.to_ascii_lowercase();
    for hit in &resp.hits.hits {
        let (span, body) = checked(hit)?;
        let lines: Vec<_> = body
            .lines()
            .enumerate()
            .filter(|(_, text)| text.to_ascii_lowercase().contains(&folded))
            .map(|(offset, text)| (span.line_start + offset, text))
            .collect();
        // FTS can match the tokens in an identifier separately. Keep the
        // ranked span fetchable even when no literal line can be shown.
        if lines.is_empty() {
            coverage["complete"] = json!(false);
        }
        hits.push(json!({"path":span.path,"lines":lines}));
        citations.push(json!({"index":span.index,"id":span.id,"check":span.check()}));
    }
    Ok(
        json!({"hits":{"total":resp.hits.total,"hits":hits},"coverage":coverage,"citations":citations}),
    )
}

pub fn search(
    resp: &SearchResponse,
    req: &SearchRequest,
    opts: &RenderOptions,
) -> Result<(String, Value), DslError> {
    let is_code = |hit: &Hit| {
        hit.source
            .as_ref()
            .is_some_and(|doc| doc.get("code_span").is_some() && doc.get("code_id").is_some())
    };
    if let Some(needle) = line_query(req, opts)
        && !resp.hits.hits.is_empty()
        && resp.hits.hits.iter().all(is_code)
    {
        let page = line_page(resp, req, needle)?;
        return Ok((page.to_string(), page));
    }
    let mut citations = Vec::new();
    if matches!(
        req.source,
        None | Some(vecsearch_dsl::SourceFilter::Enabled(true))
    ) {
        for hit in &resp.hits.hits {
            if is_code(hit) {
                citations.push(checked(hit)?.0);
            }
        }
    }
    let mut data = serde_json::to_value(resp).expect("search response");
    data["coverage"] = coverage(resp, req);
    data["citations"] = json!(citations);
    let text = match opts.format {
        OutputFormat::Json => data.to_string(),
        OutputFormat::Toon => {
            let mut text = render_search(resp, opts);
            text.push_str(&format!("coverage: {}\n", data["coverage"]));
            if !citations.is_empty() {
                text.push_str(&format!("citations: {}\n", data["citations"]));
            }
            text
        }
    };
    Ok((text, data))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fetch {
    pub index: String,
    pub citations: Batch,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum Batch {
    Spans(Vec<Locator>),
    Files(Vec<crate::identifier::FileCitation>),
}

pub fn fetch(
    engine: &Engine,
    request: Fetch,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Value, DslError> {
    let Fetch { index, citations } = request;
    let citations = match citations {
        Batch::Files(files) => return crate::identifier::fetch(engine, &index, files, cancel),
        Batch::Spans(spans) => spans,
    };
    let mut ids = HashSet::new();
    if !(1..=64).contains(&citations.len())
        || citations
            .iter()
            .any(|c| c.key().0 != index || !ids.insert(c.key().1))
    {
        return Err(DslError::invalid(
            "expected 1 to 64 unique citations for this index",
            "pass citations from search",
        ));
    }
    // One terms search reads all requested spans from the same local snapshot.
    let values = citations
        .iter()
        .map(|c| Value::String(c.key().1.into()))
        .collect();
    let req = SearchRequest {
        query: Some(Query::Terms(TermsQuery(
            [("code_id".into(), values)].into(),
        ))),
        size: citations.len(),
        ..Default::default()
    };
    let result = engine.search(&index, &req, cancel)?;
    if result.shards.total != 1 || result.hits.total.value != result.hits.hits.len() as u64 {
        return Err(stale());
    }
    let mut hits: HashMap<_, _> = result
        .hits
        .hits
        .iter()
        .map(|h| (h.id.as_str(), h))
        .collect();
    let mut rows = Vec::new();
    let mut missing = Vec::new();
    for expected in &citations {
        let id = expected.key().1;
        let Some(hit) = hits.remove(id) else {
            missing.push(id);
            continue;
        };
        let (actual, body) = checked(hit)?;
        if !expected.matches(&actual) {
            return Err(stale());
        }
        rows.push(json!({"citation":actual,"body":body}));
    }
    if !hits.is_empty() {
        return Err(stale());
    }
    Ok(
        json!({"rows":rows,"coverage":{"requested":citations.len(),"returned":rows.len(),
        "complete":missing.is_empty(),"truncated":false,"missing_ids":missing}}),
    )
}
