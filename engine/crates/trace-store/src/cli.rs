use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    io::{self, Read},
    path::Path,
};
use trace_store::{Error, MAX_OUTPUT, MAX_SQL, Request, Result, VERSION};

const HELP: &str = "trace-store COMMAND --db PATH --scope NAME
  boundary        Print a hashed Codex child marker. Optional --target ABSOLUTE_PATH
                  adds a second JSON line declaring a diagnostic target. No database.
  ingest SOURCE   Import an append-only JSONL file.
                  Use --format codex or --format claude-code for agent journals in a separate store.
  watch SOURCE    Follow one --format codex|claude-code journal. Emit JSONL on changes.
                  [--interval-ms 100..60000 (default 1000)] [--polls N (default continuous)]
  describe        Show scope, counts, tables, snapshot and limits.
  focus           Filter a verified binary i2 delivery on stdin. No database.
                  --scope NAME --snapshot SHA256 --journal PATH --question TEXT
                  Use tool:NAME, anchor:ID or service:NAME. Check question_coverage.
  investigate     Discover cited failures. --budget 1024..16384 [--limit 1..32]
                  [--journals MANIFEST] Group repeats from pinned sources.
                  [--compact] Use f1 findings or g1 repeat groups.
                  [--selection packet|oldest|chains] Self-contained p1.
                  packet prioritizes links, oldest uses run and event order,
                  chains stops before standalone failures after a link fits.
                  --budget includes the plan, exchange and one binary delivery.
                  [--selection local] Pinned single journal i2. Omit --limit.
                  Requires the exact local prefix for resolve_local.
                  [--selection linked|index] One page with --total-budget.
                  Prefer linked f1 findings or return i1 event IDs for local
                  journal expansion. Omit --limit for index. No cursor or journals.
                  [--total-budget 1024..1048576] Count successful CLI exchanges.
                  Continue with --snapshot SHA256 --cursor TOKEN.
  query           Run one read-only SELECT with --sql SQL or stdin.
                  [--params JSON] [--limit 1..200 (default 50)] [--cursor TOKEN]
                  --input-json reads {sql, params?, snapshot?, limit?, cursor?} from stdin.
                  --html or --html-json exports one page including SQL and bindings.
  fetch           Retrieve one event and citation with --run N --id N.
  cite            Read {snapshot,scope,run,ids,anchor,budget} as JSONL. Return checked citations.
                  [--exact-ids] Require all observation IDs in source order.
  window          Check linked agent evidence with --snapshot SHA256 --run N --id N --budget 1024..16384 [--compact].
  report          Summarize retries. Use --html or --html-json for an offline report.
Reads accept --snapshot SHA256. Returns JSON by default. Exit codes 0 success, 1 error, 2 usage.
Example: trace-store query --db demo.db --scope demo --sql 'SELECT run FROM runs ORDER BY run'";
const REPORT_HELP: &str = "trace-report SOURCE --scope NAME [--html | --verify REPORT]
Read a journal in memory. Print a JSON report, render offline HTML or verify saved JSON.";

type Args = BTreeMap<String, String>;

fn flags(action: &str) -> std::result::Result<&'static [&'static str], String> {
    Ok(match action {
        "boundary" => &["target"],
        "ingest" => &["db", "scope", "format"],
        "watch" => &["db", "scope", "format", "interval-ms", "polls"],
        "describe" => &["db", "scope", "snapshot"],
        "focus" => &["scope", "snapshot", "journal", "question"],
        "investigate" => &[
            "db",
            "scope",
            "snapshot",
            "budget",
            "limit",
            "cursor",
            "journals",
            "selection",
            "compact",
            "total-budget",
        ],
        "query" => &[
            "db",
            "scope",
            "snapshot",
            "sql",
            "params",
            "cursor",
            "limit",
            "input-json",
            "html",
            "html-json",
        ],
        "fetch" => &["db", "scope", "snapshot", "run", "id"],
        "cite" => &["db", "scope", "exact-ids"],
        "window" => &["db", "scope", "snapshot", "run", "id", "budget", "compact"],
        "report" => &["db", "scope", "snapshot", "html", "html-json"],
        "analyze" => &["scope", "verify", "html"],
        _ => return Err("Unknown command".into()),
    })
}

fn option(
    flag: &str,
    args: &mut impl Iterator<Item = String>,
    valid: &[&str],
) -> std::result::Result<(String, String), String> {
    let (key, val) = flag
        .split_once('=')
        .map_or((flag, None), |(k, v)| (k, Some(v)));
    if !valid.contains(&key) {
        return Err("Unsupported option".into());
    }
    let value = if matches!(
        key,
        "html" | "html-json" | "input-json" | "compact" | "exact-ids"
    ) {
        if val.is_some() {
            return Err(format!("--{key} takes no value"));
        }
        String::new()
    } else if let Some(v) = val {
        v.to_owned()
    } else {
        args.next()
            .filter(|s| !s.starts_with("--"))
            .ok_or_else(|| format!("Missing value for --{key}"))?
    };
    Ok((key.to_owned(), value))
}

fn parse(
    action: &str,
    mut args: impl Iterator<Item = String>,
) -> std::result::Result<Args, String> {
    let valid = flags(action)?;
    let mut opts = Args::new();
    while let Some(arg) = args.next() {
        let (key, value) = if let Some(flag) = arg.strip_prefix("--") {
            option(flag, &mut args, valid)?
        } else if matches!(action, "ingest" | "watch" | "analyze") {
            ("source".into(), arg)
        } else {
            return Err("Unexpected positional argument".into());
        };
        if opts.insert(key, value).is_some() {
            return Err("Repeated argument".into());
        }
    }
    for key in ["scope", "db", "run", "id", "budget"] {
        if valid.contains(&key) && !opts.contains_key(key) {
            return Err(format!("Missing --{key}"));
        }
    }
    if matches!(action, "ingest" | "watch" | "analyze") && !opts.contains_key("source") {
        return Err("Missing source file".into());
    }
    if opts.contains_key("html") && (opts.contains_key("html-json") || opts.contains_key("verify"))
    {
        return Err("Choose one report format".into());
    }
    Ok(opts)
}

fn stdin(max: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    io::stdin().take((max + 1) as u64).read_to_end(&mut buf)?;
    if buf.len() > max {
        return Err(Error::invalid(format!("limit stdin to {max} bytes")));
    }
    Ok(buf)
}
fn query(db: &Path, scope: &str, args: &Args) -> Result<Value> {
    let mut pin = args.get("snapshot").cloned();
    let request = query_request(args, &mut pin)?;
    let read = if args.contains_key("html") || args.contains_key("html-json") {
        trace_store::query_report
    } else {
        trace_store::read
    };
    read(db, scope, pin.as_deref(), request, || false)
}

fn query_request(args: &Args, pin: &mut Option<String>) -> Result<Request> {
    let mut cursor = args.get("cursor").cloned();
    let mut limit = args.get("limit").cloned();
    let (sql, params) = if args.contains_key("input-json") {
        if args.contains_key("sql") || args.contains_key("params") {
            return Err(Error::invalid(
                "use --input-json alone without --sql or --params",
            ));
        }
        let mut obj = trace_store::parse_json(&stdin(131072)?)?;
        let obj = obj
            .as_object_mut()
            .ok_or_else(|| Error::invalid("expected an object"))?;
        let sql = obj
            .remove("sql")
            .and_then(|v| v.as_str().map(String::from))
            .ok_or_else(|| Error::invalid("expected sql string"))?;
        let params = obj.remove("params");
        for (key, slot) in [
            ("snapshot", pin),
            ("cursor", &mut cursor),
            ("limit", &mut limit),
        ] {
            if let Some(value) = obj.remove(key) {
                if slot.is_some() {
                    return Err(Error::invalid(format!("Supply {key} only once")));
                }
                let text = if key == "limit" {
                    value.as_u64().map(|n| n.to_string())
                } else {
                    value.as_str().map(String::from)
                };
                *slot = Some(text.ok_or_else(|| Error::invalid(format!("Invalid {key}")))?);
            }
        }
        if !obj.is_empty() {
            return Err(Error::invalid(
                "Use sql and optional params, snapshot, limit and cursor",
            ));
        }
        (sql, params)
    } else {
        let params = args
            .get("params")
            .map(|s| {
                if s.len() > MAX_OUTPUT {
                    Err(Error::invalid("limit JSON parameters to 64 KiB"))
                } else {
                    trace_store::parse_json(s.as_bytes())
                }
            })
            .transpose()?;
        let sql = match args.get("sql") {
            Some(s) => s.clone(),
            None => String::from_utf8(stdin(MAX_SQL)?)
                .map_err(|_| Error::invalid("expected UTF-8 SQL"))?,
        };
        (sql, params)
    };
    let limit = limit
        .map(|s| {
            s.parse()
                .map_err(|_| Error::invalid("use --limit from 1 through 200"))
        })
        .transpose()?;
    Ok(Request::Query {
        sql,
        params,
        limit,
        cursor,
    })
}
fn harness(args: &Args) -> Result<trace_store::Harness> {
    match args.get("format").map(String::as_str) {
        Some("codex") => Ok(trace_store::Harness::Codex),
        Some("claude-code") => Ok(trace_store::Harness::ClaudeCode),
        _ => Err(Error::invalid("expected --format codex or claude-code")),
    }
}

fn schedule(args: &Args) -> Result<(std::time::Duration, Option<u64>)> {
    let interval = args
        .get("interval-ms")
        .map_or("1000", String::as_str)
        .parse::<u64>()
        .ok()
        .filter(|n| (100..=60000).contains(n))
        .ok_or_else(|| Error::invalid("use --interval-ms 100 to 60000"))?;
    let polls = args
        .get("polls")
        .map(|s| {
            s.parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| Error::invalid("use a positive --polls count"))
        })
        .transpose()?;
    Ok((std::time::Duration::from_millis(interval), polls))
}

fn watch(args: &Args) -> Result<()> {
    use std::io::Write;
    let h = harness(args)?;
    let (interval, polls) = schedule(args)?;
    let mut last = None;
    let source = Path::new(&args["source"]);
    let db = Path::new(&args["db"]);
    let mut previous = None;
    for i in 1..=polls.unwrap_or(u64::MAX) {
        if i > 1 {
            std::thread::sleep(interval);
        }
        // Metadata only suppresses idle polls. Periodically verify the digest even on
        // filesystems with coarse timestamps. Always verify on the final poll.
        let stamp = source
            .metadata()
            .ok()
            .and_then(|m| Some((m.len(), m.modified().ok()?)));
        if stamp.is_some() && stamp == previous && i % 60 != 0 && polls != Some(i) && db.is_file() {
            continue;
        }
        previous = None;
        let receipt = match trace_store::poll_agent(db, source, &args["scope"], h) {
            Ok(v) => {
                previous = stamp;
                v
            }
            Err(e)
                if polls != Some(i)
                    && matches!(
                        e.code,
                        "waiting_identity"
                            | "waiting_events"
                            | "waiting_source"
                            | "source_busy"
                            | "SQLITE_BUSY"
                            | "SQLITE_LOCKED"
                    ) =>
            {
                json!({"waiting":e.code,"message":e.message})
            }
            Err(e) => return Err(e),
        };
        let key = (
            receipt["session_sha256"].clone(),
            receipt["pending"].clone(),
            receipt["waiting"].clone(),
        );
        if last.as_ref() != Some(&key) {
            writeln!(io::stdout().lock(), "{receipt}")?;
            last = Some(key);
        }
    }
    Ok(())
}
fn boundary(args: &Args) -> Result<Value> {
    let id = env::var("CODEX_TOOL_CALL_ID")
        .ok()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            Error::invalid("Run boundary inside a Codex command with CODEX_TOOL_CALL_ID")
        })?;
    let child = trace_store::child_marker(&id);
    if let Some(path) = args.get("target") {
        let target = trace_store::diagnostics::target_marker(&id, path)?;
        println!("{child}");
        return Ok(target);
    }
    Ok(child)
}

fn execute(action: &str, args: &Args) -> Result<Value> {
    if action == "boundary" {
        return boundary(args);
    }
    let scope = &args["scope"];
    if action == "focus" {
        let required = |key: &str| {
            args.get(key)
                .ok_or_else(|| Error::invalid(format!("Missing --{key}")))
        };
        let (path, pin, question) = (
            required("journal")?,
            required("snapshot")?,
            required("question")?,
        );
        let mut journal = Vec::new();
        let max = 64 << 20;
        std::fs::File::open(path)?
            .take(max + 1)
            .read_to_end(&mut journal)?;
        if journal.len() as u64 > max {
            return Err(Error::invalid("Limit the journal to 64 MiB"));
        }
        return trace_store::focus_local(&stdin(16384)?, &journal, scope, pin, question);
    }
    if action == "analyze" {
        let data = trace_store::analyze(Path::new(&args["source"]), scope)?;
        return match args.get("verify") {
            Some(p) => trace_store::verify(&data, Path::new(p)),
            None => Ok(data),
        };
    }
    let db = Path::new(&args["db"]);
    let number = |key: &str| {
        args[key]
            .parse()
            .map_err(|_| Error::invalid("expected a signed 64-bit integer"))
    };
    let request = match action {
        "ingest" => {
            let source = Path::new(&args["source"]);
            return if args.contains_key("format") {
                trace_store::ingest_agent(db, source, scope, harness(args)?)
            } else {
                trace_store::ingest(db, source, scope)
            };
        }
        "describe" => Request::Describe {},
        "investigate" => Request::Delivery {
            host: trace_store::Investigation {
                selection: trace_store::Selection::parse(
                    args.get("selection").map(String::as_str),
                )?,
                journals: args.get("journals").map(Into::into),
                compact: args.contains_key("compact"),
                total_budget: args
                    .get("total-budget")
                    .map(|s| s.parse())
                    .transpose()
                    .map_err(|_| Error::invalid("Use an integer total budget"))?,
                overhead: env::args_os().map(|s| s.len() + 1).sum::<usize>() + 1,
            },
            budget: args["budget"]
                .parse()
                .map_err(|_| Error::invalid("Use an integer byte budget"))?,
            limit: args
                .get("limit")
                .map(|s| s.parse())
                .transpose()
                .map_err(|_| Error::invalid("Use an integer limit"))?,
            cursor: args.get("cursor").cloned(),
        },
        "window" => Request::Window {
            compact: args.contains_key("compact"),
            run: number("run")?,
            id: number("id")?,
            budget: args["budget"]
                .parse()
                .map_err(|_| Error::invalid("Use an integer byte budget"))?,
        },
        "fetch" => Request::Fetch {
            run: number("run")?,
            id: number("id")?,
        },
        "query" => return query(db, scope, args),
        "report" => Request::Report {
            html: args.contains_key("html-json"),
        },
        _ => unreachable!(),
    };
    read_response(db, scope, args, request)
}

fn read_response(db: &Path, scope: &str, args: &Args, request: Request) -> Result<Value> {
    let cap = match request {
        Request::Window {
            compact: true,
            budget,
            ..
        } => Some(budget),
        _ => None,
    };
    let value = trace_store::read(
        db,
        scope,
        args.get("snapshot").map(String::as_str),
        request,
        || false,
    )?;
    if let Some(limit) = cap {
        let argv = env::args_os().map(|arg| arg.len() + 1).sum::<usize>();
        if argv + value.to_string().len() + 1 > limit {
            return Err(Error::invalid(
                "Transfer budget exceeded. Increase --budget or shorten the command",
            ));
        }
    }
    Ok(value)
}

fn cite(args: &Args) -> Result<()> {
    use std::io::{BufRead, Write};
    let mut reader = trace_store::WindowReader::default();
    let mut stream = io::stdin().lock();
    let mut input = Vec::new();
    let argv = env::args_os().map(|arg| arg.len() + 1).sum::<usize>();
    let mut stdout = io::stdout().lock();
    loop {
        input.clear();
        if (&mut stream).take(16385).read_until(b'\n', &mut input)? == 0 {
            return Ok(());
        }
        let path = Path::new(&args["db"]);
        let mut output = if args.contains_key("exact-ids") {
            reader.cite_exact(path, &args["scope"], &input, argv + 1, || false)?
        } else {
            reader.cite(path, &args["scope"], &input, argv + 1, || false)?
        };
        output.push(b'\n');
        stdout.write_all(&output)?;
        stdout.flush()?;
    }
}

pub fn main(standalone: bool) {
    let mut args = env::args().skip(1).collect::<Vec<_>>().into_iter();
    let help = if standalone { REPORT_HELP } else { HELP };
    if args.clone().any(|v| v == "--help" || v == "-h") || standalone && args.len() == 0 {
        println!("{help}");
        return;
    }
    let action = if standalone {
        "analyze".to_owned()
    } else if let Some(name) = args.next() {
        name
    } else {
        println!(
            "{}",
            json!({"version":VERSION,"executable":env::current_exe().ok(),
            "context":"No store selected. Supply --db and --scope.",
            "next":["describe --db PATH --scope SCOPE","query --help","ingest --help"]})
        );
        return;
    };
    if !standalone && action == "analyze" {
        eprintln!("{help}");
        std::process::exit(2)
    }
    let opts = parse(&action, args).unwrap_or_else(|msg| {
        eprintln!("{msg}\n{help}");
        std::process::exit(2)
    });
    if matches!(action.as_str(), "watch" | "cite") {
        let run = if action == "watch" { watch } else { cite };
        if let Err(e) = run(&opts) {
            emit(Err(e), false, false);
        }
        return;
    }
    emit(
        execute(&action, &opts),
        standalone,
        opts.contains_key("html"),
    );
}

fn emit(result: Result<Value>, standalone: bool, html: bool) {
    match result {
        Ok(data) if html => match data["html"].as_str() {
            Some(page) => print!("{page}"),
            None => println!("{}", trace_store::render(&data)),
        },
        Ok(data) => println!("{data}"),
        Err(e) => {
            let failure = if standalone {
                json!({"error":e.message})
            } else {
                e.json()
            };
            println!("{failure}");
            std::process::exit(1)
        }
    }
}
