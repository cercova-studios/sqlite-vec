use crate::fuzzy::{
    ExpandedToken, FuzzyLexicon, damerau_levenshtein, expand_query_tokens, tokenize_text,
};
use crate::ranking::{
    distance_to_score, exact_distance_f32, exact_distance_int8, fuse_rrf, passes_vector_cutoff,
    quantize_vec_int8, sort_scored_ids,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use vecsearch_dsl::{
    DslError, Fuzziness, Hit, HitsMeta, KnnQuery, Query, SearchRequest, SearchResponse, ShardStats,
    SourceFilter, StrategyMeta, TotalHits, VectorMetric,
};

const MAGIC: &[u8; 5] = b"VSNP\x01";
const VEC_MAGIC: &[u8; 5] = b"VVEC\x01";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VectorQuantization {
    Float32,
    Int8,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotVectorMeta {
    pub name: String,
    pub dim: usize,
    pub metric: VectorMetric,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub model_rev: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotMeta {
    pub index: String,
    pub public_fields: Vec<String>,
    pub text_fields: Vec<String>,
    pub keyword_fields: Vec<String>,
    #[serde(default)]
    pub vector_field: Option<SnapshotVectorMeta>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotDoc {
    pub doc_id: String,
    /// Strictly projected JSON object containing ONLY `meta.public_fields`.
    pub source: Value,
    /// Optional packed float32 dense vector matching `meta.vector_field`.
    pub vector: Option<Vec<f32>>,
}

/// Immutable single-shard public snapshot built natively from `LocalShard`
/// (stripping private fields, deleted docs, and write history) and readable
/// identically by native Rust tools and browser `vecsearch-wasm` workers.
#[derive(Debug, Clone, PartialEq)]
pub struct PublicSnapshot {
    pub meta: SnapshotMeta,
    pub docs: Vec<SnapshotDoc>,
}

impl PublicSnapshot {
    pub fn to_bytes(&self) -> Result<Vec<u8>, DslError> {
        let meta_bytes = serde_json::to_vec(&self.meta).map_err(|e| DslError::Storage {
            reason: format!("serialize snapshot meta: {e}"),
        })?;
        let expected_dim = self.meta.vector_field.as_ref().map(|v| v.dim).unwrap_or(0);
        let mut buf = Vec::with_capacity(
            MAGIC.len() + 8 + meta_bytes.len() + self.docs.len() * (128 + expected_dim * 4),
        );
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&(meta_bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(&meta_bytes);
        buf.extend_from_slice(&(self.docs.len() as u32).to_le_bytes());
        for d in &self.docs {
            let id_b = d.doc_id.as_bytes();
            buf.extend_from_slice(&(id_b.len() as u32).to_le_bytes());
            buf.extend_from_slice(id_b);
            let src_b = serde_json::to_vec(&d.source).map_err(|e| DslError::Storage {
                reason: format!("serialize snapshot doc '{}': {e}", d.doc_id),
            })?;
            buf.extend_from_slice(&(src_b.len() as u32).to_le_bytes());
            buf.extend_from_slice(&src_b);
            match &d.vector {
                Some(v) => {
                    if v.len() != expected_dim {
                        return Err(DslError::SpaceMismatch {
                            reason: format!(
                                "snapshot doc '{}' vector has {} dims, expected {}",
                                d.doc_id,
                                v.len(),
                                expected_dim
                            ),
                            hint: "ensure all exported vectors match the snapshot vector dimension"
                                .into(),
                        });
                    }
                    buf.extend_from_slice(&((v.len() * 4) as u32).to_le_bytes());
                    for &f in v {
                        buf.extend_from_slice(&f.to_le_bytes());
                    }
                }
                None => {
                    buf.extend_from_slice(&0u32.to_le_bytes());
                }
            }
        }
        Ok(buf)
    }

    /// Two-stage split serialization for mobile-first progressive loading:
    /// - `text_vsnap`: standard `VSNP\x01` snapshot with inline vectors stripped (~30-80 KiB gzip
    ///   for 1,000 docs) so exact and fuzzy search work immediately.
    /// - `vec_vvec`: compact `VVEC\x01` sidecar storing vectors as `Float32` or symmetric `Int8`
    ///   (~4x smaller) to stream in the background and attach via `SnapshotReader::attach_vectors_bytes`.
    pub fn to_split_bytes(&self, quant: VectorQuantization) -> Result<(Vec<u8>, Vec<u8>), DslError> {
        let Some(ref vmeta) = self.meta.vector_field else {
            return Err(DslError::invalid(
                "cannot split snapshot without a vector_field",
                "export with a mapped knn_vector field or use single-file to_bytes()",
            ));
        };
        let text_only = PublicSnapshot {
            meta: self.meta.clone(),
            docs: self
                .docs
                .iter()
                .map(|d| SnapshotDoc {
                    doc_id: d.doc_id.clone(),
                    source: d.source.clone(),
                    vector: None,
                })
                .collect(),
        };
        let text_bytes = text_only.to_bytes()?;

        let dim = vmeta.dim;
        let q_tag: u8 = match quant {
            VectorQuantization::Float32 => 0,
            VectorQuantization::Int8 => 1,
        };
        let per_doc = match quant {
            VectorQuantization::Float32 => 1 + dim * 4,
            VectorQuantization::Int8 => 1 + 4 + dim,
        };
        let mut vbuf = Vec::with_capacity(VEC_MAGIC.len() + 9 + self.docs.len() * per_doc);
        vbuf.extend_from_slice(VEC_MAGIC);
        vbuf.push(q_tag);
        vbuf.extend_from_slice(&(dim as u32).to_le_bytes());
        vbuf.extend_from_slice(&(self.docs.len() as u32).to_le_bytes());
        for d in &self.docs {
            match &d.vector {
                None => vbuf.push(0u8),
                Some(v) => {
                    if v.len() != dim {
                        return Err(DslError::SpaceMismatch {
                            reason: format!(
                                "snapshot doc '{}' vector has {} dims, expected {}",
                                d.doc_id,
                                v.len(),
                                dim
                            ),
                            hint: "ensure all exported vectors match the snapshot vector dimension"
                                .into(),
                        });
                    }
                    vbuf.push(1u8);
                    match quant {
                        VectorQuantization::Float32 => {
                            for &f in v {
                                vbuf.extend_from_slice(&f.to_le_bytes());
                            }
                        }
                        VectorQuantization::Int8 => {
                            let (scale, q) = quantize_vec_int8(v);
                            vbuf.extend_from_slice(&scale.to_le_bytes());
                            for b in q {
                                vbuf.push(b as u8);
                            }
                        }
                    }
                }
            }
        }
        Ok((text_bytes, vbuf))
    }

    pub fn from_bytes(raw: &[u8]) -> Result<Self, DslError> {
        if raw.len() < MAGIC.len() || &raw[..MAGIC.len()] != MAGIC {
            return Err(DslError::Storage {
                reason: "invalid public snapshot magic header (expected VSNP\\x01)".into(),
            });
        }
        let mut pos = MAGIC.len();
        let meta_len = read_u32(raw, &mut pos)? as usize;
        let meta_slice = read_slice(raw, &mut pos, meta_len)?;
        let meta: SnapshotMeta = serde_json::from_slice(meta_slice).map_err(|e| {
            DslError::Storage {
                reason: format!("corrupt snapshot meta JSON: {e}"),
            }
        })?;
        let doc_count = read_u32(raw, &mut pos)? as usize;
        let expected_dim = meta.vector_field.as_ref().map(|v| v.dim).unwrap_or(0);
        let mut docs = Vec::with_capacity(doc_count);
        for _ in 0..doc_count {
            let id_len = read_u32(raw, &mut pos)? as usize;
            let doc_id = String::from_utf8(read_slice(raw, &mut pos, id_len)?.to_vec()).map_err(
                |e| DslError::Storage {
                    reason: format!("corrupt snapshot doc_id UTF-8: {e}"),
                },
            )?;
            let src_len = read_u32(raw, &mut pos)? as usize;
            let source: Value =
                serde_json::from_slice(read_slice(raw, &mut pos, src_len)?).map_err(|e| {
                    DslError::Storage {
                        reason: format!("corrupt snapshot source JSON for '{doc_id}': {e}"),
                    }
                })?;
            let vec_bytes_len = read_u32(raw, &mut pos)? as usize;
            let vector = if vec_bytes_len == 0 {
                None
            } else {
                if vec_bytes_len != expected_dim * 4 {
                    return Err(DslError::Storage {
                        reason: format!(
                            "corrupt snapshot vector byte length {vec_bytes_len} for '{doc_id}'"
                        ),
                    });
                }
                let vslice = read_slice(raw, &mut pos, vec_bytes_len)?;
                let mut vec = Vec::with_capacity(expected_dim);
                for chunk in vslice.chunks_exact(4) {
                    vec.push(f32::from_le_bytes(chunk.try_into().unwrap()));
                }
                Some(vec)
            };
            docs.push(SnapshotDoc {
                doc_id,
                source,
                vector,
            });
        }
        Ok(Self { meta, docs })
    }
}

fn read_u32(raw: &[u8], pos: &mut usize) -> Result<u32, DslError> {
    if *pos + 4 > raw.len() {
        return Err(DslError::Storage {
            reason: "truncated snapshot (u32)".into(),
        });
    }
    let v = u32::from_le_bytes(raw[*pos..*pos + 4].try_into().unwrap());
    *pos += 4;
    Ok(v)
}

fn read_slice<'a>(raw: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8], DslError> {
    if *pos + len > raw.len() {
        return Err(DslError::Storage {
            reason: "truncated snapshot payload".into(),
        });
    }
    let s = &raw[*pos..*pos + len];
    *pos += len;
    Ok(s)
}

/// Ergonomic palette query accepted identically by native tools and the
/// `rsnair.tech` browser worker (`/` search palette).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PaletteQuery {
    #[serde(default)]
    pub query_text: Option<String>,
    #[serde(default)]
    pub query_vector: Option<Vec<f32>>,
    #[serde(default)]
    pub text_fields: Option<Vec<String>>,
    #[serde(default)]
    pub vector_field: Option<String>,
    #[serde(default)]
    pub fuzziness: Option<Fuzziness>,
    #[serde(default)]
    pub filter_terms: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub k: Option<usize>,
    #[serde(default = "default_palette_size")]
    pub size: usize,
    #[serde(default)]
    pub max_distance: Option<f64>,
    #[serde(default)]
    pub min_similarity: Option<f64>,
    #[serde(default = "default_palette_rrf_k")]
    pub rrf_k: f64,
    #[serde(default)]
    pub weights: Option<Vec<f64>>,
    /// When `true`, require every query token to match (strict AND). Defaults to
    /// `false` (coordinated disjunctive BM25 with statistical fuzzy-noise quorum).
    #[serde(default)]
    pub match_all_terms: bool,
    /// Optional per-field lexical BM25 boosts (e.g. `{"title": 2.5, "passage": 1.0}`).
    /// When empty, `"title"` defaults to `2.0` and all other text fields default to `1.0`.
    #[serde(default)]
    pub field_boosts: BTreeMap<String, f64>,
    /// When set (e.g. `140`), attach per-field highlight excerpts + UTF-16 match spans
    /// (compatible with JS `String.prototype.slice`) to each `PaletteHit`.
    #[serde(default)]
    pub snippet_chars: Option<usize>,
}

fn default_palette_size() -> usize {
    10
}

fn default_palette_rrf_k() -> f64 {
    60.0
}

impl Default for PaletteQuery {
    fn default() -> Self {
        Self {
            query_text: None,
            query_vector: None,
            text_fields: None,
            vector_field: None,
            fuzziness: None,
            filter_terms: BTreeMap::new(),
            k: None,
            size: default_palette_size(),
            max_distance: None,
            min_similarity: None,
            rrf_k: default_palette_rrf_k(),
            weights: None,
            match_all_terms: false,
            field_boosts: BTreeMap::new(),
            snippet_chars: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HighlightSpan {
    /// Inclusive start offset in UTF-16 code units (matches JS `String.prototype.slice`).
    pub start: usize,
    /// Exclusive end offset in UTF-16 code units (matches JS `String.prototype.slice`).
    pub end: usize,
    /// `true` for exact/prefix match, `false` for SymSpell fuzzy expansion match.
    pub exact: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FieldHighlight {
    /// Windowed excerpt around the primary match (with `…` ellipsis when clipped).
    pub text: String,
    /// Sorted non-overlapping UTF-16 highlight spans within `text`.
    pub spans: Vec<HighlightSpan>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PaletteHit {
    pub id: String,
    pub score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance: Option<f64>,
    pub source: Value,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub highlights: BTreeMap<String, FieldHighlight>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PaletteResponse {
    pub total: usize,
    pub mode: String,
    pub lexicon_built_on_call: bool,
    pub vectors_loaded: bool,
    pub vocab_terms: usize,
    pub hits: Vec<PaletteHit>,
}

enum VectorStorage {
    Empty,
    Float32(Vec<Option<Vec<f32>>>),
    Int8(Vec<Option<(f32, Vec<i8>)>>),
}

impl VectorStorage {
    fn has_any(&self) -> bool {
        match self {
            Self::Empty => false,
            Self::Float32(v) => v.iter().any(Option::is_some),
            Self::Int8(v) => v.iter().any(Option::is_some),
        }
    }

    fn distance_at(&self, idx: usize, query: &[f32], metric: VectorMetric) -> Option<f64> {
        match self {
            Self::Empty => None,
            Self::Float32(v) => v
                .get(idx)
                .and_then(Option::as_ref)
                .map(|dv| exact_distance_f32(query, dv, metric) as f64),
            Self::Int8(v) => v
                .get(idx)
                .and_then(Option::as_ref)
                .map(|(scale, q)| exact_distance_int8(query, q, *scale, metric) as f64),
        }
    }
}

/// Pure-Rust read-only query engine over an immutable `PublicSnapshot`.
/// Shared by native Rust verification/CLI tools and `vecsearch-wasm` workers.
pub struct SnapshotReader {
    meta: SnapshotMeta,
    docs: Vec<SnapshotDoc>,
    vectors: VectorStorage,
    id_to_idx: HashMap<String, usize>,
    /// Per-text-field inverted index: field -> term -> Vec<(doc_idx, term_freq)>.
    postings: BTreeMap<String, BTreeMap<String, Vec<(usize, u32)>>>,
    /// Per-text-field document token lengths + average length for BM25.
    doc_lens: BTreeMap<String, Vec<u32>>,
    avg_doc_len: BTreeMap<String, f64>,
    /// Global term vocabulary `(term, doc_freq)` sorted by term (mirrors `fts5vocab`).
    vocab: Vec<(String, u64)>,
    /// Lazy SymSpell lexicon built on first fuzzy query or `warm_lexicon()`.
    lexicon: Option<FuzzyLexicon>,
}

impl SnapshotReader {
    pub fn from_snapshot(mut snapshot: PublicSnapshot) -> Self {
        let mut id_to_idx = HashMap::with_capacity(snapshot.docs.len());
        let mut postings: BTreeMap<String, BTreeMap<String, Vec<(usize, u32)>>> = BTreeMap::new();
        let mut doc_lens: BTreeMap<String, Vec<u32>> = BTreeMap::new();
        let mut global_df: BTreeMap<String, u64> = BTreeMap::new();

        for tf in &snapshot.meta.text_fields {
            postings.insert(tf.clone(), BTreeMap::new());
            doc_lens.insert(tf.clone(), vec![0u32; snapshot.docs.len()]);
        }

        let mut f32_vecs: Vec<Option<Vec<f32>>> = Vec::with_capacity(snapshot.docs.len());
        let mut any_vec = false;

        for (idx, doc) in snapshot.docs.iter_mut().enumerate() {
            id_to_idx.insert(doc.doc_id.clone(), idx);
            let taken_vec = doc.vector.take();
            if taken_vec.is_some() {
                any_vec = true;
            }
            f32_vecs.push(taken_vec);
            let mut doc_seen_terms: HashSet<String> = HashSet::new();
            if let Some(obj) = doc.source.as_object() {
                for tf in &snapshot.meta.text_fields {
                    let Some(txt) = obj.get(tf).and_then(Value::as_str) else {
                        continue;
                    };
                    let tokens = tokenize_text(txt);
                    doc_lens.get_mut(tf).unwrap()[idx] = tokens.len() as u32;
                    let mut counts: HashMap<String, u32> = HashMap::new();
                    for tok in tokens {
                        *counts.entry(tok).or_insert(0) += 1;
                    }
                    let field_postings = postings.get_mut(tf).unwrap();
                    for (term, freq) in counts {
                        doc_seen_terms.insert(term.clone());
                        field_postings.entry(term).or_default().push((idx, freq));
                    }
                }
            }
            for term in doc_seen_terms {
                *global_df.entry(term).or_insert(0) += 1;
            }
        }

        let n_docs = snapshot.docs.len().max(1) as f64;
        let mut avg_doc_len = BTreeMap::new();
        for (tf, lens) in &doc_lens {
            let sum: u64 = lens.iter().map(|&l| l as u64).sum();
            avg_doc_len.insert(tf.clone(), (sum as f64 / n_docs).max(1.0));
        }

        let vocab: Vec<(String, u64)> = global_df.into_iter().collect();
        let vectors = if any_vec {
            VectorStorage::Float32(f32_vecs)
        } else {
            VectorStorage::Empty
        };
        Self {
            meta: snapshot.meta,
            docs: snapshot.docs,
            vectors,
            id_to_idx,
            postings,
            doc_lens,
            avg_doc_len,
            vocab,
            lexicon: None,
        }
    }

    pub fn from_bytes(raw: &[u8]) -> Result<Self, DslError> {
        Ok(Self::from_snapshot(PublicSnapshot::from_bytes(raw)?))
    }

    /// Attach a split `VVEC\x01` sidecar (`Float32` or `Int8`) in place without
    /// rebuilding postings or `FuzzyLexicon`. Returns the count of loaded vectors.
    pub fn attach_vectors_bytes(&mut self, raw: &[u8]) -> Result<usize, DslError> {
        let Some(ref vmeta) = self.meta.vector_field else {
            return Err(DslError::invalid(
                "snapshot metadata has no vector_field",
                "export the text snapshot with a mapped knn_vector field before attaching vectors",
            ));
        };
        if raw.len() < VEC_MAGIC.len() + 9 || &raw[..VEC_MAGIC.len()] != VEC_MAGIC {
            return Err(DslError::Storage {
                reason: "invalid vector sidecar magic header (expected VVEC\\x01)".into(),
            });
        }
        let mut pos = VEC_MAGIC.len();
        let q_tag = raw[pos];
        pos += 1;
        let dim = read_u32(raw, &mut pos)? as usize;
        let doc_count = read_u32(raw, &mut pos)? as usize;
        if dim != vmeta.dim {
            return Err(DslError::SpaceMismatch {
                reason: format!("vector sidecar dim {dim} != snapshot dim {}", vmeta.dim),
                hint: "attach the vector sidecar exported alongside this snapshot".into(),
            });
        }
        if doc_count != self.docs.len() {
            return Err(DslError::Storage {
                reason: format!(
                    "vector sidecar doc_count {doc_count} != snapshot doc_count {}",
                    self.docs.len()
                ),
            });
        }

        let mut loaded = 0usize;
        match q_tag {
            0 => {
                let mut entries = Vec::with_capacity(doc_count);
                for _ in 0..doc_count {
                    let present = *read_slice(raw, &mut pos, 1)?.first().unwrap();
                    if present == 0 {
                        entries.push(None);
                    } else {
                        let slice = read_slice(raw, &mut pos, dim * 4)?;
                        let mut v = Vec::with_capacity(dim);
                        for chunk in slice.chunks_exact(4) {
                            v.push(f32::from_le_bytes(chunk.try_into().unwrap()));
                        }
                        loaded += 1;
                        entries.push(Some(v));
                    }
                }
                self.vectors = VectorStorage::Float32(entries);
            }
            1 => {
                let mut entries = Vec::with_capacity(doc_count);
                for _ in 0..doc_count {
                    let present = *read_slice(raw, &mut pos, 1)?.first().unwrap();
                    if present == 0 {
                        entries.push(None);
                    } else {
                        let scale_b = read_slice(raw, &mut pos, 4)?;
                        let scale = f32::from_le_bytes(scale_b.try_into().unwrap());
                        let qslice = read_slice(raw, &mut pos, dim)?;
                        let q: Vec<i8> = qslice.iter().map(|&b| b as i8).collect();
                        loaded += 1;
                        entries.push(Some((scale, q)));
                    }
                }
                self.vectors = VectorStorage::Int8(entries);
            }
            other => {
                return Err(DslError::Storage {
                    reason: format!("unsupported vector sidecar quantization tag {other}"),
                });
            }
        }
        Ok(loaded)
    }

    pub fn has_vectors(&self) -> bool {
        self.vectors.has_any()
    }

    pub fn meta(&self) -> &SnapshotMeta {
        &self.meta
    }

    pub fn doc_count(&self) -> usize {
        self.docs.len()
    }

    pub fn vocab_term_count(&self) -> usize {
        self.vocab.len()
    }

    pub fn lexicon_built(&self) -> bool {
        self.lexicon.is_some()
    }

    /// Explicitly build the SymSpell `FuzzyLexicon` (returns `true` if built on this call).
    pub fn warm_lexicon(&mut self) -> bool {
        if self.lexicon.is_some() {
            return false;
        }
        self.lexicon = Some(FuzzyLexicon::build(1, self.vocab.clone()));
        true
    }

    fn ensure_lexicon(&mut self) -> bool {
        self.warm_lexicon()
    }

    fn matching_filter_indices(&self, filter_terms: &BTreeMap<String, Vec<String>>) -> Option<HashSet<usize>> {
        if filter_terms.is_empty() {
            return None;
        }
        let mut allowed = HashSet::new();
        for (idx, doc) in self.docs.iter().enumerate() {
            let Some(obj) = doc.source.as_object() else {
                continue;
            };
            let mut ok = true;
            for (field, vals) in filter_terms {
                let matched = match obj.get(field) {
                    Some(Value::String(s)) => vals.iter().any(|v| v == s),
                    Some(Value::Bool(b)) => {
                        let bs = b.to_string();
                        vals.iter().any(|v| v == &bs)
                    }
                    Some(Value::Number(n)) => {
                        let ns = n.to_string();
                        vals.iter().any(|v| v == &ns)
                    }
                    _ => false,
                };
                if !matched {
                    ok = false;
                    break;
                }
            }
            if ok {
                allowed.insert(idx);
            }
        }
        Some(allowed)
    }

    fn eval_text_bm25(
        &mut self,
        raw_text: &str,
        fields: Option<&[String]>,
        fuzziness: Option<&Fuzziness>,
        allowed: Option<&HashSet<usize>>,
        cap: usize,
        conjunctive: bool,
        field_boosts: Option<&BTreeMap<String, f64>>,
    ) -> Result<(Vec<(String, f64)>, bool, Vec<ExpandedToken>, Vec<String>), DslError> {
        if let Some(f) = fuzziness {
            f.validate()?;
        }
        if let Some(boosts) = field_boosts {
            for (f, &w) in boosts {
                if !w.is_finite() || w <= 0.0 {
                    return Err(DslError::invalid(
                        format!("field_boosts['{f}'] must be a positive finite number"),
                        "set field boosts like {\"title\": 2.0, \"passage\": 1.0}",
                    ));
                }
            }
        }
        let active_fields: Vec<String> = match fields {
            Some(req_fields) => {
                let valid: Vec<String> = req_fields
                    .iter()
                    .filter(|f| self.meta.text_fields.contains(*f))
                    .cloned()
                    .collect();
                if valid.is_empty() {
                    return Err(DslError::invalid(
                        "none of the requested match fields are mapped as type 'text'",
                        "use mapped text fields present in the snapshot",
                    ));
                }
                valid
            }
            None => self.meta.text_fields.clone(),
        };

        let built_now = if fuzziness.is_some() {
            self.ensure_lexicon()
        } else {
            false
        };

        let expanded = expand_query_tokens(raw_text, fuzziness, self.lexicon.as_ref(), 10);
        if expanded.is_empty() || self.docs.is_empty() {
            return Ok((Vec::new(), built_now, expanded, active_fields));
        }

        let resolve_boost = |field: &str| -> f64 {
            match field_boosts {
                None => 1.0,
                Some(map) if map.is_empty() => {
                    if field == "title" {
                        2.0
                    } else {
                        1.0
                    }
                }
                Some(map) => map.get(field).copied().unwrap_or(1.0),
            }
        };

        let n_docs = self.docs.len() as f64;
        let stopword_df_cap = (self.docs.len() / 2).max(2);
        const K1: f64 = 1.2;
        const B: f64 = 0.75;

        if conjunctive {
            // Strict AND intersection across query tokens (exact parity with SQLite FTS5 MATCH).
            let mut combined_scores: Option<HashMap<usize, f64>> = None;
            for tok in &expanded {
                let mut group_scores: HashMap<usize, f64> = HashMap::new();
                for field in &active_fields {
                    let Some(field_postings) = self.postings.get(field) else {
                        continue;
                    };
                    let f_boost = resolve_boost(field);
                    let lens = &self.doc_lens[field];
                    let avgdl = self.avg_doc_len[field];

                    let mut matched_terms: Vec<&String> = Vec::new();
                    for (term, _) in field_postings.range(tok.raw.clone()..) {
                        if term.starts_with(&tok.raw) {
                            matched_terms.push(term);
                        } else {
                            break;
                        }
                    }
                    for ft in &tok.fuzzy_terms {
                        if let Some((term, _)) = field_postings.get_key_value(ft) {
                            if !matched_terms.iter().any(|t| *t == term) {
                                matched_terms.push(term);
                            }
                        }
                    }

                    for term in matched_terms {
                        let plist = &field_postings[term];
                        let df = plist.len() as f64;
                        let idf = ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.0001);
                        for &(doc_idx, tf) in plist {
                            if allowed.is_some_and(|a| !a.contains(&doc_idx)) {
                                continue;
                            }
                            let tf_f = tf as f64;
                            let dl = lens[doc_idx] as f64;
                            let score = f_boost * idf * (tf_f * (K1 + 1.0))
                                / (tf_f + K1 * (1.0 - B + B * (dl / avgdl)));
                            *group_scores.entry(doc_idx).or_insert(0.0) += score.max(0.0001);
                        }
                    }
                }

                combined_scores = Some(match combined_scores {
                    None => group_scores,
                    Some(prev) => {
                        let mut next = HashMap::new();
                        for (doc_idx, prev_s) in prev {
                            if let Some(&cur_s) = group_scores.get(&doc_idx) {
                                next.insert(doc_idx, prev_s + cur_s);
                            }
                        }
                        next
                    }
                });
                if combined_scores.as_ref().is_some_and(HashMap::is_empty) {
                    return Ok((Vec::new(), built_now, expanded, active_fields));
                }
            }

            let mut scored: Vec<(String, f64)> = combined_scores
                .unwrap_or_default()
                .into_iter()
                .map(|(idx, s)| (self.docs[idx].doc_id.clone(), s))
                .collect();
            sort_scored_ids(&mut scored);
            scored.truncate(cap);
            return Ok((scored, built_now, expanded, active_fields));
        }

        // Coordinated disjunctive BM25 (OR with exact/prefix > edit-1 > edit-2 weighting,
        // per-field boosts, coverage bonus, and statistical fuzzy-noise quorum).
        #[derive(Default)]
        struct DocAcc {
            score: f64,
            matched_tokens: usize,
            exact_tokens: usize,
            informative_matched: usize,
            informative_exact: usize,
        }

        let total_tokens = expanded.len();
        let mut docs_acc: HashMap<usize, DocAcc> = HashMap::new();

        for tok in &expanded {
            let tok_chars: Vec<char> = tok.raw.chars().collect();
            let long_token = tok_chars.len() >= 3;
            let mut per_doc: HashMap<usize, (f64, bool, bool, bool)> = HashMap::new();

            for field in &active_fields {
                let Some(field_postings) = self.postings.get(field) else {
                    continue;
                };
                let f_boost = resolve_boost(field);
                let lens = &self.doc_lens[field];
                let avgdl = self.avg_doc_len[field];

                let mut matched_terms: Vec<(&String, f64, bool)> = Vec::new();
                for (term, _) in field_postings.range(tok.raw.clone()..) {
                    if term.starts_with(&tok.raw) {
                        let exact_whole = term == &tok.raw;
                        let w = if exact_whole { 1.0 } else { 0.85 };
                        matched_terms.push((term, w, exact_whole));
                    } else {
                        break;
                    }
                }
                for ft in &tok.fuzzy_terms {
                    if let Some((term, _)) = field_postings.get_key_value(ft) {
                        if !matched_terms.iter().any(|(t, _, _)| *t == term) {
                            let dist = damerau_levenshtein(&tok_chars, term, 2);
                            let w = if dist <= 1 { 0.60 } else { 0.35 };
                            matched_terms.push((term, w, false));
                        }
                    }
                }

                for (term, match_weight, is_exact) in matched_terms {
                    let plist = &field_postings[term];
                    let df_u = plist.len();
                    let df = df_u as f64;
                    let informative = long_token && df_u <= stopword_df_cap;
                    let idf = ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.0001);
                    for &(doc_idx, tf) in plist {
                        if allowed.is_some_and(|a| !a.contains(&doc_idx)) {
                            continue;
                        }
                        let tf_f = tf as f64;
                        let dl = lens[doc_idx] as f64;
                        let bm25 = idf * (tf_f * (K1 + 1.0))
                            / (tf_f + K1 * (1.0 - B + B * (dl / avgdl)));
                        let weighted = (bm25 * match_weight * f_boost).max(0.0001);
                        let entry = per_doc
                            .entry(doc_idx)
                            .or_insert((0.0, false, false, false));
                        entry.0 += weighted;
                        entry.1 |= is_exact;
                        entry.2 |= informative;
                        entry.3 |= is_exact && informative;
                    }
                }
            }

            for (doc_idx, (tok_score, is_exact, informative, inf_exact)) in per_doc {
                let acc = docs_acc.entry(doc_idx).or_default();
                acc.score += tok_score;
                acc.matched_tokens += 1;
                if is_exact {
                    acc.exact_tokens += 1;
                }
                if informative {
                    acc.informative_matched += 1;
                }
                if inf_exact {
                    acc.informative_exact += 1;
                }
            }
        }

        let mut scored: Vec<(String, f64)> = Vec::new();
        for (doc_idx, acc) in docs_acc {
            let passes_quorum = match total_tokens {
                1 => true,
                2 | 3 => {
                    (acc.matched_tokens >= 2 && acc.informative_matched >= 1)
                        || (acc.exact_tokens >= 1 && acc.informative_exact >= 1)
                }
                _ => acc.matched_tokens >= 2 && acc.informative_matched >= 1,
            };
            if !passes_quorum {
                continue;
            }
            let coord = (acc.matched_tokens as f64) / (total_tokens as f64);
            let final_score = acc.score * (0.5 + 0.5 * coord);
            scored.push((self.docs[doc_idx].doc_id.clone(), final_score));
        }

        sort_scored_ids(&mut scored);
        scored.truncate(cap);
        Ok((scored, built_now, expanded, active_fields))
    }

    fn eval_vector_knn(
        &self,
        vector_field: Option<&str>,
        query_vec: &[f32],
        k: usize,
        max_distance: Option<f64>,
        min_similarity: Option<f64>,
        allowed: Option<&HashSet<usize>>,
    ) -> Result<Vec<(String, f64, f64)>, DslError> {
        let Some(vmeta) = &self.meta.vector_field else {
            return Err(DslError::invalid(
                "snapshot has no vector field",
                "export the snapshot with a mapped knn_vector field",
            ));
        };
        if let Some(req_field) = vector_field {
            if req_field != vmeta.name {
                return Err(DslError::invalid(
                    format!(
                        "vector field '{}' not in snapshot (available: '{}')",
                        req_field, vmeta.name
                    ),
                    format!("use vector field '{}'", vmeta.name),
                ));
            }
        }
        if query_vec.len() != vmeta.dim || query_vec.iter().any(|v| !v.is_finite()) {
            return Err(DslError::SpaceMismatch {
                reason: format!(
                    "query vector has {} dims, expected {} finite floats",
                    query_vec.len(),
                    vmeta.dim
                ),
                hint: format!("supply a {}-dim finite float32 query vector", vmeta.dim),
            });
        }
        let mut scored: Vec<(String, f64)> = Vec::new();
        for (idx, doc) in self.docs.iter().enumerate() {
            if allowed.is_some_and(|a| !a.contains(&idx)) {
                continue;
            }
            let Some(dist) = self.vectors.distance_at(idx, query_vec, vmeta.metric) else {
                continue;
            };
            if passes_vector_cutoff(dist, vmeta.metric, max_distance, min_similarity) {
                scored.push((doc.doc_id.clone(), dist));
            }
        }
        scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        scored.truncate(k);
        Ok(scored
            .into_iter()
            .map(|(id, dist)| (id, distance_to_score(dist), dist))
            .collect())
    }

    /// Execute a sitewide palette query (`query_text` and/or optional `query_vector`).
    /// Shared read-only entry point for native tools and browser `vecsearch-wasm` workers.
    pub fn search_palette(&mut self, q: &PaletteQuery) -> Result<PaletteResponse, DslError> {
        let allowed = self.matching_filter_indices(&q.filter_terms);
        let has_text = q
            .query_text
            .as_deref()
            .is_some_and(|s| !tokenize_text(s).is_empty());
        let has_vec = q.query_vector.as_ref().is_some_and(|v| !v.is_empty());
        let cap = q.k.unwrap_or_else(|| q.size.max(50));

        if !has_text && !has_vec {
            return Ok(PaletteResponse {
                total: 0,
                mode: "empty".to_string(),
                lexicon_built_on_call: false,
                vectors_loaded: self.has_vectors(),
                vocab_terms: self.vocab.len(),
                hits: Vec::new(),
            });
        }

        let vectors_ready = self.has_vectors();
        let mut lexicon_built_on_call = false;
        let mut distances: HashMap<String, f64> = HashMap::new();
        let mut expanded_for_highlights: Vec<ExpandedToken> = Vec::new();
        let mut highlight_fields: Vec<String> = Vec::new();

        let (ranked, mode) = match (has_text, has_vec, vectors_ready) {
            (true, false, _) => {
                let (rows, built, expanded, active_fields) = self.eval_text_bm25(
                    q.query_text.as_deref().unwrap_or(""),
                    q.text_fields.as_deref(),
                    q.fuzziness.as_ref(),
                    allowed.as_ref(),
                    cap,
                    q.match_all_terms,
                    Some(&q.field_boosts),
                )?;
                lexicon_built_on_call = built;
                expanded_for_highlights = expanded;
                highlight_fields = active_fields;
                let mode = if q.fuzziness.is_some() {
                    "snapshot_symspell_bm25"
                } else {
                    "snapshot_bm25"
                };
                (rows, mode.to_string())
            }
            (true, true, false) => {
                // Progressive split-snapshot fallback: serve lexical/fuzzy immediately while vectors stream.
                let (rows, built, expanded, active_fields) = self.eval_text_bm25(
                    q.query_text.as_deref().unwrap_or(""),
                    q.text_fields.as_deref(),
                    q.fuzziness.as_ref(),
                    allowed.as_ref(),
                    cap,
                    q.match_all_terms,
                    Some(&q.field_boosts),
                )?;
                lexicon_built_on_call = built;
                expanded_for_highlights = expanded;
                highlight_fields = active_fields;
                let mode = if q.fuzziness.is_some() {
                    "snapshot_symspell_bm25_vectors_pending"
                } else {
                    "snapshot_bm25_vectors_pending"
                };
                (rows, mode.to_string())
            }
            (false, true, false) => {
                if self.meta.vector_field.is_none() {
                    return Err(DslError::invalid(
                        "snapshot has no vector field",
                        "export the snapshot with a mapped knn_vector field",
                    ));
                }
                (Vec::new(), "vectors_pending".to_string())
            }
            (false, true, true) => {
                let vrows = self.eval_vector_knn(
                    q.vector_field.as_deref(),
                    q.query_vector.as_deref().unwrap_or(&[]),
                    cap,
                    q.max_distance,
                    q.min_similarity,
                    allowed.as_ref(),
                )?;
                let mut rows = Vec::with_capacity(vrows.len());
                for (id, score, dist) in vrows {
                    distances.insert(id.clone(), dist);
                    rows.push((id, score));
                }
                (rows, "snapshot_vector_exact".to_string())
            }
            (true, true, true) => {
                let (lex_rows, built, expanded, active_fields) = self.eval_text_bm25(
                    q.query_text.as_deref().unwrap_or(""),
                    q.text_fields.as_deref(),
                    q.fuzziness.as_ref(),
                    allowed.as_ref(),
                    cap,
                    q.match_all_terms,
                    Some(&q.field_boosts),
                )?;
                lexicon_built_on_call = built;
                expanded_for_highlights = expanded;
                highlight_fields = active_fields;
                let vrows = self.eval_vector_knn(
                    q.vector_field.as_deref(),
                    q.query_vector.as_deref().unwrap_or(&[]),
                    cap,
                    q.max_distance,
                    q.min_similarity,
                    allowed.as_ref(),
                )?;
                let mut vec_rows = Vec::with_capacity(vrows.len());
                for (id, score, dist) in vrows {
                    distances.insert(id.clone(), dist);
                    vec_rows.push((id, score));
                }
                let fused = fuse_rrf(&[lex_rows, vec_rows], q.rrf_k, q.weights.as_deref());
                (fused, "snapshot_hybrid_rrf".to_string())
            }
            (false, false, _) => unreachable!(),
        };

        let snippet_limit = q.snippet_chars.filter(|&n| n > 0);
        let total = ranked.len();
        let hits = ranked
            .into_iter()
            .take(q.size)
            .map(|(id, score)| {
                let idx = self.id_to_idx[&id];
                let source = self.docs[idx].source.clone();
                let mut highlights = BTreeMap::new();
                if let Some(max_chars) = snippet_limit {
                    if !expanded_for_highlights.is_empty() {
                        if let Some(obj) = source.as_object() {
                            for field in &highlight_fields {
                                if let Some(txt) = obj.get(field).and_then(Value::as_str) {
                                    if let Some(hl) =
                                        build_field_highlight(txt, &expanded_for_highlights, max_chars)
                                    {
                                        highlights.insert(field.clone(), hl);
                                    }
                                }
                            }
                        }
                    }
                }
                PaletteHit {
                    distance: distances.get(&id).copied(),
                    id,
                    score,
                    source,
                    highlights,
                }
            })
            .collect();

        Ok(PaletteResponse {
            total,
            mode,
            lexicon_built_on_call,
            vectors_loaded: vectors_ready,
            vocab_terms: self.vocab.len(),
            hits,
        })
    }

    /// Execute an ES/OS `SearchRequest` directly over the public snapshot so
    /// native DSL fixtures replay identically on `SnapshotReader` and WASM.
    pub fn search_dsl(&mut self, req: &SearchRequest) -> Result<SearchResponse, DslError> {
        req.validate()?;
        let cap = (req.from + req.size).max(100);
        let root_query = match (&req.query, &req.knn) {
            (Some(q), Some(k)) => Query::Hybrid(vecsearch_dsl::HybridQuery {
                queries: vec![q.clone(), Query::Knn(k.clone())],
                rrf_k: 60.0,
                weights: None,
            }),
            (Some(q), None) => q.clone(),
            (None, Some(k)) => Query::Knn(k.clone()),
            (None, None) => Query::MatchAll(vecsearch_dsl::query::MatchAllQuery {}),
        };

        let (scored, mode) = self.eval_dsl_query(&root_query, None, cap)?;
        let total = scored.len() as u64;
        let max_score = scored.first().map(|(_, s)| *s);
        let hits: Vec<Hit> = scored
            .into_iter()
            .skip(req.from)
            .take(req.size)
            .map(|(id, score)| {
                let idx = self.id_to_idx[&id];
                let source = filter_source(&self.docs[idx].source, req.source.as_ref());
                Hit {
                    index: self.meta.index.clone(),
                    id,
                    score: Some(score),
                    source,
                }
            })
            .collect();

        Ok(SearchResponse {
            took: 0,
            timed_out: false,
            shards: ShardStats {
                total: 1,
                successful: 1,
                skipped: 0,
                failed: 0,
            },
            hits: HitsMeta {
                total: TotalHits {
                    value: total,
                    relation: "eq".to_string(),
                },
                max_score,
                hits,
            },
            aggregations: BTreeMap::new(),
            strategy: StrategyMeta {
                mode,
                approximate: false,
                candidates_evaluated: total,
            },
        })
    }

    fn eval_dsl_query(
        &mut self,
        query: &Query,
        allowed: Option<&HashSet<usize>>,
        cap: usize,
    ) -> Result<(Vec<(String, f64)>, String), DslError> {
        match query {
            Query::MatchAll(_) => {
                let mut out: Vec<(String, f64)> = self
                    .docs
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| allowed.is_none_or(|a| a.contains(idx)))
                    .map(|(_, d)| (d.doc_id.clone(), 1.0))
                    .collect();
                sort_scored_ids(&mut out);
                Ok((out, "match_all".to_string()))
            }
            Query::Match(map) => {
                let (field, mq) = map.iter().next().expect("validated match");
                let (rows, _, _, _) = self.eval_text_bm25(
                    mq.text(),
                    Some(std::slice::from_ref(field)),
                    mq.fuzziness(),
                    allowed,
                    cap,
                    true,
                    None,
                )?;
                let mode = if mq.fuzziness().is_some() {
                    "snapshot_symspell_bm25"
                } else {
                    "snapshot_bm25"
                };
                Ok((rows, mode.to_string()))
            }
            Query::MultiMatch(mm) => {
                let (rows, _, _, _) = self.eval_text_bm25(
                    &mm.query,
                    Some(&mm.fields),
                    mm.fuzziness.as_ref(),
                    allowed,
                    cap,
                    true,
                    None,
                )?;
                Ok((rows, "snapshot_multi_match".to_string()))
            }
            Query::Term(map) => {
                let (field, tq) = map.iter().next().expect("validated term");
                let val = tq.value();
                let mut out = Vec::new();
                for (idx, doc) in self.docs.iter().enumerate() {
                    if allowed.is_some_and(|a| !a.contains(&idx)) {
                        continue;
                    }
                    if doc.source.get(field) == Some(val) {
                        out.push((doc.doc_id.clone(), 1.0));
                    }
                }
                sort_scored_ids(&mut out);
                Ok((out, "snapshot_filter_term".to_string()))
            }
            Query::Terms(tq) => {
                let (field, vals) = tq.0.iter().next().expect("validated terms");
                let mut out = Vec::new();
                for (idx, doc) in self.docs.iter().enumerate() {
                    if allowed.is_some_and(|a| !a.contains(&idx)) {
                        continue;
                    }
                    if let Some(dv) = doc.source.get(field) {
                        if vals.iter().any(|v| v == dv) {
                            out.push((doc.doc_id.clone(), 1.0));
                        }
                    }
                }
                sort_scored_ids(&mut out);
                Ok((out, "snapshot_filter_terms".to_string()))
            }
            Query::Knn(knn) => self.eval_dsl_knn(knn, allowed),
            Query::Hybrid(h) => {
                let mut branches = Vec::with_capacity(h.queries.len());
                for sub in &h.queries {
                    let (rows, _) = self.eval_dsl_query(sub, allowed, cap)?;
                    branches.push(rows);
                }
                let fused = fuse_rrf(&branches, h.rrf_k, h.weights.as_deref());
                Ok((fused, "snapshot_hybrid_rrf".to_string()))
            }
            Query::Bool(b) => {
                let mut cur_allowed: Option<HashSet<usize>> = allowed.cloned();
                for f in &b.filter {
                    let (rows, _) = self.eval_dsl_query(f, cur_allowed.as_ref(), self.docs.len())?;
                    let set: HashSet<usize> = rows.into_iter().map(|(id, _)| self.id_to_idx[&id]).collect();
                    cur_allowed = Some(match cur_allowed {
                        Some(prev) => prev.intersection(&set).copied().collect(),
                        None => set,
                    });
                }
                let mut excluded: HashSet<usize> = HashSet::new();
                for mn in &b.must_not {
                    let (rows, _) = self.eval_dsl_query(mn, cur_allowed.as_ref(), self.docs.len())?;
                    excluded.extend(rows.into_iter().map(|(id, _)| self.id_to_idx[&id]));
                }
                if !excluded.is_empty() {
                    if let Some(ref mut set) = cur_allowed {
                        set.retain(|i| !excluded.contains(i));
                    }
                }
                let mut scores: HashMap<String, f64> = HashMap::new();
                if !b.must.is_empty() {
                    let mut active = cur_allowed.clone();
                    for m in &b.must {
                        let (rows, _) = self.eval_dsl_query(m, active.as_ref(), cap)?;
                        let next_set: HashSet<usize> =
                            rows.iter().map(|(id, _)| self.id_to_idx[id]).collect();
                        for (id, s) in rows {
                            if !excluded.contains(&self.id_to_idx[&id]) {
                                *scores.entry(id).or_insert(0.0) += s;
                            }
                        }
                        active = Some(match active {
                            Some(prev) => prev.intersection(&next_set).copied().collect(),
                            None => next_set,
                        });
                    }
                    if let Some(keep) = active {
                        scores.retain(|id, _| {
                            let idx = self.id_to_idx[id];
                            keep.contains(&idx) && !excluded.contains(&idx)
                        });
                    }
                } else if !b.should.is_empty() {
                    for sh in &b.should {
                        let (rows, _) = self.eval_dsl_query(sh, cur_allowed.as_ref(), cap)?;
                        for (id, s) in rows {
                            if !excluded.contains(&self.id_to_idx[&id]) {
                                *scores.entry(id).or_insert(0.0) += s;
                            }
                        }
                    }
                } else if let Some(set) = cur_allowed {
                    for idx in set {
                        if !excluded.contains(&idx) {
                            scores.insert(self.docs[idx].doc_id.clone(), 1.0);
                        }
                    }
                } else {
                    for (idx, d) in self.docs.iter().enumerate() {
                        if !excluded.contains(&idx) {
                            scores.insert(d.doc_id.clone(), 1.0);
                        }
                    }
                }
                let mut out: Vec<(String, f64)> = scores.into_iter().collect();
                sort_scored_ids(&mut out);
                Ok((out, "snapshot_bool".to_string()))
            }
            Query::Range(_) | Query::Exists(_) | Query::Neural(_) | Query::SparseVector(_) => {
                Err(DslError::unsupported(
                    "snapshot_query",
                    "this query clause is not enabled in the immutable public snapshot reader",
                    "use match, multi_match, knn, hybrid, bool, term, or terms on public snapshots",
                ))
            }
        }
    }

    fn eval_dsl_knn(
        &mut self,
        knn: &KnnQuery,
        allowed: Option<&HashSet<usize>>,
    ) -> Result<(Vec<(String, f64)>, String), DslError> {
        let mut combined = allowed.cloned();
        if let Some(ref inner) = knn.filter {
            let (rows, _) = self.eval_dsl_query(inner, combined.as_ref(), self.docs.len())?;
            let set: HashSet<usize> = rows.into_iter().map(|(id, _)| self.id_to_idx[&id]).collect();
            combined = Some(match combined {
                Some(prev) => prev.intersection(&set).copied().collect(),
                None => set,
            });
        }
        let vrows = self.eval_vector_knn(
            Some(&knn.field),
            &knn.vector,
            knn.k,
            knn.max_distance,
            knn.min_similarity,
            combined.as_ref(),
        )?;
        Ok((
            vrows.into_iter().map(|(id, score, _)| (id, score)).collect(),
            "snapshot_vector_exact".to_string(),
        ))
    }
}

fn build_field_highlight(
    text: &str,
    expanded: &[ExpandedToken],
    max_chars: usize,
) -> Option<FieldHighlight> {
    // 1. Scan token byte ranges using the exact same alphanumeric + '_' word boundary as `tokenize_text`.
    let mut matches: Vec<(usize, usize, bool)> = Vec::new();
    let mut tok_start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        let is_word = ch.is_alphanumeric() || ch == '_';
        if is_word && tok_start.is_none() {
            tok_start = Some(idx);
        } else if !is_word {
            if let Some(s) = tok_start.take() {
                if let Some(exact) = match_token_against_expanded(&text[s..idx], expanded) {
                    matches.push((s, idx, exact));
                }
            }
        }
    }
    if let Some(s) = tok_start {
        if let Some(exact) = match_token_against_expanded(&text[s..], expanded) {
            matches.push((s, text.len(), exact));
        }
    }
    if matches.is_empty() {
        return None;
    }

    // 2. Compute character-indexed snippet window centered around the first exact (or fuzzy) match.
    let mut char_bytes: Vec<usize> = text.char_indices().map(|(b, _)| b).collect();
    char_bytes.push(text.len());
    let total_chars = char_bytes.len() - 1;

    let (win_start, win_end, prefix_ellip, suffix_ellip) = if total_chars <= max_chars {
        (0, text.len(), false, false)
    } else {
        let anchor = matches
            .iter()
            .find(|m| m.2)
            .copied()
            .unwrap_or(matches[0]);
        let anchor_start_c = char_bytes.binary_search(&anchor.0).unwrap_or(0);
        let anchor_end_c = char_bytes.binary_search(&anchor.1).unwrap_or(total_chars);

        let mut c_start = anchor_start_c.saturating_sub(max_chars / 3);
        let mut c_end = (c_start + max_chars).min(total_chars);
        if c_end == total_chars {
            c_start = total_chars.saturating_sub(max_chars);
        }
        if c_end < anchor_end_c {
            c_end = anchor_end_c.min(total_chars);
        }

        // Snap start forward to word boundary without crossing anchor.
        if c_start > 0 {
            let mut s = c_start;
            while s < anchor_start_c {
                let ch = text[char_bytes[s]..].chars().next().unwrap_or(' ');
                if ch.is_whitespace() {
                    s += 1;
                    while s < anchor_start_c
                        && text[char_bytes[s]..]
                            .chars()
                            .next()
                            .is_some_and(char::is_whitespace)
                    {
                        s += 1;
                    }
                    c_start = s;
                    break;
                }
                s += 1;
            }
        }
        // Snap end backward to word boundary without cutting anchor.
        if c_end < total_chars {
            let mut e = c_end;
            while e > anchor_end_c {
                let prev_ch = text[char_bytes[e - 1]..char_bytes[e]]
                    .chars()
                    .next()
                    .unwrap_or(' ');
                if prev_ch.is_whitespace() {
                    while e > anchor_end_c
                        && text[char_bytes[e - 1]..char_bytes[e]]
                            .chars()
                            .next()
                            .is_some_and(char::is_whitespace)
                    {
                        e -= 1;
                    }
                    c_end = e;
                    break;
                }
                e -= 1;
            }
        }
        let ws = char_bytes[c_start];
        let we = char_bytes[c_end];
        (ws, we, ws > 0, we < text.len())
    };

    // 3. Assemble snippet string and compute JS-compatible UTF-16 code unit spans.
    let mut out = String::new();
    let mut utf16_offset = 0usize;
    if prefix_ellip {
        out.push('…');
        utf16_offset += '…'.len_utf16();
    }
    out.push_str(&text[win_start..win_end]);
    if suffix_ellip {
        out.push('…');
    }

    let mut spans = Vec::new();
    for (ms, me, exact) in matches {
        if ms >= win_start && me <= win_end {
            let start = utf16_offset + text[win_start..ms].encode_utf16().count();
            let end = start + text[ms..me].encode_utf16().count();
            spans.push(HighlightSpan { start, end, exact });
        }
    }
    if spans.is_empty() {
        return None;
    }
    Some(FieldHighlight { text: out, spans })
}

fn match_token_against_expanded(raw_word: &str, expanded: &[ExpandedToken]) -> Option<bool> {
    let lower = raw_word.to_lowercase();
    for tok in expanded {
        if lower.starts_with(&tok.raw) {
            return Some(true);
        }
    }
    for tok in expanded {
        if tok.fuzzy_terms.iter().any(|ft| ft == &lower) {
            return Some(false);
        }
    }
    None
}

fn filter_source(src: &Value, filter: Option<&SourceFilter>) -> Option<Value> {
    match filter {
        None | Some(SourceFilter::Enabled(true)) => Some(src.clone()),
        Some(SourceFilter::Enabled(false)) => None,
        Some(SourceFilter::Fields(fields)) => {
            let mut out = serde_json::Map::new();
            if let Some(obj) = src.as_object() {
                for f in fields {
                    if let Some(v) = obj.get(f) {
                        out.insert(f.clone(), v.clone());
                    }
                }
            }
            Some(Value::Object(out))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn disjunctive_bm25_ranks_multi_term_coverage_and_blocks_single_fuzzy_miss_noise() {
        let snap = PublicSnapshot {
            meta: SnapshotMeta {
                index: "site".into(),
                public_fields: vec!["title".into(), "passage".into()],
                text_fields: vec!["title".into(), "passage".into()],
                keyword_fields: vec![],
                vector_field: None,
            },
            docs: vec![
                SnapshotDoc {
                    doc_id: "full".into(),
                    source: json!({"title": "SQLite WAL", "passage": "database write ahead logging durability"}),
                    vector: None,
                },
                SnapshotDoc {
                    doc_id: "partial".into(),
                    source: json!({"title": "Storage", "passage": "write ahead recovery without full name"}),
                    vector: None,
                },
                SnapshotDoc {
                    doc_id: "noise".into(),
                    source: json!({"title": "Kernel", "passage": "epoll scheduler ring buffer interrupts"}),
                    vector: None,
                },
                SnapshotDoc {
                    doc_id: "run".into(),
                    source: json!({"title": "Workers", "passage": "running queries locally"}),
                    vector: None,
                },
            ],
        };
        let mut reader = SnapshotReader::from_snapshot(snap);

        // Multi-token typo query matches BOTH full and partial docs, ranking full #1.
        let r1 = reader
            .search_palette(&PaletteQuery {
                query_text: Some("databse write ahead loging".into()),
                fuzziness: Some(Fuzziness::Auto("AUTO".into())),
                size: 5,
                ..Default::default()
            })
            .unwrap();
        let ids1: Vec<&str> = r1.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids1, vec!["full", "partial"]);

        // Single-token typo query `runing` still resolves `running`.
        let r2 = reader
            .search_palette(&PaletteQuery {
                query_text: Some("runing".into()),
                fuzziness: Some(Fuzziness::Auto("AUTO".into())),
                size: 5,
                ..Default::default()
            })
            .unwrap();
        assert!(!r2.hits.is_empty());
        assert_eq!(r2.hits[0].id, "run");

        // Out-of-domain 5-word miss must NOT match `noise` via single edit-1 coincidence (`schedule` -> `scheduler`).
        let r3 = reader
            .search_palette(&PaletteQuery {
                query_text: Some("sourdough starter hydration feeding schedule".into()),
                fuzziness: Some(Fuzziness::Auto("AUTO".into())),
                size: 5,
                ..Default::default()
            })
            .unwrap();
        assert!(r3.hits.is_empty(), "expected clean miss, got {:?}", r3.hits);
    }

    #[test]
    fn split_int8_snapshot_progressive_hydration_and_cosine_accuracy() {
        // Deterministic pseudo-random unit 384-dim vectors to verify int8 cosine drift < 0.005.
        let make_unit_vec = |seed: u64| -> Vec<f32> {
            let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let mut v = Vec::with_capacity(384);
            let mut norm_sq = 0.0f64;
            for _ in 0..384 {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let f = (((x >> 33) as i32) as f32) / (i32::MAX as f32);
                norm_sq += (f as f64) * (f as f64);
                v.push(f);
            }
            let inv = 1.0 / norm_sq.sqrt();
            v.into_iter().map(|c| (c as f64 * inv) as f32).collect()
        };

        let mut docs = Vec::with_capacity(32);
        for i in 0..32usize {
            docs.push(SnapshotDoc {
                doc_id: format!("doc-{i:02}"),
                source: json!({
                    "title": format!("Document {i}"),
                    "passage": if i == 5 { "running sqlite wasm worker" } else { "general archive notes" }
                }),
                vector: Some(make_unit_vec((i + 1) as u64)),
            });
        }
        let query_vec = docs[5].vector.clone().unwrap();
        let snap = PublicSnapshot {
            meta: SnapshotMeta {
                index: "split".into(),
                public_fields: vec!["title".into(), "passage".into()],
                text_fields: vec!["title".into(), "passage".into()],
                keyword_fields: vec![],
                vector_field: Some(SnapshotVectorMeta {
                    name: "emb".into(),
                    dim: 384,
                    metric: VectorMetric::Cosine,
                    model_id: None,
                    model_rev: None,
                }),
            },
            docs,
        };

        let f32_bytes = snap.to_bytes().unwrap();
        let (text_bytes, int8_vec_bytes) = snap.to_split_bytes(VectorQuantization::Int8).unwrap();
        assert!(
            text_bytes.len() * 5 < f32_bytes.len(),
            "text snapshot {} should be much smaller than f32 snapshot {}",
            text_bytes.len(),
            f32_bytes.len()
        );
        assert!(
            int8_vec_bytes.len() * 3 < f32_bytes.len(),
            "int8 sidecar {} should be >3x smaller than f32 snapshot {}",
            int8_vec_bytes.len(),
            f32_bytes.len()
        );

        let mut f32_reader = SnapshotReader::from_bytes(&f32_bytes).unwrap();
        let mut split_reader = SnapshotReader::from_bytes(&text_bytes).unwrap();
        assert!(!split_reader.has_vectors());

        // Stage 1 (before vectors arrive): hybrid query degrades cleanly to fuzzy BM25!
        let pre = split_reader
            .search_palette(&PaletteQuery {
                query_text: Some("runing".into()),
                query_vector: Some(query_vec.clone()),
                fuzziness: Some(Fuzziness::Auto("AUTO".into())),
                size: 5,
                ..Default::default()
            })
            .unwrap();
        assert!(!pre.vectors_loaded);
        assert_eq!(pre.mode, "snapshot_symspell_bm25_vectors_pending");
        assert_eq!(pre.hits[0].id, "doc-05");

        // Stage 2: attach int8 sidecar without rebuilding lexicon.
        let loaded = split_reader.attach_vectors_bytes(&int8_vec_bytes).unwrap();
        assert_eq!(loaded, 32);
        assert!(split_reader.has_vectors());
        assert!(split_reader.lexicon_built());

        let qv = PaletteQuery {
            query_vector: Some(query_vec),
            size: 10,
            ..Default::default()
        };
        let f32_res = f32_reader.search_palette(&qv).unwrap();
        let i8_res = split_reader.search_palette(&qv).unwrap();
        assert!(i8_res.vectors_loaded);
        assert_eq!(i8_res.hits[0].id, "doc-05");
        assert_eq!(f32_res.hits[0].id, "doc-05");
        // Verify cosine distance drift between f32 and int8 is tiny (< 0.005).
        let f32_map: HashMap<&str, f64> = f32_res
            .hits
            .iter()
            .map(|h| (h.id.as_str(), h.distance.unwrap()))
            .collect();
        for h in &i8_res.hits {
            if let Some(&d_f32) = f32_map.get(h.id.as_str()) {
                let drift = (h.distance.unwrap() - d_f32).abs();
                assert!(drift < 0.005, "int8 cosine drift {drift} too large on {}", h.id);
            }
        }
    }

    #[test]
    fn title_boost_and_utf16_highlight_snippets() {
        let snap = PublicSnapshot {
            meta: SnapshotMeta {
                index: "blog".into(),
                public_fields: vec!["title".into(), "passage".into()],
                text_fields: vec!["title".into(), "passage".into()],
                keyword_fields: vec![],
                vector_field: None,
            },
            docs: vec![
                SnapshotDoc {
                    doc_id: "body-only".into(),
                    source: json!({
                        "title": "Miscellaneous Archive Notes",
                        "passage": "A long introductory paragraph about databases and caching — plus 🚀 running SymSpell fuzzy search inside a compact WebAssembly worker thread without blocking UI frames."
                    }),
                    vector: None,
                },
                SnapshotDoc {
                    doc_id: "title-hit".into(),
                    source: json!({
                        "title": "Running SymSpell in Workers",
                        "passage": "Short overview of browser architecture."
                    }),
                    vector: None,
                },
            ],
        };
        let mut reader = SnapshotReader::from_snapshot(snap);

        // Default palette boost (title 2.0x > passage 1.0x) ranks `title-hit` above `body-only`.
        let res = reader
            .search_palette(&PaletteQuery {
                query_text: Some("runing symspell".into()),
                fuzziness: Some(Fuzziness::Auto("AUTO".into())),
                snippet_chars: Some(70),
                size: 5,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res.hits[0].id, "title-hit");
        assert_eq!(res.hits[1].id, "body-only");

        // Verify UTF-16 slice offsets on `title-hit` (fuzzy "Running" + exact "SymSpell").
        let title_hl = res.hits[0].highlights.get("title").expect("title highlight");
        let utf16: Vec<u16> = title_hl.text.encode_utf16().collect();
        let matched_words: Vec<(String, bool)> = title_hl
            .spans
            .iter()
            .map(|sp| (String::from_utf16(&utf16[sp.start..sp.end]).unwrap(), sp.exact))
            .collect();
        assert_eq!(
            matched_words,
            vec![("Running".to_string(), false), ("SymSpell".to_string(), true)]
        );

        // Verify UTF-16 offsets stay exact after em-dash + 2-unit emoji (`🚀`) + ellipsis clipping!
        let body_hl = res.hits[1]
            .highlights
            .get("passage")
            .expect("passage highlight");
        assert!(body_hl.text.starts_with('…'));
        let body_u16: Vec<u16> = body_hl.text.encode_utf16().collect();
        let body_words: Vec<(String, bool)> = body_hl
            .spans
            .iter()
            .map(|sp| (String::from_utf16(&body_u16[sp.start..sp.end]).unwrap(), sp.exact))
            .collect();
        assert!(body_words.contains(&("SymSpell".to_string(), true)));
        assert!(body_words.contains(&("running".to_string(), false)));

        // Caller can override `field_boosts` explicitly (boosting passage 10x flips order).
        let mut custom_boosts = BTreeMap::new();
        custom_boosts.insert("title".to_string(), 0.2);
        custom_boosts.insert("passage".to_string(), 10.0);
        let flipped = reader
            .search_palette(&PaletteQuery {
                query_text: Some("symspell".into()),
                field_boosts: custom_boosts,
                size: 5,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(flipped.hits[0].id, "body-only");
    }
}
