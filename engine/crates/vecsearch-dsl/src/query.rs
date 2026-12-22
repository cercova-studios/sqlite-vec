use crate::error::DslError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Fuzziness {
    Distance(u8),
    Auto(String),
}

impl Fuzziness {
    pub fn validate(&self) -> Result<(), DslError> {
        match self {
            Self::Distance(d) if *d <= 2 => Ok(()),
            Self::Distance(d) => Err(DslError::invalid(
                format!("fuzziness {d} exceeds maximum edit distance 2"),
                "use fuzziness 0, 1, 2, or \"AUTO\"",
            )),
            Self::Auto(s) if s.eq_ignore_ascii_case("AUTO") => Ok(()),
            Self::Auto(s) => Err(DslError::invalid(
                format!("invalid fuzziness '{s}'"),
                "use fuzziness 0, 1, 2, or \"AUTO\"",
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum MatchQuery {
    Simple(String),
    Full(MatchQueryBody),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MatchQueryBody {
    pub query: String,
    #[serde(default)]
    pub fuzziness: Option<Fuzziness>,
    #[serde(default)]
    pub prefix_length: Option<usize>,
    #[serde(default)]
    pub boost: Option<f64>,
}

impl MatchQuery {
    pub fn text(&self) -> &str {
        match self {
            Self::Simple(s) => s,
            Self::Full(b) => &b.query,
        }
    }

    pub fn fuzziness(&self) -> Option<&Fuzziness> {
        match self {
            Self::Simple(_) => None,
            Self::Full(b) => b.fuzziness.as_ref(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MultiMatchQuery {
    pub query: String,
    pub fields: Vec<String>,
    #[serde(default)]
    pub fuzziness: Option<Fuzziness>,
    #[serde(default)]
    pub prefix_length: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum TermQuery {
    Simple(Value),
    Full(TermQueryBody),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TermQueryBody {
    pub value: Value,
}

impl TermQuery {
    pub fn value(&self) -> &Value {
        match self {
            Self::Simple(v) => v,
            Self::Full(b) => &b.value,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(transparent)]
pub struct TermsQuery(pub BTreeMap<String, Vec<Value>>);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct RangeBound {
    #[serde(default)]
    pub gt: Option<Value>,
    #[serde(default)]
    pub gte: Option<Value>,
    #[serde(default)]
    pub lt: Option<Value>,
    #[serde(default)]
    pub lte: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(transparent)]
pub struct RangeQuery(pub BTreeMap<String, RangeBound>);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ExistsQuery {
    pub field: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct BoolQuery {
    #[serde(default)]
    pub must: Vec<Query>,
    #[serde(default)]
    pub filter: Vec<Query>,
    #[serde(default)]
    pub should: Vec<Query>,
    #[serde(default)]
    pub must_not: Vec<Query>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct KnnQuery {
    pub field: String,
    pub vector: Vec<f32>,
    pub k: usize,
    #[serde(default)]
    pub filter: Option<Box<Query>>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub model_rev: Option<String>,
    /// Maximum distance cutoff (inclusive); metric-specific (for cosine, distance = 1 - similarity).
    #[serde(default)]
    pub max_distance: Option<f64>,
    /// Minimum cosine similarity cutoff (inclusive, in [-1.0, 1.0]); aligns with Orama JS similarity cutoff.
    #[serde(default)]
    pub min_similarity: Option<f64>,
}

impl KnnQuery {
    pub fn validate(&self) -> Result<(), DslError> {
        if self.k == 0 || self.k > 4096 {
            return Err(DslError::invalid(
                "knn k must be in 1..=4096",
                "set k between 1 and 4096",
            ));
        }
        if self.vector.is_empty() || self.vector.iter().any(|v| !v.is_finite()) {
            return Err(DslError::invalid(
                "knn vector must be non-empty finite floats",
                "pass finite float32 values matching the mapped field dimension",
            ));
        }
        if let Some(d) = self.max_distance {
            if !d.is_finite() || d < 0.0 {
                return Err(DslError::invalid(
                    "knn max_distance must be a non-negative finite number",
                    "set max_distance >= 0.0",
                ));
            }
        }
        if let Some(s) = self.min_similarity {
            if !s.is_finite() || !(-1.0..=1.0).contains(&s) {
                return Err(DslError::invalid(
                    "knn min_similarity must be finite in [-1.0, 1.0]",
                    "set min_similarity between -1.0 and 1.0 (e.g. 0.75)",
                ));
            }
        }
        if let Some(f) = &self.filter {
            f.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NeuralQuery {
    pub field: String,
    pub query_text: String,
    pub k: usize,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub model_rev: Option<String>,
    #[serde(default)]
    pub filter: Option<Box<Query>>,
}

impl NeuralQuery {
    pub fn validate(&self) -> Result<(), DslError> {
        if self.query_text.trim().is_empty() || self.query_text.chars().count() > 4096 {
            return Err(DslError::invalid(
                "neural query_text must be 1..=4096 non-blank characters",
                "pass a non-empty natural-language query_text string",
            ));
        }
        if self.k == 0 || self.k > 4096 {
            return Err(DslError::invalid(
                "neural k must be in 1..=4096",
                "set k between 1 and 4096",
            ));
        }
        if let Some(f) = &self.filter {
            f.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SparseVectorQuery {
    pub field: String,
    pub tokens: BTreeMap<u32, f32>,
    pub k: usize,
    #[serde(default)]
    pub filter: Option<Box<Query>>,
}

impl SparseVectorQuery {
    pub fn validate(&self) -> Result<(), DslError> {
        if self.k == 0 || self.k > 4096 {
            return Err(DslError::invalid(
                "sparse_vector k must be in 1..=4096",
                "set k between 1 and 4096",
            ));
        }
        if self.tokens.is_empty() || self.tokens.values().any(|v| !v.is_finite()) {
            return Err(DslError::invalid(
                "sparse_vector tokens must be non-empty finite float weights keyed by u32 term id",
                "pass {\"tokens\":{\"1\":1.5,\"42\":0.8}}",
            ));
        }
        if let Some(f) = &self.filter {
            f.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HybridQuery {
    pub queries: Vec<Query>,
    #[serde(default = "default_rrf_k")]
    pub rrf_k: f64,
    #[serde(default)]
    pub weights: Option<Vec<f64>>,
}

fn default_rrf_k() -> f64 {
    60.0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MatchAllQuery {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub enum Query {
    #[serde(rename = "match_all")]
    MatchAll(MatchAllQuery),
    #[serde(rename = "match")]
    Match(BTreeMap<String, MatchQuery>),
    #[serde(rename = "multi_match")]
    MultiMatch(MultiMatchQuery),
    #[serde(rename = "term")]
    Term(BTreeMap<String, TermQuery>),
    #[serde(rename = "terms")]
    Terms(TermsQuery),
    #[serde(rename = "range")]
    Range(RangeQuery),
    #[serde(rename = "exists")]
    Exists(ExistsQuery),
    #[serde(rename = "bool")]
    Bool(BoolQuery),
    #[serde(rename = "knn")]
    Knn(KnnQuery),
    #[serde(rename = "neural")]
    Neural(NeuralQuery),
    #[serde(rename = "sparse_vector")]
    SparseVector(SparseVectorQuery),
    #[serde(rename = "hybrid")]
    Hybrid(HybridQuery),
}

impl Query {
    pub fn validate(&self) -> Result<(), DslError> {
        match self {
            Self::MatchAll(_) => Ok(()),
            Self::Match(map) => {
                if map.len() != 1 {
                    return Err(DslError::invalid(
                        "match query must specify exactly one field",
                        "use {\"match\":{\"title\":\"search terms\"}} or multi_match",
                    ));
                }
                for q in map.values() {
                    if let Some(f) = q.fuzziness() {
                        f.validate()?;
                    }
                }
                Ok(())
            }
            Self::MultiMatch(m) => {
                if m.fields.is_empty() {
                    return Err(DslError::invalid(
                        "multi_match requires at least one field",
                        "pass \"fields\":[\"title\",\"body\"]",
                    ));
                }
                if let Some(f) = &m.fuzziness {
                    f.validate()?;
                }
                Ok(())
            }
            Self::Term(map) => {
                if map.len() != 1 {
                    return Err(DslError::invalid(
                        "term query must specify exactly one field",
                        "use {\"term\":{\"category\":\"books\"}}",
                    ));
                }
                Ok(())
            }
            Self::Terms(t) => {
                if t.0.len() != 1 {
                    return Err(DslError::invalid(
                        "terms query must specify exactly one field",
                        "use {\"terms\":{\"category\":[\"a\",\"b\"]}}",
                    ));
                }
                Ok(())
            }
            Self::Range(r) => {
                if r.0.len() != 1 {
                    return Err(DslError::invalid(
                        "range query must specify exactly one field",
                        "use {\"range\":{\"price\":{\"lte\":50}}}",
                    ));
                }
                Ok(())
            }
            Self::Exists(e) => {
                if e.field.is_empty() {
                    return Err(DslError::invalid(
                        "exists query requires a field name",
                        "use {\"exists\":{\"field\":\"category\"}}",
                    ));
                }
                Ok(())
            }
            Self::Bool(b) => {
                for q in b
                    .must
                    .iter()
                    .chain(&b.filter)
                    .chain(&b.should)
                    .chain(&b.must_not)
                {
                    q.validate()?;
                }
                Ok(())
            }
            Self::Knn(k) => k.validate(),
            Self::Neural(n) => n.validate(),
            Self::SparseVector(s) => s.validate(),
            Self::Hybrid(h) => {
                if h.queries.len() < 2 {
                    return Err(DslError::invalid(
                        "hybrid query requires at least 2 sub-queries",
                        "combine e.g. a match query and a knn query",
                    ));
                }
                if let Some(w) = &h.weights {
                    if w.len() != h.queries.len() || w.iter().any(|x| !x.is_finite() || *x <= 0.0) {
                        return Err(DslError::invalid(
                            "hybrid weights must be positive finite numbers matching queries length",
                            "remove weights for equal RRF or match weights length to queries",
                        ));
                    }
                }
                for q in &h.queries {
                    q.validate()?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RescoreSpec {
    pub window_size: usize,
    #[serde(default)]
    pub reranker: Option<String>,
    #[serde(default)]
    pub query_text: Option<String>,
    #[serde(default)]
    pub text_field: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TermsAgg {
    pub field: String,
    #[serde(default = "default_agg_size")]
    pub size: usize,
}

fn default_agg_size() -> usize {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RangeBucketDef {
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub from: Option<f64>,
    #[serde(default)]
    pub to: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RangeAgg {
    pub field: String,
    pub ranges: Vec<RangeBucketDef>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DateHistogramAgg {
    pub field: String,
    pub fixed_interval: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StatsAgg {
    pub field: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub enum AggSpec {
    #[serde(rename = "terms")]
    Terms(TermsAgg),
    #[serde(rename = "range")]
    Range(RangeAgg),
    #[serde(rename = "date_histogram")]
    DateHistogram(DateHistogramAgg),
    #[serde(rename = "stats")]
    Stats(StatsAgg),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct SortSpec(pub BTreeMap<String, SortOrder>);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum SourceFilter {
    Enabled(bool),
    Fields(Vec<String>),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    #[serde(default)]
    pub query: Option<Query>,
    #[serde(default)]
    pub knn: Option<KnnQuery>,
    #[serde(default = "default_size")]
    pub size: usize,
    #[serde(default)]
    pub from: usize,
    #[serde(default)]
    pub sort: Vec<SortSpec>,
    #[serde(default)]
    pub aggs: BTreeMap<String, AggSpec>,
    #[serde(default)]
    pub rescore: Option<RescoreSpec>,
    #[serde(rename = "_source", default)]
    pub source: Option<SourceFilter>,
    #[serde(default)]
    pub routing: Option<String>,
}

fn default_size() -> usize {
    10
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: None,
            knn: None,
            size: default_size(),
            from: 0,
            sort: Vec::new(),
            aggs: BTreeMap::new(),
            rescore: None,
            source: None,
            routing: None,
        }
    }
}

impl SearchRequest {
    pub fn parse_json(raw: &str) -> Result<Self, DslError> {
        let req: Self = crate::request_json::strict_json(raw).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("unknown field") || msg.contains("unknown variant") {
                DslError::unsupported(
                    "_search",
                    msg,
                    "v1 _search supports query(match_all, match, multi_match, term, terms, range, exists, bool, knn, hybrid), knn, size, from, sort, aggs(terms, range, date_histogram, stats), rescore, _source",
                )
            } else {
                DslError::Parse {
                    reason: msg,
                    hint: "supply valid ES/OS _search JSON".to_string(),
                }
            }
        })?;
        req.validate()?;
        Ok(req)
    }

    pub fn validate(&self) -> Result<(), DslError> {
        if self.size > 1000 {
            return Err(DslError::invalid(
                "size exceeds maximum 1000",
                "set size <= 1000 and paginate with from",
            ));
        }
        if self.from.saturating_add(self.size) > 10_000 {
            return Err(DslError::invalid(
                "from + size exceeds 10000 window limit",
                "narrow filters or lower from + size",
            ));
        }
        if let Some(q) = &self.query {
            q.validate()?;
        }
        if let Some(k) = &self.knn {
            k.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShardStats {
    pub total: u32,
    pub successful: u32,
    pub skipped: u32,
    pub failed: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TotalHits {
    pub value: u64,
    pub relation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Hit {
    #[serde(rename = "_index")]
    pub index: String,
    #[serde(rename = "_id")]
    pub id: String,
    #[serde(rename = "_score")]
    pub score: Option<f64>,
    #[serde(rename = "_source", skip_serializing_if = "Option::is_none")]
    pub source: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HitsMeta {
    pub total: TotalHits,
    pub max_score: Option<f64>,
    pub hits: Vec<Hit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AggBucket {
    pub key: Value,
    pub doc_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum AggResult {
    Buckets {
        buckets: Vec<AggBucket>,
    },
    Stats {
        count: u64,
        min: Option<f64>,
        max: Option<f64>,
        avg: Option<f64>,
        sum: f64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StrategyMeta {
    pub mode: String,
    pub approximate: bool,
    pub candidates_evaluated: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SearchResponse {
    pub took: u64,
    pub timed_out: bool,
    #[serde(rename = "_shards")]
    pub shards: ShardStats,
    pub hits: HitsMeta,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aggregations: BTreeMap<String, AggResult>,
    #[serde(rename = "_strategy")]
    pub strategy: StrategyMeta,
}
