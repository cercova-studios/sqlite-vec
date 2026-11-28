use crate::{
    bulk::BulkResponse,
    error::ErrorEnvelope,
    mapping::IndexInfo,
    query::{AggResult, SearchResponse},
};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Json,
    Toon,
}

#[derive(Debug, Clone)]
pub struct RenderOptions {
    pub format: OutputFormat,
    /// AXI Principle 2: limit default CLI/MCP hit projection to essential fields.
    pub fields: Option<Vec<String>>,
    /// AXI Principle 3: truncate long text values unless `--full` is enabled.
    pub max_chars: usize,
    pub full: bool,
    pub index_hint: Option<String>,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            format: OutputFormat::Toon,
            fields: None,
            max_chars: 200,
            full: false,
            index_hint: None,
        }
    }
}

fn toon_cell(raw: &str, max_chars: usize, full: bool) -> String {
    let cleaned = raw.replace(['\n', '\r'], " ");
    let truncated = if !full && cleaned.chars().count() > max_chars {
        let head: String = cleaned.chars().take(max_chars).collect();
        format!(
            "{head}...[truncated: {} chars; pass --full]",
            cleaned.chars().count()
        )
    } else {
        cleaned
    };
    if truncated.contains(',') || truncated.contains('"') || truncated.starts_with(' ') || truncated.ends_with(' ') {
        format!("\"{}\"", truncated.replace('"', "\"\""))
    } else {
        truncated
    }
}

fn value_cell(v: Option<&Value>, max_chars: usize, full: bool) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => toon_cell(s, max_chars, full),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(other) => toon_cell(&other.to_string(), max_chars, full),
    }
}

pub fn render_search(resp: &SearchResponse, opts: &RenderOptions) -> String {
    if opts.format == OutputFormat::Json {
        return serde_json::to_string(resp).expect("serialize SearchResponse");
    }

    let mut out = String::new();
    // AXI Principle 4: Pre-computed aggregates/summary first.
    out.push_str(&format!(
        "summary:\n  total: {}\n  returned: {}\n  took_ms: {}\n  strategy: {}\n  approximate: {}\n",
        resp.hits.total.value,
        resp.hits.hits.len(),
        resp.took,
        resp.strategy.mode,
        resp.strategy.approximate
    ));

    // AXI Principle 5: Definitive empty states + AXI Principle 9: contextual next steps.
    if resp.hits.hits.is_empty() {
        let idx = opts.index_hint.as_deref().unwrap_or("index");
        out.push_str(&format!("status: 0 hits found in '{idx}'\n"));
        out.push_str("next[2]:\n");
        out.push_str(&format!(
            "  Retry '{idx}' with match fuzziness=AUTO or relaxed filter bounds\n"
        ));
        out.push_str(&format!(
            "  Inspect indexed documents with: vecsearch search {idx} '{{\"query\":{{\"match_all\":{{}}}}}}'\n"
        ));
        return out;
    }

    // AXI Principle 2: Minimal default schema (id, score + up to 2 concise scalar fields).
    let extra_cols: Vec<String> = if let Some(explicit) = &opts.fields {
        explicit.clone()
    } else {
        let mut inferred = Vec::new();
        if let Some(Value::Object(obj)) = resp.hits.hits[0].source.as_ref() {
            for preferred in ["title", "name", "category", "body", "text", "summary"] {
                if obj.contains_key(preferred) && inferred.len() < 2 {
                    inferred.push(preferred.to_string());
                }
            }
            for (k, v) in obj {
                if inferred.len() >= 2 {
                    break;
                }
                if !inferred.contains(k) && !v.is_array() && !v.is_object() {
                    inferred.push(k.clone());
                }
            }
        }
        inferred
    };

    let mut header_cols = vec!["id".to_string(), "score".to_string()];
    header_cols.extend(extra_cols.iter().cloned());
    out.push_str(&format!(
        "hits[{}]{{{}}}:\n",
        resp.hits.hits.len(),
        header_cols.join(",")
    ));

    for hit in &resp.hits.hits {
        let mut row = Vec::with_capacity(header_cols.len());
        row.push(toon_cell(&hit.id, opts.max_chars, opts.full));
        row.push(
            hit.score
                .map(|s| format!("{s:.4}"))
                .unwrap_or_default(),
        );
        let obj = hit.source.as_ref().and_then(Value::as_object);
        for col in &extra_cols {
            row.push(value_cell(obj.and_then(|m| m.get(col)), opts.max_chars, opts.full));
        }
        out.push_str("  ");
        out.push_str(&row.join(","));
        out.push('\n');
    }

    for (name, agg) in &resp.aggregations {
        match agg {
            AggResult::Buckets { buckets } => {
                out.push_str(&format!(
                    "agg_{name}[{}]{{key,doc_count}}:\n",
                    buckets.len()
                ));
                for b in buckets {
                    out.push_str(&format!(
                        "  {},{}\n",
                        value_cell(Some(&b.key), opts.max_chars, opts.full),
                        b.doc_count
                    ));
                }
            }
            AggResult::Stats {
                count,
                min,
                max,
                avg,
                sum,
            } => {
                out.push_str(&format!(
                    "agg_{name}:\n  count: {count}\n  min: {}\n  max: {}\n  avg: {}\n  sum: {sum:.4}\n",
                    min.map(|v| format!("{v:.4}")).unwrap_or_else(|| "null".into()),
                    max.map(|v| format!("{v:.4}")).unwrap_or_else(|| "null".into()),
                    avg.map(|v| format!("{v:.4}")).unwrap_or_else(|| "null".into()),
                ));
            }
        }
    }

    // AXI Principle 9: Contextual next step hint.
    let first = &resp.hits.hits[0];
    out.push_str("next[1]:\n");
    out.push_str(&format!(
        "  Fetch full document: vecsearch get {} {} --full\n",
        first.index, first.id
    ));
    out
}

pub fn render_indices(indices: &[IndexInfo], format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        return serde_json::to_string(indices).expect("serialize IndexInfo");
    }
    if indices.is_empty() {
        return "status: 0 indices found\nnext[1]:\n  Create an index: vecsearch create <name> '<mapping-json>'\n"
            .to_string();
    }
    let mut out = format!(
        "indices[{}]{{index,docs_count,deleted_count,shards,versioned,storage,fields}}:\n",
        indices.len()
    );
    for info in indices {
        out.push_str(&format!(
            "  {},{},{},{},{},{:?},{}\n",
            info.index,
            info.docs_count,
            info.deleted_count,
            info.shards,
            info.versioned,
            info.storage,
            info.fields
        ));
    }
    out
}

pub fn render_bulk(resp: &BulkResponse, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        return serde_json::to_string(resp).expect("serialize BulkResponse");
    }
    let mut out = format!(
        "summary:\n  items: {}\n  errors: {}\n  dry_run: {}\n  took_ms: {}\n",
        resp.items.len(),
        resp.errors,
        resp.dry_run,
        resp.took
    );
    if let Some(rev) = resp.revision {
        out.push_str(&format!("  revision: {rev}\n"));
    }
    if let Some(req) = &resp.request_id {
        out.push_str(&format!("  request_id: {req}\n"));
    }
    out.push_str(&format!(
        "items[{}]{{action,id,status,result}}:\n",
        resp.items.len()
    ));
    for item in &resp.items {
        out.push_str(&format!(
            "  {:?},{},{},{}\n",
            item.action, item.id, item.status, item.result
        ));
    }
    if resp.dry_run {
        out.push_str("next[1]:\n  Re-run with --execute to commit these changes\n");
    }
    out
}

pub fn render_error(env: &ErrorEnvelope, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        return serde_json::to_string(env).expect("serialize ErrorEnvelope");
    }
    let mut out = format!(
        "error:\n  status: {}\n  type: {}\n  reason: {}\n",
        env.status, env.error.error_type, env.error.reason
    );
    if let Some(hint) = &env.error.hint {
        out.push_str(&format!("next[1]:\n  {hint}\n"));
    }
    out
}
