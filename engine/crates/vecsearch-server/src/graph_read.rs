//! Opt-in evaluation transport. The caller never supplies SQL or a file path.
mod evidence;
use rmcp::{
    ErrorData, RoleServer,
    model::*,
    service::{RequestContext, TxJsonRpcMessage},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io::Write, sync::Arc};
use vecsearch_core::{
    Engine,
    graph::{
        Control, REQUEST_BYTES,
        runtime::{MAX_BYTES, MAX_WORK, Meter},
    },
};
use vecsearch_dsl::DslError;

pub fn schema() -> Value {
    let request = json!({
        "type":"object","additionalProperties":false,
        "properties":{
            "generation":{"type":"integer"},"node_type":{"type":"string"},"edge_type":{"type":"string"},
            "cypher":{"type":"string"},"params":{"type":"object"},
            "tool":{"enum":["describe","query","explore","find","neighbors","path","impact","verify","fetch"]},
            "view":{"enum":["compact","expanded"]},"context":{"type":"boolean"},
            "args":{"type":"object","description":"Use describe with {} first. For query supply op. Use id or name and optional zone for find, id for neighbors and impact, id and to for path, add via for verify, or ref with the exact citation object for fetch."}
        },
        "oneOf":[
            {"required":["tool","args"],"properties":{"tool":{"const":"describe"},"args":{"maxProperties":0}},"maxProperties":2},
            {"required":["generation","node_type","edge_type","cypher"],"not":{"anyOf":[{"required":["tool"]},{"required":["args"]},{"required":["view"]},{"required":["context"]}]}},
            {"required":["generation","node_type","edge_type","tool","args"],"properties":{"tool":{"not":{"const":"describe"}}},"not":{"anyOf":[{"required":["cypher"]},{"required":["params"]}]}}
        ],
        "examples":[{"tool":"describe","args":{}},{"generation":1,"node_type":"Function","edge_type":"CALLS","tool":"query","args":{"op":"path","id":1,"to":4}}]
    });
    json!({"type":"object","required":["index","query"],"additionalProperties":false,
        "properties":{"index":{"type":"string"},"query":{"type":"object",
        "required":["work","bytes","request"],"additionalProperties":false,"properties":{
        "work":{"type":"integer","minimum":1,"maximum":MAX_WORK},
        "bytes":{"type":"integer","minimum":1,"maximum":MAX_BYTES},"request":request}}}})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    work: u64,
    bytes: usize,
    request: Value,
}

#[derive(Clone, Debug)]
pub(crate) enum Failure {
    Invalid,
    Candidates(Vec<Value>, bool),
    Empty,
    Unavailable,
    Stale,
    Limit,
    Denied,
    Cancelled,
}

impl From<DslError> for Failure {
    fn from(error: DslError) -> Self {
        match error {
            DslError::Cancelled => Self::Cancelled,
            DslError::GraphLimit(_) => Self::Limit,
            DslError::Conflict { .. } => Self::Stale,
            DslError::IndexNotFound { .. }
            | DslError::DocNotFound { .. }
            | DslError::Storage { .. } => Self::Unavailable,
            DslError::UnsupportedClause { .. } => Self::Denied,
            _ => Self::Invalid,
        }
    }
}

impl Failure {
    fn envelope(&self) -> Value {
        let (category, field, action) = match self {
            Self::Invalid => ("invalid_request", "request", Some("correct_request")),
            Self::Candidates(..) => ("ambiguous_entity", "request.args", Some("specify_id")),
            Self::Empty => ("empty_scope", "request", Some("revise_filter")),
            Self::Unavailable => ("unavailable_evidence", "index", None),
            Self::Stale => (
                "stale_generation",
                "request.generation",
                Some("refresh_generation"),
            ),
            Self::Limit => ("exhausted_allowance", "query", Some("reduce_scope")),
            Self::Denied => ("denied", "request", None),
            Self::Cancelled => ("cancelled", "query", None),
        };
        let mut error = json!({"category":category,"field":field});
        if let Self::Candidates(candidates, more) = self {
            error["candidates"] = json!(candidates);
            error["clipped"] = json!(more);
        }
        if let Some(action) = action {
            error["action"] = json!(action);
        }
        json!({"error":error})
    }
}

#[derive(Deserialize)]
struct Request {
    generation: i64,
    node_type: String,
    edge_type: String,
    #[serde(flatten)]
    operation: Operation,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Operation {
    Pattern {
        cypher: String,
        #[serde(default = "empty_params")]
        params: Value,
    },
    Tool {
        tool: String,
        args: Value,
        #[serde(default)]
        view: evidence::View,
        #[serde(default)]
        context: bool,
    },
}

fn empty_params() -> Value {
    json!({})
}

fn pattern(
    graph: &vecsearch_core::graph::read::GraphRead<'_>,
    scope: vecsearch_core::graph::read::Scope<'_>,
    cypher: &str,
    params: &Value,
    meter: &Meter,
) -> Result<Value, DslError> {
    let read = vecsearch_core::graph::compiler::Read::parse(cypher)?;
    let checked = graph.bind(read, params)?;
    let mut rows = vec![];
    let mut remaining = meter.bytes();
    checked.execute(|row| {
        meter.charge(1)?;
        let size = serde_json::to_vec(&row)
            .map_err(|_| DslError::GraphLimit("output_limit"))?
            .len();
        remaining = remaining
            .checked_sub(size)
            .ok_or(DslError::GraphLimit("output_limit"))?;
        rows.push(row);
        Ok(())
    })?;
    Ok(
        json!({"generation":scope.generation,"graph":scope.graph,"node_type":scope.node_type,
        "edge_type":scope.edge_type,"columns":checked.columns(),"rows":rows}),
    )
}

pub(crate) fn evaluate(
    engine: &Engine,
    index: &str,
    request: Value,
    meter: &Meter,
) -> Result<Value, Failure> {
    use vecsearch_core::graph::read::{KeyKind, Scope};
    if request == json!({"tool":"describe","args":{}}) {
        return meter.describe(engine, index).map_err(Into::into);
    }
    let Request {
        generation,
        node_type,
        edge_type,
        operation,
    } = serde_json::from_value(request).map_err(|_| Failure::Invalid)?;
    let scope = Scope {
        graph: index,
        generation,
        node_type: &node_type,
        edge_type: &edge_type,
        keys: KeyKind::Integer,
    };

    meter.document_records(engine, scope, |graph, records| match operation {
        Operation::Pattern { cypher, params } => {
            pattern(graph, scope, &cypher, &params, meter).map(Ok)
        }
        Operation::Tool {
            tool,
            args,
            view,
            context,
        } => Ok(evidence::Evaluation::new(graph, scope, records, meter)
            .and_then(|e| e.answer(tool, args, view, context))),
    })?
}

enum Wire {
    Cli,
    Mcp { id: RequestId, legacy: bool },
}

struct Frame {
    data: Vec<u8>,
    failed: bool,
    tool: Option<CallToolResult>,
}

impl Wire {
    fn encode(&self, meter: &Meter, response: Result<Value, Failure>) -> Result<Frame, DslError> {
        let failed = response.is_err();
        let value = match response {
            Ok(result) => json!({"result":result}),
            Err(error) => error.envelope(),
        };
        let (data, tool) = match self {
            Self::Cli => (meter.frame(&value)?, None),
            Self::Mcp { id, legacy } => {
                let mut res = CallToolResult::success(vec![]);
                res.is_error = Some(failed);
                res.structured_content = Some(value);
                if *legacy {
                    res.result_type = None;
                }
                let rpc = TxJsonRpcMessage::<RoleServer>::response(
                    ServerResult::CallToolResult(res.clone()),
                    id.clone(),
                );
                (meter.frame(&rpc)?, Some(res))
            }
        };
        Ok(Frame { data, failed, tool })
    }

    fn execute(
        &self,
        engine: &Engine,
        index: &str,
        query: Value,
        control: Arc<Control>,
    ) -> Result<Frame, DslError> {
        let bytes = query["bytes"].as_u64().unwrap_or(MAX_BYTES as u64);
        let work = query["work"].as_u64().unwrap_or(MAX_WORK);
        let meter = Meter::new(control, work, usize::try_from(bytes).unwrap_or(usize::MAX))?;
        // Keep a complete fallback before running any graph work. Only one frame is emitted.
        let fallback = self.encode(&meter, Err(Failure::Limit))?;
        let outcome = (|| {
            let size = serde_json::to_vec(&query)
                .map_err(|_| Failure::Invalid)?
                .len();
            if size > REQUEST_BYTES {
                return Err(Failure::Limit);
            }
            meter.charge(size as u64)?;
            let query: Query = serde_json::from_value(query).map_err(|_| Failure::Invalid)?;
            if !query.request.is_object() || query.work != work || query.bytes as u64 != bytes {
                return Err(Failure::Invalid);
            }
            evaluate(engine, index, query.request, &meter)
        })();
        let reduced = outcome.as_ref().ok().and_then(evidence::without_details);
        let mut frame = self.encode(&meter, outcome);
        if matches!(frame, Err(DslError::GraphLimit("output_limit")))
            && let Some(reduced) = reduced
        {
            frame = self.encode(&meter, Ok(reduced));
        }
        match frame {
            Ok(frame) => Ok(frame),
            Err(DslError::GraphLimit(_)) => Ok(fallback),
            Err(error) => Err(error),
        }
    }
}

pub fn cli(engine: &Engine, index: &str, query: Value) -> Result<i32, DslError> {
    let frame = Wire::Cli.execute(engine, index, query, Arc::default())?;
    std::io::stdout()
        .lock()
        .write_all(&frame.data)
        .map_err(|e| DslError::Storage {
            reason: e.to_string(),
        })?;
    Ok(if frame.failed { 2 } else { 0 })
}

pub async fn mcp(
    engine: Arc<Engine>,
    mut args: Value,
    context: RequestContext<RoleServer>,
) -> Result<CallToolResponse, ErrorData> {
    let legacy = !context
        .protocol_version()
        .is_some_and(|v| v.as_str() >= ProtocolVersion::V_2026_07_28.as_str());
    let wire = Wire::Mcp {
        id: context.id,
        legacy,
    };
    let control = Arc::new(Control::default());
    let worker = control.clone();
    let mut task = tokio::task::spawn_blocking(move || {
        let query = args["query"].take();
        wire.execute(&engine, args["index"].as_str().unwrap(), query, worker)
    });
    let result = tokio::select! {
        res = &mut task => res,
        _ = context.ct.cancelled() => {
            control.cancel();
            task.await
        }
    };
    let frame = result
        .map_err(|_| ErrorData::internal_error("Graph worker failed", None))?
        .map_err(|e| match e {
            DslError::Cancelled => ErrorData::invalid_request("cancelled", None),
            _ => ErrorData::invalid_params("exhausted_allowance", None),
        })?;
    Ok(frame.tool.expect("MCP response").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_wire_boundaries_include_escapes_hints_and_lf() {
        let meter = |bytes| Meter::new(Arc::default(), MAX_WORK, bytes).unwrap();
        for wire in [
            Wire::Cli,
            Wire::Mcp {
                id: RequestId::Number(123),
                legacy: true,
            },
            Wire::Mcp {
                id: RequestId::String("id\"é".into()),
                legacy: false,
            },
        ] {
            for limit in [4096, 65536] {
                let body = |n| {
                    Ok(
                        json!({"rows":["\n\\\"é\u{0000}", "a".repeat(n)],"clipped":true,"continuation":"next\npage"}),
                    )
                };
                let base = wire.encode(&meter(limit), body(0)).unwrap().data.len();
                let exact = body(limit - base);
                assert!(wire.encode(&meter(limit - 1), exact.clone()).is_err());
                let request = meter(limit);
                let frame = wire.encode(&request, exact).unwrap();
                assert_eq!(frame.data.len(), limit);
                assert_eq!(frame.data.last(), Some(&b'\n'));
                assert_eq!(request.remaining(), MAX_WORK - limit as u64);
                assert!(wire.encode(&meter(limit), body(limit - base + 1)).is_err());
            }
            for failure in [
                Failure::Invalid,
                Failure::Candidates(vec![json!({"id":1}), json!({"id":2})], false),
                Failure::Empty,
                Failure::Unavailable,
                Failure::Stale,
                Failure::Limit,
                Failure::Denied,
                Failure::Cancelled,
            ] {
                let frame = wire.encode(&meter(4096), Err(failure.clone())).unwrap();
                let n = frame.data.len();
                assert!(wire.encode(&meter(n - 1), Err(failure.clone())).is_err());
                assert_eq!(
                    wire.encode(&meter(n), Err(failure.clone())).unwrap().data,
                    frame.data
                );
                let data: Value = serde_json::from_slice(&frame.data).unwrap();
                let payload = data.pointer("/result/structuredContent").unwrap_or(&data);
                assert_eq!(payload, &failure.envelope());
                assert!(payload.get("result").is_none());
                assert!(payload["error"]["field"].is_string());
            }
        }
    }
}
