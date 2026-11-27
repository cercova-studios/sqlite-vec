mod config;
mod http_api;
mod mcp;

use config::AmbientConfig;
use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use vecsearch_core::Engine;
use vecsearch_dsl::{
    CreateIndexRequest, DslError, OutputFormat, RenderOptions, SearchRequest, parse_bulk_ndjson,
    render_bulk, render_error, render_indices, render_search,
};

const USAGE: &str = "\
usage: vecsearch [--data-dir PATH] [--format toon|json] <command> [args]
commands:
  serve [--bind 127.0.0.1:9200]       Start HTTP ES/OS REST server
  mcp                                  Start stdio MCP server (TOON/AXI outputs)
  indices                              List indices
  create <index> [mapping-json|-]      Create typed index
  delete <index> [--execute]           Preview or delete index (dry-run by default)
  bulk <index> [--request-id ID] [--dry-run]   Ingest NDJSON from stdin
  get <index> <id>                     Fetch full document by _id
  search <index> [query-json|-] [--full] [--fields a,b]
  undo <index> <request-id> [--execute] Preview or apply Session undo (dry-run by default)
  optimize <index> [--execute]          Preview or seal hot rows to cold segments (dry-run by default)
  export-snapshot <index> --fields a,b --out FILE [--vectors-out FILE] [--quantize f32|int8] [--vector-field F] [--no-vectors]  Export public snapshot";

fn read_arg_or_stdin(arg: Option<String>) -> Result<String, DslError> {
    match arg.as_deref() {
        Some("-") | None => {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| DslError::Storage {
                    reason: format!("read stdin: {e}"),
                })?;
            Ok(buf)
        }
        Some(raw) => Ok(raw.to_string()),
    }
}

async fn run() -> Result<i32, DslError> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let ambient = AmbientConfig::discover(&cwd);

    let mut args = std::env::args().skip(1).peekable();
    let mut data_dir_override: Option<PathBuf> = None;
    let mut format_override: Option<OutputFormat> = None;

    while let Some(peek) = args.peek() {
        match peek.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(0);
            }
            "--data-dir" => {
                args.next();
                let p = args.next().ok_or_else(|| {
                    DslError::invalid("--data-dir requires a path", "pass --data-dir ./data")
                })?;
                data_dir_override = Some(PathBuf::from(p));
            }
            "--format" => {
                args.next();
                let f = args.next().ok_or_else(|| {
                    DslError::invalid("--format requires toon or json", "pass --format toon|json")
                })?;
                format_override = Some(match f.as_str() {
                    "toon" => OutputFormat::Toon,
                    "json" => OutputFormat::Json,
                    _ => {
                        return Err(DslError::invalid(
                            format!("invalid --format '{f}'"),
                            "use --format toon or --format json",
                        ));
                    }
                });
            }
            _ => break,
        }
    }

    let format = ambient.resolve_format(format_override);
    let data_dir = ambient.resolve_data_dir(data_dir_override);

    let Some(cmd) = args.next() else {
        println!("{USAGE}");
        return Ok(2);
    };

    let engine = Arc::new(Engine::open(&data_dir)?);

    match cmd.as_str() {
        "serve" => {
            let mut bind_str = "127.0.0.1:9200".to_string();
            while let Some(flag) = args.next() {
                if flag == "--bind" {
                    bind_str = args.next().ok_or_else(|| {
                        DslError::invalid("--bind requires host:port", "pass --bind 127.0.0.1:9200")
                    })?;
                } else {
                    return Err(DslError::invalid(
                        format!("unknown serve flag '{flag}'"),
                        "supported flag: --bind HOST:PORT",
                    ));
                }
            }
            let addr: SocketAddr = bind_str.parse().map_err(|e| {
                DslError::invalid(format!("invalid bind address '{bind_str}': {e}"), "use 127.0.0.1:9200")
            })?;
            http_api::serve_http(engine, addr)
                .await
                .map_err(|reason| DslError::Storage { reason })?;
            Ok(0)
        }
        #[cfg(feature = "grpc")]
        "serve-grpc" => {
            let mut bind_str = "127.0.0.1:50051".to_string();
            while let Some(flag) = args.next() {
                if flag == "--bind" {
                    bind_str = args.next().ok_or_else(|| {
                        DslError::invalid("--bind requires host:port", "pass --bind 127.0.0.1:50051")
                    })?;
                } else {
                    return Err(DslError::invalid(
                        format!("unknown serve-grpc flag '{flag}'"),
                        "supported flag: --bind HOST:PORT",
                    ));
                }
            }
            let addr: SocketAddr = bind_str.parse().map_err(|e| {
                DslError::invalid(
                    format!("invalid bind address '{bind_str}': {e}"),
                    "use 127.0.0.1:50051",
                )
            })?;
            vecsearch_core::grpc::serve_grpc(engine, addr)
                .await
                .map_err(|reason| DslError::Storage { reason })?;
            Ok(0)
        }
        "mcp" => {
            mcp::serve_mcp(engine)
                .await
                .map_err(|reason| DslError::Storage { reason })?;
            Ok(0)
        }
        "indices" => {
            let list = engine.list_indices()?;
            print!("{}", render_indices(&list, format));
            Ok(0)
        }
        "create" => {
            let index = args.next().ok_or_else(|| {
                DslError::invalid("create requires <index>", "vecsearch create <index> '<json>'")
            })?;
            let raw = match args.next() {
                Some(s) if s != "-" => s,
                other => read_arg_or_stdin(other)?,
            };
            let req = if raw.trim().is_empty() {
                CreateIndexRequest::default()
            } else {
                CreateIndexRequest::parse_json(&raw)?
            };
            let info = engine.create_index(&index, &req)?;
            print!("{}", render_indices(std::slice::from_ref(&info), format));
            Ok(0)
        }
        "delete" => {
            let index = args.next().ok_or_else(|| {
                DslError::invalid("delete requires <index>", "vecsearch delete <index> [--execute]")
            })?;
            let mut execute = false;
            for flag in args {
                if flag == "--execute" {
                    execute = true;
                } else {
                    return Err(DslError::invalid(
                        format!("unknown flag '{flag}'"),
                        "pass --execute to commit destructive delete",
                    ));
                }
            }
            let res = engine.delete_index(&index, !execute)?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string(&res).expect("serialize"));
            } else {
                println!(
                    "delete:\n  index: {}\n  docs_count: {}\n  dry_run: {}\n  acknowledged: {}",
                    res.index, res.docs_count, res.dry_run, res.acknowledged
                );
                if res.dry_run {
                    println!(
                        "next[1]:\n  Re-run with --execute to permanently delete '{}'",
                        res.index
                    );
                }
            }
            Ok(0)
        }
        "bulk" => {
            let index = args
                .next()
                .or_else(|| ambient.default_index.clone())
                .ok_or_else(|| {
                    DslError::invalid("bulk requires <index>", "vecsearch bulk <index> < ops.ndjson")
                })?;
            let mut request_id: Option<String> = None;
            let mut dry_run = false;
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--request-id" => {
                        request_id = Some(args.next().ok_or_else(|| {
                            DslError::invalid("--request-id requires a value", "pass --request-id req-1")
                        })?);
                    }
                    "--dry-run" => dry_run = true,
                    _ => {
                        return Err(DslError::invalid(
                            format!("unknown bulk flag '{flag}'"),
                            "supported flags: --request-id ID, --dry-run",
                        ));
                    }
                }
            }
            let raw = read_arg_or_stdin(None)?;
            let ops = parse_bulk_ndjson(&raw, Some(&index))?;
            let res = engine.bulk(&index, &ops, request_id.as_deref(), dry_run)?;
            print!("{}", render_bulk(&res, format));
            Ok(0)
        }
        "get" => {
            let index = args.next().ok_or_else(|| {
                DslError::invalid("get requires <index> <id>", "vecsearch get <index> <id>")
            })?;
            let id = args.next().ok_or_else(|| {
                DslError::invalid("get requires <id>", "vecsearch get <index> <id>")
            })?;
            let doc = engine.get_doc(&index, &id)?;
            println!("{}", serde_json::to_string_pretty(&doc).expect("pretty"));
            Ok(0)
        }
        "search" => {
            let index = args
                .next()
                .or_else(|| ambient.default_index.clone())
                .ok_or_else(|| {
                    DslError::invalid("search requires <index>", "vecsearch search <index> '<json>'")
                })?;
            let mut query_arg: Option<String> = None;
            let mut full = false;
            let mut fields: Option<Vec<String>> = None;
            while let Some(tok) = args.next() {
                match tok.as_str() {
                    "--full" => full = true,
                    "--fields" => {
                        let list = args.next().ok_or_else(|| {
                            DslError::invalid("--fields requires comma list", "pass --fields title,price")
                        })?;
                        fields = Some(
                            list.split(',')
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                                .collect(),
                        );
                    }
                    other if query_arg.is_none() => query_arg = Some(other.to_string()),
                    other => {
                        return Err(DslError::invalid(
                            format!("unexpected argument '{other}'"),
                            "usage: vecsearch search <index> '<json>' [--full] [--fields a,b]",
                        ));
                    }
                }
            }
            let raw = match query_arg {
                Some(s) if s != "-" => s,
                other => read_arg_or_stdin(other)?,
            };
            let req = if raw.trim().is_empty() {
                SearchRequest::default()
            } else {
                SearchRequest::parse_json(&raw)?
            };
            let resp = engine.search(&index, &req, None)?;
            print!(
                "{}",
                render_search(
                    &resp,
                    &RenderOptions {
                        format,
                        fields,
                        full,
                        index_hint: Some(index),
                        ..Default::default()
                    },
                )
            );
            Ok(0)
        }
        "undo" => {
            let index = args.next().ok_or_else(|| {
                DslError::invalid(
                    "undo requires <index> <request-id>",
                    "vecsearch undo <index> <request-id> [--execute]",
                )
            })?;
            let req_id = args.next().ok_or_else(|| {
                DslError::invalid(
                    "undo requires <request-id>",
                    "vecsearch undo <index> <request-id> [--execute]",
                )
            })?;
            let mut execute = false;
            for flag in args {
                if flag == "--execute" {
                    execute = true;
                } else {
                    return Err(DslError::invalid(
                        format!("unknown undo flag '{flag}'"),
                        "pass --execute to commit Session undo",
                    ));
                }
            }
            let res = engine.undo(&index, &req_id, !execute)?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string(&res).expect("serialize"));
            } else {
                println!(
                    "undo:\n  index: {}\n  undo_of: {}\n  affected_ids: {}\n  dry_run: {}\n  acknowledged: {}",
                    res.index,
                    res.undo_of,
                    res.affected_ids.join(","),
                    res.dry_run,
                    res.acknowledged
                );
                if res.dry_run {
                    println!(
                        "next[1]:\n  Re-run with --execute to apply undo of '{}'",
                        res.undo_of
                    );
                }
            }
            Ok(0)
        }
        "optimize" => {
            let index = args.next().ok_or_else(|| {
                DslError::invalid(
                    "optimize requires <index>",
                    "vecsearch optimize <index> [--execute]",
                )
            })?;
            let mut execute = false;
            for flag in args {
                if flag == "--execute" {
                    execute = true;
                } else {
                    return Err(DslError::invalid(
                        format!("unknown optimize flag '{flag}'"),
                        "pass --execute to commit hot->cold sealing",
                    ));
                }
            }
            let res = engine.optimize(&index, !execute)?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string(&res).expect("serialize"));
            } else {
                println!(
                    "optimize:\n  index: {}\n  sealed_docs: {}\n  new_segments: {}\n  total_cold_segments: {}\n  total_cold_docs: {}\n  remaining_hot_docs: {}\n  dry_run: {}",
                    res.index,
                    res.sealed_docs,
                    res.new_segments,
                    res.total_cold_segments,
                    res.total_cold_docs,
                    res.remaining_hot_docs,
                    res.dry_run
                );
                if res.dry_run {
                    println!(
                        "next[1]:\n  Re-run with --execute to seal {} hot docs into cold storage",
                        res.sealed_docs
                    );
                }
            }
            Ok(0)
        }
        "export-snapshot" => {
            let index = args.next().ok_or_else(|| {
                DslError::invalid(
                    "export-snapshot requires <index>",
                    "vecsearch export-snapshot <index> --fields kind,title,url,passage --out snapshot.vsnap",
                )
            })?;
            let mut fields: Vec<String> = Vec::new();
            let mut out_path: Option<PathBuf> = None;
            let mut vectors_out: Option<PathBuf> = None;
            let mut quantize = vecsearch_core::VectorQuantization::Float32;
            let mut vector_field: Option<String> = None;
            let mut include_vectors = true;
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--fields" => {
                        let raw = args.next().ok_or_else(|| {
                            DslError::invalid(
                                "--fields requires comma-separated public field names",
                                "pass --fields kind,title,url,passage",
                            )
                        })?;
                        fields = raw
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                    }
                    "--out" => {
                        let p = args.next().ok_or_else(|| {
                            DslError::invalid("--out requires a file path", "pass --out site.vsnap")
                        })?;
                        out_path = Some(PathBuf::from(p));
                    }
                    "--vectors-out" => {
                        let p = args.next().ok_or_else(|| {
                            DslError::invalid(
                                "--vectors-out requires a file path",
                                "pass --vectors-out site-vec.vvec",
                            )
                        })?;
                        vectors_out = Some(PathBuf::from(p));
                    }
                    "--quantize" => {
                        let q = args.next().ok_or_else(|| {
                            DslError::invalid(
                                "--quantize requires f32 or int8",
                                "pass --quantize int8 or --quantize f32",
                            )
                        })?;
                        quantize = match q.as_str() {
                            "f32" | "float32" => vecsearch_core::VectorQuantization::Float32,
                            "int8" | "i8" => vecsearch_core::VectorQuantization::Int8,
                            _ => {
                                return Err(DslError::invalid(
                                    format!("invalid --quantize '{q}'"),
                                    "use --quantize f32 or --quantize int8",
                                ));
                            }
                        };
                    }
                    "--vector-field" => {
                        vector_field = Some(args.next().ok_or_else(|| {
                            DslError::invalid(
                                "--vector-field requires a field name",
                                "pass --vector-field embedding",
                            )
                        })?);
                    }
                    "--no-vectors" => include_vectors = false,
                    _ => {
                        return Err(DslError::invalid(
                            format!("unknown export-snapshot flag '{flag}'"),
                            "supported flags: --fields, --out, --vectors-out, --quantize, --vector-field, --no-vectors",
                        ));
                    }
                }
            }
            let out_path = out_path.ok_or_else(|| {
                DslError::invalid(
                    "export-snapshot requires --out <path>",
                    "pass --out snapshot.vsnap",
                )
            })?;
            let opts = vecsearch_core::PublicSnapshotOptions {
                public_fields: fields,
                vector_field,
                include_vectors,
            };
            let snap = engine.export_public_snapshot(&index, &opts)?;
            if let Some(vec_path) = vectors_out {
                let (text_bytes, vec_bytes) = snap.to_split_bytes(quantize)?;
                std::fs::write(&out_path, &text_bytes).map_err(|e| DslError::Storage {
                    reason: format!("write text snapshot {}: {e}", out_path.display()),
                })?;
                std::fs::write(&vec_path, &vec_bytes).map_err(|e| DslError::Storage {
                    reason: format!("write vector sidecar {}: {e}", vec_path.display()),
                })?;
                if format == OutputFormat::Json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "index": index,
                            "out": out_path,
                            "vectors_out": vec_path,
                            "quantize": quantize,
                            "docs": snap.docs.len(),
                            "text_bytes": text_bytes.len(),
                            "vector_bytes": vec_bytes.len(),
                            "public_fields": snap.meta.public_fields,
                        })
                    );
                } else {
                    println!(
                        "snapshot:\n  index: {}\n  out: {}\n  vectors_out: {}\n  quantize: {:?}\n  docs: {}\n  text_bytes: {}\n  vector_bytes: {}\n  public_fields: {}",
                        index,
                        out_path.display(),
                        vec_path.display(),
                        quantize,
                        snap.docs.len(),
                        text_bytes.len(),
                        vec_bytes.len(),
                        snap.meta.public_fields.join(",")
                    );
                }
            } else {
                let bytes = snap.to_bytes()?;
                std::fs::write(&out_path, &bytes).map_err(|e| DslError::Storage {
                    reason: format!("write snapshot {}: {e}", out_path.display()),
                })?;
                if format == OutputFormat::Json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "index": index,
                            "out": out_path,
                            "docs": snap.docs.len(),
                            "bytes": bytes.len(),
                            "public_fields": snap.meta.public_fields,
                            "vector_field": snap.meta.vector_field.as_ref().map(|v| &v.name),
                        })
                    );
                } else {
                    println!(
                        "snapshot:\n  index: {}\n  out: {}\n  docs: {}\n  bytes: {}\n  public_fields: {}",
                        index,
                        out_path.display(),
                        snap.docs.len(),
                        bytes.len(),
                        snap.meta.public_fields.join(",")
                    );
                }
            }
            Ok(0)
        }
        other => Err(DslError::invalid(
            format!("unknown command '{other}'"),
            "run 'vecsearch --help' for supported commands",
        )),
    }
}

#[tokio::main]
async fn main() {
    let code = match run().await {
        Ok(c) => c,
        Err(err) => {
            let env = err.envelope();
            eprint!("{}", render_error(&env, OutputFormat::Toon));
            err.exit_code()
        }
    };
    std::process::exit(code);
}
