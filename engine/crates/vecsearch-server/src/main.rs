mod citation;
mod config;
mod evidence;
mod identifier;
mod ingest;
#[cfg(feature = "immutable-flat")]
mod immutable_flat;
mod http_api;
mod frames;
mod graph_read;
mod mcp;
mod python_sites;

use config::AmbientConfig;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vecsearch_core::Engine;
use vecsearch_dsl::{
    CreateIndexRequest, DslError, OutputFormat, RenderOptions, SearchRequest, parse_bulk_ndjson,
    render_bulk, render_error, render_indices,
};

const USAGE: &str = "\
usage: vecsearch [--data-dir PATH] [--format toon|json] <command> [args]
commands:
  serve [--bind 127.0.0.1:9200]       Start HTTP ES/OS REST server (VECSEARCH_COLD_SEARCH_COUNTERS=1 adds counters to /_health)
  mcp [--allow-writes|--graph-read]    Start stdio MCP with optional writes or graph evaluation
  graph_read <index> <json|->         Evaluate a bounded graph document read
  indices                              List indices
  create <index> [mapping-json|-]      Create typed index
  delete <index> [--execute]           Preview or delete index (dry-run by default)
  bulk <index> [--request-id ID] [--dry-run]   Ingest NDJSON from stdin
  traverse <index> <json|->           Find nodes by minimum distance
  reach <index> <json|->              Traverse typed outgoing edges (g1/1)
  witness <index> <json|->            Return a shortest path with edge IDs (g2/1)
  get <index> <id>                     Fetch full document by _id
  search <index> [query-json|-] [--full] [--fields a,b] [--oneshot]
                           Search an index. Run vecsearch search --help for options.
  ingest-code <index> <folder> [--replace]  Index committed Git text or replace the whole code index
  identifier <index> <name> [--kind definition|call] [--limit N | --max-bytes N] [--cursor TOKEN]  Filter Python sites or search all text
  fetch <index> [citations-json|-] [--compact]  Verify 1 to 64 citations. Compact output is for spans only
  undo <index> <request-id> [--execute] Preview or apply Session undo (dry-run by default)
  optimize <index> [--execute]          Preview or seal hot rows to cold segments (dry-run by default)
  export-snapshot <index> --fields a,b --out FILE [--vectors-out FILE] [--quantize f32|int8] [--vector-field F] [--no-vectors]  Export public snapshot";

fn print_usage() {
    println!("{USAGE}");
    #[cfg(feature = "immutable-flat")]
    println!("  immutable_publish AUTHORITY IMAGES JSON|-   Publish verified flat rows as the trusted operator\n  immutable_search AUTHORITY IMAGES JSON|-    Search one approved immutable generation\n  mcp --immutable-flat AUTHORITY IMAGES      Serve only immutable_search");
}

const SEARCH_USAGE: &str =
    "usage: vecsearch search <index> [query-json|-] [--full] [--fields a,b] [--oneshot]";

fn print_search_help() {
    println!("{SEARCH_USAGE}

Read the search request from stdin when query-json is omitted or set to '-'.

Options
  --full         Return full code spans.
  --fields a,b   Select fields in the rendered output.
  --oneshot      Score vectors exactly, without HNSW traversal, when the
                 metadata filter matches 4,097 through 8,192 rows.
                 Applies to a single KNN query on a local, non-tiered HNSW
                 index. Other queries use the usual search strategy.
  -h, --help     Show this help.

When to use --oneshot
  Use it for a one-off filtered vector lookup from a terminal or script.
  Exact scoring can save HNSW setup time when the reader serves one query.
  For repeated searches, a persistent vecsearch mcp session can reuse
  its HNSW cache across queries.

Example
  Find related papers within one category. Save this request as
  papers-category.json, with your own field names and a query vector that
  matches the field's dimension.
  {{\"knn\":{{\"field\":\"embedding\",\"vector\":[0.1,0.2,0.3],\"k\":10,
          \"filter\":{{\"term\":{{\"category\":\"cs.IR\"}}}}}}}}
  vecsearch search papers --oneshot < papers-category.json");
}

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

struct GlobalFlags {
    data_dir_override: Option<PathBuf>,
    format_override: Option<OutputFormat>,
}

fn parse_global_flags(
    args: &mut std::iter::Peekable<impl Iterator<Item = String>>,
) -> Result<Option<GlobalFlags>, DslError> {
    let mut data_dir_override = None;
    let mut format_override = None;

    while let Some(peek) = args.peek() {
        match peek.as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(None);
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

    Ok(Some(GlobalFlags {
        data_dir_override,
        format_override,
    }))
}

fn parse_bind_addr(
    mut args: impl Iterator<Item = String>,
    cmd_name: &str,
    default_bind: &str,
) -> Result<SocketAddr, DslError> {
    let mut bind_str = default_bind.to_string();
    while let Some(flag) = args.next() {
        if flag == "--bind" {
            bind_str = args.next().ok_or_else(|| {
                DslError::invalid(
                    "--bind requires host:port",
                    format!("pass --bind {default_bind}"),
                )
            })?;
        } else {
            return Err(DslError::invalid(
                format!("unknown {cmd_name} flag '{flag}'"),
                "supported flag: --bind HOST:PORT",
            ));
        }
    }
    bind_str.parse().map_err(|e| {
        DslError::invalid(
            format!("invalid bind address '{bind_str}': {e}"),
            format!("use {default_bind}"),
        )
    })
}

fn parse_execute_flag(
    args: impl Iterator<Item = String>,
    unknown_label: &str,
    hint: &str,
) -> Result<bool, DslError> {
    let mut execute = false;
    for flag in args {
        if flag == "--execute" {
            execute = true;
        } else {
            return Err(DslError::invalid(
                format!("unknown {unknown_label} '{flag}'"),
                hint,
            ));
        }
    }
    Ok(execute)
}

fn cmd_create(
    engine: &Engine,
    mut args: impl Iterator<Item = String>,
    format: OutputFormat,
) -> Result<i32, DslError> {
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

fn print_dry_run_outcome(
    format: OutputFormat,
    json_line: String,
    toon_body: String,
    dry_run: bool,
    next_action: String,
) {
    if format == OutputFormat::Json {
        println!("{json_line}");
    } else {
        println!("{toon_body}");
        if dry_run {
            println!("next[1]:\n  {next_action}");
        }
    }
}

fn cmd_delete(
    engine: &Engine,
    mut args: impl Iterator<Item = String>,
    format: OutputFormat,
) -> Result<i32, DslError> {
    let index = args.next().ok_or_else(|| {
        DslError::invalid("delete requires <index>", "vecsearch delete <index> [--execute]")
    })?;
    let execute = parse_execute_flag(args, "flag", "pass --execute to commit destructive delete")?;
    let res = engine.delete_index(&index, !execute)?;
    let toon = format!(
        "delete:\n  index: {}\n  docs_count: {}\n  dry_run: {}\n  acknowledged: {}",
        res.index, res.docs_count, res.dry_run, res.acknowledged
    );
    let next = format!("Re-run with --execute to permanently delete '{}'", res.index);
    print_dry_run_outcome(
        format,
        serde_json::to_string(&res).expect("serialize"),
        toon,
        res.dry_run,
        next,
    );
    Ok(0)
}

fn cmd_bulk(
    engine: &Engine,
    ambient: &AmbientConfig,
    mut args: impl Iterator<Item = String>,
    format: OutputFormat,
) -> Result<i32, DslError> {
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

fn cmd_get(engine: &Engine, mut args: impl Iterator<Item = String>) -> Result<i32, DslError> {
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

fn cmd_search(
    data_dir: &Path,
    ambient: &AmbientConfig,
    mut args: impl Iterator<Item = String>,
    format: OutputFormat,
) -> Result<i32, DslError> {
    let index_arg = args.next();
    if matches!(index_arg.as_deref(), Some("-h" | "--help")) {
        print_search_help();
        return Ok(0);
    }
    let index = index_arg
        .or_else(|| ambient.default_index.clone())
        .ok_or_else(|| {
            DslError::invalid("search requires <index>", SEARCH_USAGE)
        })?;
    let mut query_arg: Option<String> = None;
    let mut full = false;
    let mut one_shot_reader = false;
    let mut fields: Option<Vec<String>> = None;
    while let Some(tok) = args.next() {
        match tok.as_str() {
            "-h" | "--help" => {
                print_search_help();
                return Ok(0);
            }
            "--full" => full = true,
            "--oneshot" => one_shot_reader = true,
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
                    SEARCH_USAGE,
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
    let resp = if one_shot_reader {
        Engine::search_one_shot(data_dir, &index, &req)?
    } else {
        Engine::open(data_dir)?.search(&index, &req, None)?
    };
    let options = RenderOptions {
        format,
        fields,
        full,
        index_hint: Some(index),
        ..Default::default()
    };
    let (text, _) = evidence::search(&resp, &req, &options)?;
    println!("{text}");
    Ok(0)
}

fn cmd_undo(
    engine: &Engine,
    mut args: impl Iterator<Item = String>,
    format: OutputFormat,
) -> Result<i32, DslError> {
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
    let execute = parse_execute_flag(args, "undo flag", "pass --execute to commit Session undo")?;
    let res = engine.undo(&index, &req_id, !execute)?;
    let toon = format!(
        "undo:\n  index: {}\n  undo_of: {}\n  affected_ids: {}\n  dry_run: {}\n  acknowledged: {}",
        res.index,
        res.undo_of,
        res.affected_ids.join(","),
        res.dry_run,
        res.acknowledged
    );
    let next = format!("Re-run with --execute to apply undo of '{}'", res.undo_of);
    print_dry_run_outcome(
        format,
        serde_json::to_string(&res).expect("serialize"),
        toon,
        res.dry_run,
        next,
    );
    Ok(0)
}

fn cmd_optimize(
    engine: &Engine,
    mut args: impl Iterator<Item = String>,
    format: OutputFormat,
) -> Result<i32, DslError> {
    let index = args.next().ok_or_else(|| {
        DslError::invalid(
            "optimize requires <index>",
            "vecsearch optimize <index> [--execute]",
        )
    })?;
    let execute =
        parse_execute_flag(args, "optimize flag", "pass --execute to commit hot->cold sealing")?;
    let res = engine.optimize(&index, !execute)?;
    let toon = format!(
        "optimize:\n  index: {}\n  sealed_docs: {}\n  new_segments: {}\n  total_cold_segments: {}\n  total_cold_docs: {}\n  remaining_hot_docs: {}\n  dry_run: {}",
        res.index,
        res.sealed_docs,
        res.new_segments,
        res.total_cold_segments,
        res.total_cold_docs,
        res.remaining_hot_docs,
        res.dry_run
    );
    let next = format!(
        "Re-run with --execute to seal {} hot docs into cold storage",
        res.sealed_docs
    );
    print_dry_run_outcome(
        format,
        serde_json::to_string(&res).expect("serialize"),
        toon,
        res.dry_run,
        next,
    );
    Ok(0)
}

struct ExportSnapshotArgs {
    index: String,
    out_path: PathBuf,
    vectors_out: Option<PathBuf>,
    quantize: vecsearch_core::VectorQuantization,
    opts: vecsearch_core::PublicSnapshotOptions,
}

fn parse_export_snapshot_args(
    mut args: impl Iterator<Item = String>,
) -> Result<ExportSnapshotArgs, DslError> {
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
    Ok(ExportSnapshotArgs {
        index,
        out_path,
        vectors_out,
        quantize,
        opts: vecsearch_core::PublicSnapshotOptions {
            public_fields: fields,
            vector_field,
            include_vectors,
        },
    })
}

fn cmd_export_snapshot(
    engine: &Engine,
    args: impl Iterator<Item = String>,
    format: OutputFormat,
) -> Result<i32, DslError> {
    let parsed = parse_export_snapshot_args(args)?;
    let snap = engine.export_public_snapshot(&parsed.index, &parsed.opts)?;
    if let Some(vec_path) = parsed.vectors_out {
        let (text_bytes, vec_bytes) = snap.to_split_bytes(parsed.quantize)?;
        std::fs::write(&parsed.out_path, &text_bytes).map_err(|e| DslError::Storage {
            reason: format!("write text snapshot {}: {e}", parsed.out_path.display()),
        })?;
        std::fs::write(&vec_path, &vec_bytes).map_err(|e| DslError::Storage {
            reason: format!("write vector sidecar {}: {e}", vec_path.display()),
        })?;
        if format == OutputFormat::Json {
            println!(
                "{}",
                serde_json::json!({
                    "index": parsed.index,
                    "out": parsed.out_path,
                    "vectors_out": vec_path,
                    "quantize": parsed.quantize,
                    "docs": snap.docs.len(),
                    "text_bytes": text_bytes.len(),
                    "vector_bytes": vec_bytes.len(),
                    "public_fields": snap.meta.public_fields,
                })
            );
        } else {
            println!(
                "snapshot:\n  index: {}\n  out: {}\n  vectors_out: {}\n  quantize: {:?}\n  docs: {}\n  text_bytes: {}\n  vector_bytes: {}\n  public_fields: {}",
                parsed.index,
                parsed.out_path.display(),
                vec_path.display(),
                parsed.quantize,
                snap.docs.len(),
                text_bytes.len(),
                vec_bytes.len(),
                snap.meta.public_fields.join(",")
            );
        }
    } else {
        let bytes = snap.to_bytes()?;
        std::fs::write(&parsed.out_path, &bytes).map_err(|e| DslError::Storage {
            reason: format!("write snapshot {}: {e}", parsed.out_path.display()),
        })?;
        if format == OutputFormat::Json {
            println!(
                "{}",
                serde_json::json!({
                    "index": parsed.index,
                    "out": parsed.out_path,
                    "docs": snap.docs.len(),
                    "bytes": bytes.len(),
                    "public_fields": snap.meta.public_fields,
                    "vector_field": snap.meta.vector_field.as_ref().map(|v| &v.name),
                })
            );
        } else {
            println!(
                "snapshot:\n  index: {}\n  out: {}\n  docs: {}\n  bytes: {}\n  public_fields: {}",
                parsed.index,
                parsed.out_path.display(),
                snap.docs.len(),
                bytes.len(),
                snap.meta.public_fields.join(",")
            );
        }
    }
    Ok(0)
}

fn cmd_graph(engine: &Engine, op: &str, mut args: impl Iterator<Item = String>) -> Result<i32, DslError> {
    let usage = || DslError::invalid("invalid graph arguments", "pass INDEX JSON or INDEX -");
    let index = args.next().ok_or_else(usage)?;
    let raw = match args.next() {
        Some(s) if s != "-" => s,
        _ => {
            let mut input = String::new();
            std::io::stdin().take(vecsearch_core::graph::REQUEST_BYTES as u64 + 1)
                .read_to_string(&mut input).map_err(|_| usage())?;
            input
        }
    };
    if raw.len() > vecsearch_core::graph::REQUEST_BYTES {
        return Err(DslError::GraphLimit("request_limit"));
    }
    if args.next().is_some() {
        return Err(usage());
    }
    let query = vecsearch_dsl::strict_json(&raw)
        .map_err(|e| DslError::invalid(e.to_string(), "pass one graph query object"))?;
    if op == "graph_read" {
        return graph_read::cli(engine, &index, query);
    }
    println!("{}", vecsearch_core::graph::graph_query(engine, &index, op, query, &Default::default())?);
    Ok(0)
}

fn cmd_fetch(engine: &Engine, mut args: impl Iterator<Item = String>) -> Result<i32, DslError> {
    let usage = || {
        DslError::invalid(
            "invalid fetch arguments",
            "use fetch INDEX [CITATIONS_JSON|-] [--compact] or pipe a citation array",
        )
    };
    let index = args.next().ok_or_else(usage)?;
    let mut raw = None;
    let mut compact = false;
    for arg in args {
        match arg.as_str() {
            "--compact" if !compact => compact = true,
            s if raw.is_none() && !s.starts_with("--") => raw = Some(arg),
            _ => return Err(usage()),
        }
    }
    let citations = vecsearch_dsl::strict_json(&read_arg_or_stdin(raw)?).map_err(|_| usage())?;
    let request = evidence::Fetch {
        index,
        citations,
        compact,
    };
    println!("{}", evidence::fetch(engine, request, None)?);
    Ok(0)
}

fn mcp_mode(mut args: impl Iterator<Item = String>) -> Result<(bool, bool), DslError> {
    match (args.next().as_deref(), args.next()) {
        (None, None) => Ok((false, false)),
        (Some("--allow-writes"), None) => Ok((true, false)),
        (Some("--graph-read"), None) => Ok((false, true)),
        _ => Err(DslError::invalid("invalid MCP arguments", "use mcp [--allow-writes|--graph-read]")),
    }
}

async fn run() -> Result<i32, DslError> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let ambient = AmbientConfig::discover(&cwd);

    let mut args = std::env::args().skip(1).peekable();
    let Some(flags) = parse_global_flags(&mut args)? else {
        return Ok(0);
    };

    let format = ambient.resolve_format(flags.format_override);
    let data_dir = ambient.resolve_data_dir(flags.data_dir_override);

    let Some(cmd) = args.next() else {
        print_usage();
        return Ok(2);
    };

    if matches!(cmd.as_str(), "immutable_publish" | "immutable_search") {
        #[cfg(feature = "immutable-flat")]
        return Ok(immutable_flat::cli(&cmd, args));
        #[cfg(not(feature = "immutable-flat"))]
        return Err(DslError::invalid("immutable flat commands require the opt-in build",
                                     "build vecsearch with --features immutable-flat"));
    }
    if cmd == "mcp" {
        #[cfg(feature = "immutable-flat")]
        if args.peek().is_some_and(|arg| arg == "--immutable-flat") {
            args.next();
            immutable_flat::serve(args).await?;
            return Ok(0);
        }

        let (allow_writes, graph_read) = mcp_mode(args)?;
        mcp::serve_mcp(Arc::new(Engine::open(&data_dir)?), allow_writes, graph_read)
            .await
            .map_err(|reason| DslError::Storage { reason })?;
        return Ok(0);
    }

    if cmd == "search" {
        return cmd_search(&data_dir, &ambient, args, format);
    }

    let mut engine = Engine::open(&data_dir)?;
    if cmd == "serve" && std::env::var("VECSEARCH_COLD_SEARCH_COUNTERS").as_deref() == Ok("1") {
        engine.enable_cold_search_counters();
    }
    let engine = Arc::new(engine);

    match cmd.as_str() {
        "serve" => {
            let addr = parse_bind_addr(args, "serve", "127.0.0.1:9200")?;
            http_api::serve_http(engine, addr)
                .await
                .map_err(|reason| DslError::Storage { reason })?;
            Ok(0)
        }
        #[cfg(feature = "grpc")]
        "serve-grpc" => {
            let addr = parse_bind_addr(args, "serve-grpc", "127.0.0.1:50051")?;
            vecsearch_core::grpc::serve_grpc(engine, addr)
                .await
                .map_err(|reason| DslError::Storage { reason })?;
            Ok(0)
        }
        "indices" => {
            let list = engine.list_indices()?;
            print!("{}", render_indices(&list, format));
            Ok(0)
        }
        "create" => cmd_create(&engine, args, format),
        "delete" => cmd_delete(&engine, args, format),
        "bulk" => cmd_bulk(&engine, &ambient, args, format),
        "get" => cmd_get(&engine, args),
        "ingest-code" => {
            println!("{}", ingest::ingest(&engine, &args.collect::<Vec<_>>())?);
            Ok(0)
        }
        "identifier" => {
            let request = identifier::Request::parse(args)?;
            println!("{}", identifier::search(&engine, request, None)?);
            Ok(0)
        }
        op @ ("traverse" | "reach" | "witness" | "graph_read") => cmd_graph(&engine, op, args),
        "fetch" => cmd_fetch(&engine, args),
        "undo" => cmd_undo(&engine, args, format),
        "optimize" => cmd_optimize(&engine, args, format),
        "export-snapshot" => cmd_export_snapshot(&engine, args, format),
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
