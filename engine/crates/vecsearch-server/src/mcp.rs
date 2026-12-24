use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt, model::*, service::RequestContext};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use vecsearch_core::Engine;
use vecsearch_dsl::{
    CreateIndexRequest, DslError, OutputFormat, RenderOptions, SearchRequest, parse_bulk_ndjson,
    render_bulk, render_error, render_indices,
};

struct McpServer {
    engine: Arc<Engine>,
    tools: Vec<Tool>,
}

fn graph_schema(op: &str) -> Value {
    let ids = json!({"type":"array","items":{"type":"integer"},"minItems":1,"maxItems":64,"uniqueItems":true});
    let depth = json!({"type":"integer","minimum":0,"maximum":8});
    let limit = json!({"type":"integer","minimum":1,"maximum":100});
    let mut props = json!({
        "work":{"type":"integer","minimum":1,"maximum":1000000000},
        "bytes":{"type":"integer","minimum":128,"maximum":67108864}
    });
    let required = if op == "traverse" {
        props["ids"] = ids;
        props["depth"] = depth;
        props["limit"] = limit;
        vec!["ids"]
    } else {
        props["direction"] = json!({"const":"out"});
        props["node_type"] = json!({"type":"string"});
        props["edge_type"] = json!({"type":"string"});
        let mut keys = vec!["version", "node_type", "edge_type", "direction"];
        if op == "reach" {
            props["version"] = json!({"const":"g1/1"});
            props["anchors"] = ids;
            props["max_depth"] = depth;
            props["limit"] = limit;
            keys.extend(["anchors", "max_depth", "limit"]);
        } else {
            props["version"] = json!({"const":"g2/1"});
            props["source"] = json!({"type":"integer"});
            props["target"] = json!({"type":"integer"});
            keys.extend(["source", "target", "work", "bytes"]);
        }
        keys
    };
    json!({"type":"object","properties":{"index":{"type":"string"},
        "query":{"type":"object","properties":props,"required":required,"additionalProperties":false}},
        "required":["index","query"],"additionalProperties":false})
}

fn build_tools(allow_writes: bool, graph_read: bool) -> Vec<Tool> {
    let defs = [
        (
            "graph_read",
            "Evaluate a scoped graph read with a work and full response byte allowance.",
            crate::graph_read::schema(),
            true,
        ),
        (
            "indices",
            "List all indices with doc counts and settings (TOON output).",
            json!({"type":"object","properties":{},"additionalProperties":false}),
            true,
        ),
        (
            "search",
            "Search an index. Simple body matches on code return numbered lines and citations for fetch. Set full for complete spans. Check coverage before claiming completeness.",
            json!({
                "type":"object",
                "properties":{
                    "index":{"type":"string"},
                    "query":{"type":"object"},
                    "full":{"type":"boolean"}
                },
                "required":["index","query"],
                "additionalProperties":false
            }),
            true,
        ),
        (
            "identifier",
            "Find an exact identifier in all text. Optional kind restricts to Python function definitions or calls in .py files, verified within 65536 bytes. scope.unparsed_files counts broken files left out. Follow coverage.next_cursor until has_more is false.",
            json!({"type":"object","properties":{"index":{"type":"string"},"name":{"type":"string"},
                "kind":{"type":"string","enum":["definition","call"]},
                "limit":{"type":"integer","minimum":1,"maximum":256},"max_bytes":{"type":"integer","minimum":1024,"maximum":65536},"cursor":{"type":"string"}},
                "not":{"required":["limit","max_bytes"]},
                "required":["index","name"],"additionalProperties":false}),
            true,
        ),
        (
            "fetch",
            "Pass identifier files as citations to check up to 256 lines and 65536 text bytes without returning bodies. Bare file or span citations return full text. For spans, compact returns shorter citations with the same checked bodies. Use one kind per batch.",
            json!({
                "type":"object",
                "properties":{
                    "index":{"type":"string"},
                    "citations":{"type":"array","minItems":1,"maxItems":64,"items":{"type":"object"}},
                    "compact":{"type":"boolean","default":false,"description":"Return index, id and check for each span citation."}
                },
                "required":["index","citations"],"additionalProperties":false
            }),
            true,
        ),
        (
            "get",
            "Fetch a full document by index and _id.",
            json!({
                "type":"object",
                "properties":{"index":{"type":"string"},"id":{"type":"string"}},
                "required":["index","id"],
                "additionalProperties":false
            }),
            true,
        ),
        (
            "traverse",
            "Return [node, minimum depth] rows from a scoped graph. Check complete and missing_ids.",
            graph_schema("traverse"),
            true,
        ),
        (
            "reach",
            "Find typed outgoing reachability ordered by distance then ID.",
            graph_schema("reach"),
            true,
        ),
        (
            "witness",
            "Find one shortest path as [node, incoming edge ID] pairs. The first edge is null.",
            graph_schema("witness"),
            true,
        ),
        (
            "create_index",
            "Create a typed index from ES/OS settings + mappings JSON.",
            json!({
                "type":"object",
                "properties":{"index":{"type":"string"},"body":{"type":"object"}},
                "required":["index","body"],
                "additionalProperties":false
            }),
            false,
        ),
        (
            "bulk",
            "Ingest or delete documents via NDJSON _bulk; supports dry_run and request_id.",
            json!({
                "type":"object",
                "properties":{
                    "index":{"type":"string"},
                    "ndjson":{"type":"string"},
                    "request_id":{"type":"string"},
                    "dry_run":{"type":"boolean"}
                },
                "required":["index","ndjson"],
                "additionalProperties":false
            }),
            false,
        ),
        (
            "undo",
            "Undo a versioned request_id (defaults to dry_run=true unless execute=true).",
            json!({
                "type":"object",
                "properties":{
                    "index":{"type":"string"},
                    "request_id":{"type":"string"},
                    "execute":{"type":"boolean"}
                },
                "required":["index","request_id"],
                "additionalProperties":false
            }),
            false,
        ),
        (
            "optimize",
            "Seal hot tiered rows into immutable cold segments (defaults to dry_run=true unless execute=true).",
            json!({
                "type":"object",
                "properties":{
                    "index":{"type":"string"},
                    "execute":{"type":"boolean"}
                },
                "required":["index"],
                "additionalProperties":false
            }),
            false,
        ),
    ];

    defs.into_iter()
        .filter(|(name, ..)| *name != "graph_read" || graph_read)
        .filter(|(_, _, _, read_only)| *read_only || allow_writes)
        .map(|(name, desc, schema, ro)| {
            let mut ann = ToolAnnotations::default();
            ann.read_only_hint = Some(ro);
            ann.open_world_hint = Some(false);
            Tool::new(name, desc, schema.as_object().unwrap().clone()).with_annotations(ann)
        })
        .collect()
}

impl McpServer {
    fn validate(&self, name: &str, args: &Value) -> Result<(), ErrorData> {
        let tool = self
            .tools
            .iter()
            .find(|tool| tool.name == name)
            .ok_or_else(|| {
                ErrorData::invalid_params(
                    "Tool unavailable. Call tools/list for enabled tools.",
                    None,
                )
            })?;
        let props = &tool.input_schema["properties"];
        for (key, value) in args.as_object().unwrap() {
            let valid = match props[key]["type"].as_str() {
                Some("string") => value.is_string(),
                Some("boolean") => value.is_boolean(),
                Some("array") => value.is_array(),
                Some("object") => value.is_object(),
                Some("integer") => value.is_i64(),
                _ => false,
            };
            if !valid {
                return Err(ErrorData::invalid_params(
                    format!("Invalid argument {key}"),
                    None,
                ));
            }
        }
        if let Some(required) = tool.input_schema.get("required").and_then(Value::as_array) {
            for key in required {
                if args.get(key.as_str().unwrap()).is_none() {
                    return Err(ErrorData::invalid_params(
                        format!("Missing argument {key}"),
                        None,
                    ));
                }
            }
        }
        Ok(())
    }
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("vecsearch", env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult {
            tools: self.tools.clone(),
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // Enforce the same host-selected catalog for direct and discovered calls.
        let name = request.name.to_string();
        let args = Value::Object(request.arguments.unwrap_or_default());
        self.validate(&name, &args)?;
        if name == "graph_read" {
            return crate::graph_read::mcp(self.engine.clone(), args, context).await;
        }
        let control = Arc::new(vecsearch_core::graph::Control::default());
        let worker = control.clone();
        let engine = self.engine.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_worker = cancelled.clone();

        let mut handle =
            tokio::task::spawn_blocking(move || -> Result<(String, Value), DslError> {
                match name.as_str() {
                    "indices" => {
                        let list = engine.list_indices()?;
                        let toon = render_indices(&list, OutputFormat::Toon);
                        Ok((toon, json!({"indices": list})))
                    }
                    "search" => {
                        let index = args["index"].as_str().ok_or_else(|| {
                            DslError::invalid("missing 'index'", "pass index name string")
                        })?;
                        let full = args["full"].as_bool().unwrap_or(false);
                        let raw = serde_json::to_string(&args["query"]).expect("serialize query");
                        let req = SearchRequest::parse_json(&raw)?;
                        let resp = engine.search(index, &req, Some(cancel_worker))?;
                        crate::evidence::search(
                            &resp,
                            &req,
                            &RenderOptions {
                                format: OutputFormat::Toon,
                                full,
                                index_hint: Some(index.to_string()),
                                ..Default::default()
                            },
                        )
                    }
                    "identifier" => {
                        let request = serde_json::from_value(args).map_err(|_| {
                            DslError::invalid("invalid identifier request", "pass index and name")
                        })?;
                        let data =
                            crate::identifier::search(&engine, request, Some(cancel_worker))?;
                        Ok((data.to_string(), data))
                    }
                    "fetch" => {
                        let request = serde_json::from_value(args).map_err(|_| {
                            DslError::invalid(
                                "invalid fetch request",
                                "pass index and citations from search or identifier",
                            )
                        })?;
                        let data = crate::evidence::fetch(&engine, request, Some(cancel_worker))?;
                        Ok((data.to_string(), data))
                    }
                    "get" => {
                        let index = args["index"].as_str().ok_or_else(|| {
                            DslError::invalid("missing 'index'", "pass index name string")
                        })?;
                        let id = args["id"].as_str().ok_or_else(|| {
                            DslError::invalid("missing 'id'", "pass document _id string")
                        })?;
                        let doc = engine.get_doc(index, id)?;
                        Ok((serde_json::to_string_pretty(&doc).expect("pretty"), doc))
                    }
                    "traverse" | "reach" | "witness" => {
                        let result = vecsearch_core::graph::graph_query(
                            &engine,
                            args["index"].as_str().unwrap(),
                            &name,
                            args["query"].clone(),
                            &worker,
                        )?;
                        Ok((result.to_string(), result))
                    }
                    "create_index" => {
                        let index = args["index"].as_str().ok_or_else(|| {
                            DslError::invalid("missing 'index'", "pass index name string")
                        })?;
                        let raw = serde_json::to_string(&args["body"]).expect("serialize body");
                        let req = CreateIndexRequest::parse_json(&raw)?;
                        let info = engine.create_index(index, &req)?;
                        let toon = render_indices(std::slice::from_ref(&info), OutputFormat::Toon);
                        Ok((toon, serde_json::to_value(&info).expect("to_value")))
                    }
                    "bulk" => {
                        let index = args["index"].as_str().ok_or_else(|| {
                            DslError::invalid("missing 'index'", "pass index name string")
                        })?;
                        let ndjson = args["ndjson"].as_str().ok_or_else(|| {
                            DslError::invalid("missing 'ndjson'", "pass NDJSON bulk payload")
                        })?;
                        let req_id = args["request_id"].as_str();
                        let dry_run = args["dry_run"].as_bool().unwrap_or(false);
                        let ops = parse_bulk_ndjson(ndjson, Some(index))?;
                        let resp = engine.bulk(index, &ops, req_id, dry_run)?;
                        let toon = render_bulk(&resp, OutputFormat::Toon);
                        Ok((toon, serde_json::to_value(&resp).expect("to_value")))
                    }
                    "undo" => {
                        let index = args["index"].as_str().ok_or_else(|| {
                            DslError::invalid("missing 'index'", "pass index name string")
                        })?;
                        let req_id = args["request_id"].as_str().ok_or_else(|| {
                            DslError::invalid("missing 'request_id'", "pass request_id to undo")
                        })?;
                        let execute = args["execute"].as_bool().unwrap_or(false);
                        let res = engine.undo(index, req_id, !execute)?;
                        let txt = serde_json::to_string_pretty(&res).expect("pretty");
                        Ok((txt, serde_json::to_value(&res).expect("to_value")))
                    }
                    "optimize" => {
                        let index = args["index"].as_str().ok_or_else(|| {
                            DslError::invalid("missing 'index'", "pass index name string")
                        })?;
                        let execute = args["execute"].as_bool().unwrap_or(false);
                        let res = engine.optimize(index, !execute)?;
                        let txt = serde_json::to_string_pretty(&res).expect("pretty");
                        Ok((txt, serde_json::to_value(&res).expect("to_value")))
                    }
                    other => Err(DslError::unsupported(
                        other,
                        "unknown MCP tool",
                        "call tools/list to inspect supported tools",
                    )),
                }
            });

        let outcome = tokio::select! {
            res = &mut handle => res.map_err(|e| ErrorData::internal_error(e.to_string(), None))?,
            _ = context.ct.cancelled() => {
                cancelled.store(true, Ordering::SeqCst);
                control.cancel();
                handle.await.map_err(|e| ErrorData::internal_error(e.to_string(), None))?
            }
        };

        match outcome {
            Ok((toon, structured)) => {
                let mut res = CallToolResult::structured(structured);
                res.content = vec![ContentBlock::text(toon)];
                res.is_error = Some(false);
                Ok(res.into())
            }
            Err(err) => {
                let env = err.envelope();
                let toon = render_error(&env, OutputFormat::Toon);
                let mut res = CallToolResult::structured(serde_json::to_value(&env).expect("env"));
                res.content = vec![ContentBlock::text(toon)];
                res.is_error = Some(true);
                Ok(res.into())
            }
        }
    }
}

pub async fn serve_mcp(engine: Arc<Engine>, allow_writes: bool, graph_read: bool) -> Result<(), String> {
    let server = McpServer {
        engine,
        tools: build_tools(allow_writes, graph_read),
    };
    let (transport, forward) = crate::frames::stdio();
    let service = server.serve(transport).await.map_err(|e| e.to_string())?;
    service.waiting().await.map_err(|e| e.to_string())?;
    if forward.is_finished() {
        forward
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}
