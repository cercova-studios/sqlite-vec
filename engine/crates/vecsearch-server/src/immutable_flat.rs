//! Host-configured transport for verified immutable flat retrieval.

use rmcp::{ErrorData, RoleServer, ServerHandler, model::*, service::RequestContext};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io::Read, path::Path, sync::Arc};
use tokio::sync::Semaphore;
use vecsearch_core::immutable_flat::{
    Error, Generation, MAX_DIMENSION, MAX_MASK, Row, Search, Store,
};

const USAGE: &str =
    "use immutable_publish AUTHORITY IMAGES JSON|- or immutable_search AUTHORITY IMAGES JSON|-";
const TOOL: &str = "immutable_search";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    generation: Generation,
    previous: Option<Generation>,
    #[serde(default)]
    reuse: bool,
    rows: Vec<Row>,
}

fn error(error: Error) -> (i32, Value) {
    let (exit, code) = match error {
        Error::Invalid(_) => (2, "invalid_arguments"),
        Error::Refused(_) => (1, "generation_refused"),
        Error::Storage(_) => (1, "generation_unavailable"),
    };
    (
        exit,
        json!({"error":{"code":code,"message":error.to_string()}}),
    )
}

fn paths(args: &mut impl Iterator<Item = String>) -> Result<Store, Error> {
    let authority = args.next().ok_or(Error::Invalid(USAGE))?;
    let images = args.next().ok_or(Error::Invalid(USAGE))?;
    Store::new(Path::new(&authority), Path::new(&images))
}

fn payload(arg: String, max: usize) -> Result<String, Error> {
    let text = if arg == "-" {
        let mut text = String::new();
        std::io::stdin()
            .take((max + 1) as u64)
            .read_to_string(&mut text)
            .map_err(|_| Error::Invalid("could not read UTF-8 request"))?;
        text
    } else {
        arg
    };
    if text.len() > max {
        return Err(Error::Invalid("request exceeds its byte limit"));
    }
    Ok(text)
}

fn command(op: &str, mut args: impl Iterator<Item = String>) -> Result<Value, Error> {
    let store = paths(&mut args)?;
    let arg = args.next().ok_or(Error::Invalid(USAGE))?;
    if args.next().is_some() {
        return Err(Error::Invalid(USAGE));
    }
    let publication = op == "immutable_publish";
    let text = payload(
        arg,
        if publication {
            64 * 1024 * 1024
        } else {
            2 * 1024 * 1024
        },
    )?;
    if publication {
        let req: Publication = vecsearch_dsl::strict_json(&text)
            .map_err(|_| Error::Invalid("invalid immutable publication JSON"))?;
        let receipt = store.publish(req.generation, &req.rows, req.previous.as_ref(), req.reuse)?;
        Ok(json!(receipt))
    } else {
        let req: Search = vecsearch_dsl::strict_json(&text)
            .map_err(|_| Error::Invalid("invalid immutable search JSON"))?;
        Ok(json!(store.search(&req)?))
    }
}

pub fn cli(op: &str, args: impl Iterator<Item = String>) -> i32 {
    let (exit, value) = match command(op, args) {
        Ok(value) => (0, value),
        Err(err) => error(err),
    };
    println!("{value}");
    exit
}

struct Server {
    store: Store,
    slot: Arc<Semaphore>,
}

fn tool() -> Tool {
    let hash = json!({"type":"string","pattern":"^[0-9a-f]{64}$"});
    let number = json!({"type":"integer","minimum":0});
    let label = json!({"type":"string","minLength":1,"maxLength":256});
    let schema = serde_json::Map::from_iter([
        ("type".into(), json!("object")),
        (
            "properties".into(),
            json!({
                "generation":{"type":"object","additionalProperties":false,
                    "required":["scope","serial","cutoff","source_sha256","model","dimension","rows_sha256"],
                    "properties":{"scope":label,"serial":{"type":"integer","minimum":1},"cutoff":number,
                        "source_sha256":hash,"model":label,"dimension":{"type":"integer","minimum":1,"maximum":MAX_DIMENSION},
                        "rows_sha256":hash}},
                "vector":{"type":"array","minItems":1,"maxItems":MAX_DIMENSION,"items":{"type":"number"}},
                "k":{"type":"integer","minimum":1,"maximum":4096,"default":5},
                "rowids":{"type":"array","maxItems":MAX_MASK,"items":{"type":"integer"}}
            }),
        ),
        ("required".into(), json!(["generation", "vector"])),
        ("additionalProperties".into(), json!(false)),
    ]);
    let mut annotations = ToolAnnotations::default();
    annotations.read_only_hint = Some(true);
    annotations.open_world_hint = Some(false);
    Tool::new(
        TOOL,
        "Run exact flat search against the expected approved immutable generation.",
        schema,
    )
    .with_annotations(annotations)
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        crate::frames::server_info("vecsearch-immutable-flat")
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult {
            tools: vec![tool()],
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        call: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if call.name != TOOL {
            return Err(ErrorData::invalid_params(
                "Tool unavailable. Call tools/list for enabled tools.",
                None,
            ));
        }
        let request: Search = serde_json::from_value(Value::Object(
            call.arguments.unwrap_or_default(),
        ))
        .map_err(|_| ErrorData::invalid_params("Invalid immutable search arguments.", None))?;
        let permit = self.slot.clone().try_acquire_owned().map_err(|_| {
            ErrorData::internal_error("Immutable reader is busy. Retry the request.", None)
        })?;
        let store = self.store.clone();
        let worker = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            store.search(&request)
        });
        let result = tokio::select! {
            result = worker => result.map_err(|_| ErrorData::internal_error("Immutable read worker stopped.",None))?,
            _ = context.ct.cancelled() => return Err(ErrorData::internal_error("Immutable read cancelled.", None)),
        };
        let response = match result {
            Ok(answer) => CallToolResult::structured(json!(answer)),
            Err(err) => {
                let (_, value) = error(err);
                let mut response = CallToolResult::structured(value);
                response.is_error = Some(true);
                response
            }
        };
        Ok(response.into())
    }
}

pub async fn serve(mut args: impl Iterator<Item = String>) -> Result<(), vecsearch_dsl::DslError> {
    let server = Server {
        store: paths(&mut args)
            .map_err(|err| vecsearch_dsl::DslError::invalid(err.to_string(), USAGE))?,
        slot: Arc::new(Semaphore::new(1)),
    };
    if args.next().is_some() {
        return Err(vecsearch_dsl::DslError::invalid(
            "invalid immutable MCP arguments",
            "use mcp --immutable-flat AUTHORITY IMAGES",
        ));
    }
    crate::frames::serve(server)
        .await
        .map_err(|reason| vecsearch_dsl::DslError::Storage { reason })
}
