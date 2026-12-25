use crate::error::DslError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::num::{NonZeroU8, NonZeroU32};

pub fn is_valid_identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && (b.is_ascii_digit() || b == b'-')))
        && !name.starts_with('_')
}

pub fn is_valid_field_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
        && !name.starts_with('_')
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RoutingPolicy {
    #[default]
    Hash,
    Tenant,
    Time,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum StorageMode {
    #[default]
    Sqlite,
    Tiered,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelBackend {
    Http {
        url: String,
        model: String,
        #[serde(default)]
        dimensions: Option<usize>,
        #[serde(default)]
        api_key_env: Option<String>,
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u64,
    },
    Subprocess {
        command: Vec<String>,
        #[serde(default)]
        dimensions: Option<usize>,
        #[serde(default = "default_true")]
        persistent: bool,
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u64,
    },
}

fn default_timeout_ms() -> u64 {
    15_000
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct IndexSettings {
    #[serde(default = "default_shards")]
    pub number_of_shards: u32,
    #[serde(default)]
    pub routing: RoutingPolicy,
    #[serde(default)]
    pub routing_field: Option<String>,
    #[serde(default)]
    pub time_bucket_secs: Option<i64>,
    #[serde(default)]
    pub versioned: bool,
    #[serde(default)]
    pub storage: StorageMode,
    #[serde(default)]
    pub cold_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal_batch_docs: Option<NonZeroU32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_embed_batch_size: Option<NonZeroU8>,
    #[serde(default)]
    pub embedders: BTreeMap<String, ModelBackend>,
    #[serde(default)]
    pub rerankers: BTreeMap<String, ModelBackend>,
}

fn default_shards() -> u32 {
    1
}

impl Default for IndexSettings {
    fn default() -> Self {
        Self {
            number_of_shards: 1,
            routing: RoutingPolicy::Hash,
            routing_field: None,
            time_bucket_secs: None,
            versioned: false,
            storage: StorageMode::Sqlite,
            cold_uri: None,
            seal_batch_docs: None,
            auto_embed_batch_size: None,
            embedders: BTreeMap::new(),
            rerankers: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Text,
    Keyword,
    Long,
    Integer,
    Double,
    Float,
    Boolean,
    Date,
    KnnVector,
    SparseVector,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VectorMetric {
    #[default]
    L2,
    Cosine,
    InnerProduct,
}

impl VectorMetric {
    pub fn vec0_metric_name(self) -> &'static str {
        match self {
            Self::L2 => "l2",
            Self::Cosine => "cosine",
            Self::InnerProduct => "l2",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VectorIndexKind {
    #[default]
    Flat,
    Hnsw,
    Ivf,
    Diskann,
    Rescore,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct VectorIndexOptions {
    #[serde(default)]
    pub m: Option<usize>,
    #[serde(default)]
    pub ef_construction: Option<usize>,
    #[serde(default)]
    pub ef_search: Option<usize>,
    #[serde(default)]
    pub cache_mb: Option<usize>,
    #[serde(default)]
    pub quantizer: Option<String>,
    #[serde(default)]
    pub oversample: Option<usize>,
    #[serde(default)]
    pub neighbor_quantizer: Option<String>,
    #[serde(default)]
    pub n_neighbors: Option<usize>,
    #[serde(default)]
    pub nlist: Option<usize>,
    #[serde(default)]
    pub nprobe: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FieldMapping {
    #[serde(rename = "type")]
    pub kind: FieldKind,
    #[serde(default)]
    pub dimension: Option<usize>,
    #[serde(default)]
    pub space_type: Option<VectorMetric>,
    #[serde(default)]
    pub index_kind: Option<VectorIndexKind>,
    #[serde(default)]
    pub index_options: Option<VectorIndexOptions>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub model_rev: Option<String>,
    /// Optional text field name used to auto-embed documents when raw vector is omitted.
    #[serde(default)]
    pub source_field: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct Mappings {
    #[serde(default)]
    pub properties: BTreeMap<String, FieldMapping>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct CreateIndexRequest {
    #[serde(default)]
    pub settings: IndexSettings,
    #[serde(default)]
    pub mappings: Mappings,
}

impl CreateIndexRequest {
    pub fn parse_json(raw: &str) -> Result<Self, DslError> {
        let req: Self = crate::request_json::strict_json(raw).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("unknown field") || msg.contains("unknown variant") {
                DslError::unsupported(
                    "index_mapping",
                    msg,
                    "v1 supports settings(number_of_shards, routing, versioned, storage, embedders, rerankers) and mappings.properties",
                )
            } else {
                DslError::Parse {
                    reason: msg,
                    hint: "supply valid ES/OS index creation JSON".to_string(),
                }
            }
        })?;
        req.validate()?;
        Ok(req)
    }

    pub fn validate(&self) -> Result<(), DslError> {
        if self.settings.auto_embed_batch_size.is_some_and(|n| n.get() > 16) {
            return Err(DslError::invalid(
                "auto_embed_batch_size must be between 1 and 16",
                "set settings.auto_embed_batch_size to 1..=16",
            ));
        }
        if self.settings.seal_batch_docs.is_some() && self.settings.storage != StorageMode::Tiered {
            return Err(DslError::invalid(
                "seal_batch_docs requires tiered storage",
                "set settings.storage to tiered or omit settings.seal_batch_docs",
            ));
        }
        if self.settings.number_of_shards == 0 || self.settings.number_of_shards > 64 {
            return Err(DslError::invalid(
                "number_of_shards must be between 1 and 64",
                "set settings.number_of_shards to 1..=64",
            ));
        }
        for (name, backend) in self
            .settings
            .embedders
            .iter()
            .chain(self.settings.rerankers.iter())
        {
            if name.is_empty() || name.len() > 128 {
                return Err(DslError::invalid(
                    format!("invalid model name '{name}'"),
                    "use a non-empty model identifier <= 128 chars",
                ));
            }
            if let ModelBackend::Subprocess { command, .. } = backend {
                if command.is_empty() || command.len() > 16 {
                    return Err(DslError::invalid(
                        format!("subprocess model '{name}' command must have 1..=16 args"),
                        "pass [\"/abs/path/to/bin\", ...]",
                    ));
                }
            }
        }
        for (name, field) in &self.mappings.properties {
            if !is_valid_field_name(name) {
                return Err(DslError::invalid(
                    format!("invalid field name '{name}'"),
                    "use ASCII identifiers [a-zA-Z][a-zA-Z0-9_]* not starting with '_'",
                ));
            }
            match field.kind {
                FieldKind::KnnVector => {
                    let dim = field.dimension.ok_or_else(|| {
                        DslError::invalid(
                            format!("knn_vector field '{name}' requires 'dimension'"),
                            "add \"dimension\": 768 (1..=4096) to the field mapping",
                        )
                    })?;
                    if !(1..=4096).contains(&dim) {
                        return Err(DslError::invalid(
                            format!("knn_vector '{name}' dimension {dim} out of range 1..=4096"),
                            "choose a dimension between 1 and 4096",
                        ));
                    }
                    let kind = field.index_kind.unwrap_or(VectorIndexKind::Flat);
                    let opts = field.index_options.as_ref();
                    if kind == VectorIndexKind::Diskann {
                        let q = opts
                            .and_then(|o| o.neighbor_quantizer.as_deref())
                            .unwrap_or("int8");
                        if q != "binary" && q != "int8" {
                            return Err(DslError::invalid(
                                format!("diskann neighbor_quantizer '{q}' invalid"),
                                "use neighbor_quantizer \"binary\" or \"int8\"",
                            ));
                        }
                        if q == "binary" && dim % 8 != 0 {
                            return Err(DslError::invalid(
                                format!("diskann binary quantizer requires dimension divisible by 8, got {dim}"),
                                "use neighbor_quantizer \"int8\" or a multiple-of-8 dimension",
                            ));
                        }
                    }
                    if kind == VectorIndexKind::Rescore {
                        let q = opts
                            .and_then(|o| o.quantizer.as_deref())
                            .unwrap_or("int8");
                        if q != "bit" && q != "int8" {
                            return Err(DslError::invalid(
                                format!("rescore quantizer '{q}' invalid"),
                                "use quantizer \"bit\" or \"int8\"",
                            ));
                        }
                        if q == "bit" && dim % 8 != 0 {
                            return Err(DslError::invalid(
                                format!("rescore bit quantizer requires dimension divisible by 8, got {dim}"),
                                "use quantizer \"int8\" or a multiple-of-8 dimension",
                            ));
                        }
                    }
                }
                FieldKind::SparseVector => {
                    if field.dimension.is_some() || field.index_kind.is_some() {
                        return Err(DslError::invalid(
                            format!("sparse_vector '{name}' does not take dimension or index_kind"),
                            "remove dimension/index_kind from sparse_vector mapping",
                        ));
                    }
                }
                _ => {
                    if field.dimension.is_some()
                        || field.space_type.is_some()
                        || field.index_kind.is_some()
                        || field.index_options.is_some()
                    {
                        return Err(DslError::invalid(
                            format!("field '{name}' only allows vector options on knn_vector"),
                            "remove vector options or change type to knn_vector",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexInfo {
    pub index: String,
    pub docs_count: u64,
    pub deleted_count: u64,
    pub shards: u32,
    pub versioned: bool,
    pub storage: StorageMode,
    pub fields: usize,
}
