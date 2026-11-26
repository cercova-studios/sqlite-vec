use crate::error::DslError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
#[serde(deny_unknown_fields)]
pub struct IndexSettings {
    #[serde(default = "default_shards")]
    pub number_of_shards: u32,
    #[serde(default)]
    pub routing: RoutingPolicy,
    #[serde(default)]
    pub versioned: bool,
    #[serde(default)]
    pub storage: StorageMode,
}

fn default_shards() -> u32 {
    1
}

impl Default for IndexSettings {
    fn default() -> Self {
        Self {
            number_of_shards: 1,
            routing: RoutingPolicy::Hash,
            versioned: false,
            storage: StorageMode::Sqlite,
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
    pub model_id: Option<String>,
    #[serde(default)]
    pub model_rev: Option<String>,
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
        let req: Self = serde_json::from_str(raw).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("unknown field") {
                DslError::unsupported(
                    "index_mapping",
                    msg,
                    "v1 supports settings(number_of_shards, routing, versioned, storage) and mappings.properties",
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
        if self.settings.number_of_shards == 0 || self.settings.number_of_shards > 64 {
            return Err(DslError::invalid(
                "number_of_shards must be between 1 and 64",
                "set settings.number_of_shards to 1..=64",
            ));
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
                }
                _ => {
                    if field.dimension.is_some()
                        || field.space_type.is_some()
                        || field.index_kind.is_some()
                    {
                        return Err(DslError::invalid(
                            format!("field '{name}' only allows vector options on knn_vector"),
                            "remove dimension/space_type/index_kind or change type to knn_vector",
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
