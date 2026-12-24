use crate::error::DslError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BulkAction {
    Index,
    Create,
    Delete,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BulkOp {
    pub action: BulkAction,
    pub index: Option<String>,
    pub id: String,
    pub source: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionMeta {
    #[serde(rename = "_index")]
    index: Option<String>,
    #[serde(rename = "_id")]
    id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
enum ActionLine {
    #[serde(rename = "index")]
    Index(ActionMeta),
    #[serde(rename = "create")]
    Create(ActionMeta),
    #[serde(rename = "delete")]
    Delete(ActionMeta),
}

pub fn parse_bulk_ndjson(body: &str, default_index: Option<&str>) -> Result<Vec<BulkOp>, DslError> {
    let mut lines = body
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .peekable();
    let mut ops = Vec::new();

    while let Some((line_no, raw_action)) = lines.next() {
        let action: ActionLine = crate::request_json::strict_json(raw_action).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("unknown variant") || msg.contains("unknown field") {
                DslError::unsupported(
                    format!("_bulk line {}", line_no + 1),
                    msg,
                    "v1 _bulk supports only index, create, and delete actions with _id/_index",
                )
            } else {
                DslError::Parse {
                    reason: format!("_bulk line {}: {msg}", line_no + 1),
                    hint: "send newline-delimited JSON action/document pairs".to_string(),
                }
            }
        })?;

        let (kind, meta, needs_body) = match action {
            ActionLine::Index(m) => (BulkAction::Index, m, true),
            ActionLine::Create(m) => (BulkAction::Create, m, true),
            ActionLine::Delete(m) => (BulkAction::Delete, m, false),
        };

        let id = meta.id.filter(|s| !s.is_empty()).ok_or_else(|| {
            DslError::invalid(
                format!("_bulk line {} missing non-empty '_id'", line_no + 1),
                "supply {\"index\":{\"_id\":\"doc-1\"}} on every bulk action line",
            )
        })?;

        let index = meta.index.or_else(|| default_index.map(ToOwned::to_owned));
        let source = if needs_body {
            let (doc_line_no, raw_doc) = lines.next().ok_or_else(|| {
                DslError::Parse {
                    reason: format!("_bulk line {} missing document source line", line_no + 1),
                    hint: "each index/create action line must be followed by a JSON object line"
                        .to_string(),
                }
            })?;
            let val: Value = crate::request_json::strict_json(raw_doc).map_err(|e| DslError::Parse {
                reason: format!("_bulk line {}: {e}", doc_line_no + 1),
                hint: "document payload must be a valid JSON object".to_string(),
            })?;
            if !val.is_object() {
                return Err(DslError::invalid(
                    format!("_bulk line {} document must be a JSON object", doc_line_no + 1),
                    "wrap fields inside {...}",
                ));
            }
            Some(val)
        } else {
            None
        };

        ops.push(BulkOp {
            action: kind,
            index,
            id,
            source,
        });
    }

    if ops.is_empty() {
        return Err(DslError::invalid(
            "empty _bulk payload",
            "provide at least one NDJSON action pair",
        ));
    }
    Ok(ops)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BulkItemResult {
    pub action: BulkAction,
    pub id: String,
    pub status: u16,
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BulkResponse {
    pub took: u64,
    pub errors: bool,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    pub items: Vec<BulkItemResult>,
}
