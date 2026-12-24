use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DslError {
    #[error("unsupported ES/OS clause '{clause}': {reason}")]
    UnsupportedClause {
        clause: String,
        reason: String,
        hint: String,
    },
    #[error("invalid request: {reason}")]
    InvalidInput { reason: String, hint: String },
    #[error("parse error: {reason}")]
    Parse { reason: String, hint: String },
    #[error("index not found: {index}")]
    IndexNotFound { index: String },
    #[error("index already exists: {index}")]
    IndexAlreadyExists { index: String },
    #[error("document not found: {index}/{id}")]
    DocNotFound { index: String, id: String },
    #[error("conflict: {reason}")]
    Conflict { reason: String, hint: String },
    #[error("embedding space mismatch: {reason}")]
    SpaceMismatch { reason: String, hint: String },
    #[error("graph budget exhausted: {0}")]
    GraphLimit(&'static str),
    #[error("request cancelled")]
    Cancelled,
    #[error("storage error: {reason}")]
    Storage { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorBody {
    #[serde(rename = "type")]
    pub error_type: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
    pub status: u16,
}

impl DslError {
    pub fn unsupported(
        clause: impl Into<String>,
        reason: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self::UnsupportedClause {
            clause: clause.into(),
            reason: reason.into(),
            hint: hint.into(),
        }
    }

    pub fn invalid(reason: impl Into<String>, hint: impl Into<String>) -> Self {
        Self::InvalidInput {
            reason: reason.into(),
            hint: hint.into(),
        }
    }

    pub fn http_status(&self) -> u16 {
        match self {
            Self::UnsupportedClause { .. } | Self::InvalidInput { .. } | Self::Parse { .. } => 400,
            Self::IndexNotFound { .. } | Self::DocNotFound { .. } => 404,
            Self::IndexAlreadyExists { .. }
            | Self::Conflict { .. }
            | Self::SpaceMismatch { .. } => 409,
            Self::GraphLimit(_) => 413,
            Self::Cancelled => 499,
            Self::Storage { .. } => 500,
        }
    }

    /// AXI exit code contract: 0 ok, 1 runtime/storage failure, 2 invalid usage/input.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::UnsupportedClause { .. } | Self::InvalidInput { .. } | Self::Parse { .. } => 2,
            _ => 1,
        }
    }

    pub fn envelope(&self) -> ErrorEnvelope {
        let (error_type, reason, hint) = match self {
            Self::UnsupportedClause {
                clause,
                reason,
                hint,
            } => (
                "unsupported_clause".to_string(),
                format!("unsupported clause '{clause}': {reason}"),
                Some(hint.clone()),
            ),
            Self::InvalidInput { reason, hint } => (
                "invalid_input".to_string(),
                reason.clone(),
                Some(hint.clone()),
            ),
            Self::Parse { reason, hint } => (
                "parsing_exception".to_string(),
                reason.clone(),
                Some(hint.clone()),
            ),
            Self::IndexNotFound { index } => (
                "index_not_found_exception".to_string(),
                format!("no such index [{index}]"),
                Some(format!("create it first with PUT /{index}")),
            ),
            Self::IndexAlreadyExists { index } => (
                "resource_already_exists_exception".to_string(),
                format!("index [{index}] already exists"),
                Some(format!("query /{index}/_search or DELETE /{index} --execute")),
            ),
            Self::DocNotFound { index, id } => (
                "document_missing_exception".to_string(),
                format!("document [{id}] not found in index [{index}]"),
                Some(format!("verify document id via POST /{index}/_search")),
            ),
            Self::Conflict { reason, hint } => (
                "version_conflict_engine_exception".to_string(),
                reason.clone(),
                Some(hint.clone()),
            ),
            Self::SpaceMismatch { reason, hint } => (
                "vector_space_mismatch".to_string(),
                reason.clone(),
                Some(hint.clone()),
            ),
            Self::GraphLimit(code) => (
                code.to_string(),
                "graph budget exhausted".to_string(),
                Some("reduce the graph or increase the request budget within the allowed range".to_string()),
            ),
            Self::Cancelled => (
                "request_cancelled".to_string(),
                "operation cancelled before completion".to_string(),
                Some("retry the request or raise query limits".to_string()),
            ),
            Self::Storage { reason } => ("storage_exception".to_string(), reason.clone(), None),
        };
        ErrorEnvelope {
            error: ErrorBody {
                error_type,
                reason,
                hint,
            },
            status: self.http_status(),
        }
    }
}
