use crate::{
    encoding::{compact, hash},
    store::{Error, MAX_OUTPUT, MAX_ROWS, MAX_SQL, Result},
};
use rusqlite::{
    Batch, Connection,
    fallible_iterator::FallibleIterator,
    hooks::{AuthAction, AuthContext, Authorization},
    limits::Limit::*,
    types::{Value as Sql, ValueRef},
};
use serde_json::{Value, json};
const TABLES: &[(&str, &str)] = &[
    (
        "events",
        "One event per (run,seq). parent is an earlier id within run. offset and size are bytes. digest is the line SHA-256.",
    ),
    (
        "outcomes",
        "One initial failure per (run,seq). retry and win are first unchanged attempt and success sequence numbers. cost is interval tokens or null.",
    ),
    (
        "runs",
        "One run. terminal is closed, interrupted or null when no end was observed.",
    ),
];
const AGENT_TABLES: &[(&str, &str)] = &[
    (
        "nested_calls",
        "Marked Codex child commands. Fetch parent_id, child_id, result_id and receipt_id within run. Child status does not determine parent status.",
    ),
    (
        "mcp_links",
        "Unique direct Codex MCP call, completion and output IDs in one run and turn. Fetch each ID separately. Later duplicates revoke the link.",
    ),
    (
        "completions",
        "Latest Codex item per run, kind and hashed item ID. May overlap linked tool outcomes. Null status means unknown.",
    ),
    (
        "sessions",
        "One source journal per run. Session IDs are hashed. source_sha256 covers the journal, not the whole store.",
    ),
    (
        "events",
        "Original observations, including repeats. Cite by run, byte offset, size and line digest. Turn 0 precedes any observed start. Codex cumulative_usage is a snapshot, never sum these rows.",
    ),
    (
        "runs",
        "One session per run with observed turn starts, distinct tool calls, errors and unknown results.",
    ),
    (
        "spans",
        "One tool call per run and hashed call ID, paired with its first later result. Unknown status is not success.",
    ),
    (
        "models",
        "Latest Claude Code usage per message ID. Input, cache reads and cache writes are separate. Null means unavailable.",
    ),
    (
        "outcomes",
        "One confirmed tool failure. Neither adapter supplies retry links. Outcomes are unknown.",
    ),
];
const FUNCTIONS: &[&str] = &[
    "abs",
    "avg",
    "coalesce",
    "count",
    "date",
    "dense_rank",
    "first_value",
    "glob",
    "ifnull",
    "instr",
    "lag",
    "last_value",
    "lead",
    "length",
    "like",
    "lower",
    "ltrim",
    "max",
    "min",
    "nullif",
    "rank",
    "replace",
    "round",
    "row_number",
    "rtrim",
    "substr",
    "sum",
    "total",
    "trim",
    "typeof",
    "upper",
];

fn authorize(ctx: AuthContext<'_>, tables: &[(&str, &str)]) -> Authorization {
    let allowed = match ctx.action {
        AuthAction::Select | AuthAction::Recursive => true,
        AuthAction::Read {
            table_name,
            column_name,
        } => {
            tables.iter().any(|(t, _)| *t == table_name)
                && (ctx.database_name == Some("main")
                    || (ctx.database_name.is_none() && column_name.is_empty()))
        }
        AuthAction::Function { function_name } => FUNCTIONS
            .iter()
            .any(|f| f.eq_ignore_ascii_case(function_name)),
        _ => false,
    };
    if allowed {
        Authorization::Allow
    } else {
        Authorization::Deny
    }
}

fn relations(version: &str) -> &'static [(&'static str, &'static str)] {
    match version {
        crate::VERSION => TABLES,
        crate::agent::VERSION => AGENT_TABLES,
        crate::agent::V3 => &AGENT_TABLES[1..],
        crate::agent::V2 => &AGENT_TABLES[2..],
        _ => &AGENT_TABLES[3..],
    }
}
pub fn describe(db: &Connection, events: u64, version: &str) -> Result<Value> {
    let mut tables = json!({});
    for (name, meaning) in relations(version) {
        let mut stmt = db.prepare(&format!("PRAGMA table_info({name})"))?;
        let fields = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tables[name] = json!({"meaning":meaning,"columns":fields});
    }
    if version != crate::VERSION {
        let mut info = crate::agent::coverage(db, version)?;
        let extra = json!({"events":events,"tables":tables,"functions":FUNCTIONS,
          "limits":{"rows":MAX_ROWS,"default_rows":50,"output_bytes":MAX_OUTPUT,"sql_bytes":MAX_SQL,"seconds":5},
          "next":"Pin source_sha256. Run an investigations query. Fetch run and id for the source citation. Export a query page with html to include SQL and bindings.",
          "investigations":{
              "session_health":include_str!("session_health.sql").trim(),
              "session_usage":include_str!("session_usage.sql").trim(),
              "tool_health":"SELECT s.harness, c.tool, count(*) AS calls, count(*) FILTER (WHERE c.status='error') AS errors, count(*) FILTER (WHERE c.status='unknown') AS unknown_results, count(*) FILTER (WHERE c.result_id IS NULL) AS missing_results FROM spans c JOIN sessions s USING(run) GROUP BY s.harness,c.tool ORDER BY errors DESC,unknown_results DESC,s.harness,c.tool",
              "tool_failures":"SELECT s.harness,c.run,c.turn,c.tool,c.id AS call_id,c.result_id AS id FROM spans c JOIN sessions s USING(run) WHERE c.status='error' ORDER BY c.run,c.id",
              "command_failures":"SELECT run,id,turn,exit_code FROM events WHERE kind='command' AND exit_code<>0 ORDER BY run,id",
              "missing_results":"SELECT run,id,turn,tool FROM spans WHERE result_id IS NULL ORDER BY run,id"
          },
          "example":"SELECT harness,sum(calls),sum(errors),sum(unknown_results) FROM runs GROUP BY harness ORDER BY harness"});
        info.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        if version == crate::agent::VERSION {
            info["next"] = json!(
                "Use investigate (MCP trace_investigate) with budget 4096 to discover failures. Pin source_sha256 for follow-up reads. Use investigations for SQL."
            );
            info["cite"] = json!(
                "Use trace-store cite with snapshot, scope, run, anchor, ordered linked ids and budget on stdin. Returns complete citations only."
            );
            info["window"] = json!({"anchor":"Use a nested child_id, call, result or linked MCP completion ID",
                "required":["snapshot","run","id","budget"],"min_bytes":1024,"max_bytes":16384});
            info["investigations"]["nested_calls"] = json!(
                "SELECT n.run,n.parent_id,n.child_id,n.result_id,n.receipt_id,c.status AS child_status,c.exit_code FROM nested_calls n JOIN events c ON c.run=n.run AND c.id=n.child_id ORDER BY n.run,n.parent_id,n.child_id"
            );
        }
        if matches!(version, crate::agent::VERSION | crate::agent::V3) {
            info["investigations"]["linked_completions"] = json!(
                "SELECT run,id AS call_id,completion_id,result_id,status FROM spans WHERE completion_id IS NOT NULL ORDER BY run,id"
            );
            info["investigations"]["tool_failures"] = json!(
                "SELECT s.harness,c.run,c.turn,c.tool,c.id AS call_id,coalesce(c.completion_id,c.result_id) AS id FROM spans c JOIN sessions s USING(run) WHERE c.status='error' ORDER BY c.run,c.id"
            );
        }
        if version != crate::agent::LEGACY {
            info["investigations"]["completion_health"] = json!(
                "SELECT run,kind,count(*) AS items,count(*) FILTER(WHERE status='error') AS errors,count(*) FILTER(WHERE status IS NULL) AS unknown,count(*) FILTER(WHERE exit_code<>0) AS nonzero FROM completions GROUP BY run,kind ORDER BY run,kind"
            );
            info["investigations"]["completion_failures"] = json!(
                "SELECT run,id,turn,kind,status,exit_code FROM completions WHERE status='error' OR exit_code<>0 ORDER BY run,id"
            );
        }
        return Ok(info);
    }
    let counts=db.query_row("SELECT count(*), sum(calls), sum(errors), sum(missing_usage),sum(terminal IS NULL) FROM runs",[],|row|{
        Ok([row.get::<_,i64>(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?])
    })?;
    Ok(
        json!({"events":events,"runs":counts[0],"calls":counts[1],"call_errors":counts[2],"missing_usage":counts[3],"open_runs":counts[4],
        "next":"Use the example SQL with snapshot=source_sha256. Fetch individual events by run and id.",
        "tables":tables,"functions":FUNCTIONS,
        "limits":{"rows":MAX_ROWS,"default_rows":50,"output_bytes":MAX_OUTPUT,"sql_bytes":MAX_SQL,"seconds":5},
        "example":"SELECT outcome,count(*) FROM outcomes GROUP BY outcome ORDER BY outcome"}),
    )
}

fn cell(value: ValueRef<'_>) -> Result<Value> {
    match value {
        ValueRef::Null => Ok(Value::Null),
        ValueRef::Integer(i) => Ok(json!(i)),
        ValueRef::Real(f) if f.is_finite() => Ok(json!(f)),
        ValueRef::Text(s) => Ok(json!(
            std::str::from_utf8(s).map_err(|_| Error::invalid("expected UTF-8 text"))?
        )),
        _ => Err(Error::invalid(
            "return finite numbers or text, not binary values",
        )),
    }
}

pub fn fetch(db: &Connection, run: i64, id: i64) -> Result<Value> {
    if run < 0 || id < 0 {
        return Err(Error::invalid(
            "run and id must be nonnegative signed 64-bit integers",
        ));
    }
    let mut stmt = db.prepare("SELECT * FROM events WHERE run=? AND id=?")?;
    let mut rows = stmt.query([run, id])?;
    let mut event = Value::Null;
    if let Some(row) = rows.next()? {
        for (i, name) in row.as_ref().column_names().iter().enumerate() {
            event[*name] = cell(row.get_ref(i)?)?;
        }
    }
    Ok(json!({"returned":usize::from(!event.is_null()),"run":run,"id":id,"event":event}))
}

fn scalar(v: &Value) -> Result<Sql> {
    match v {
        Value::Null => Ok(Sql::Null),
        Value::Bool(b) => Ok(Sql::Integer(i64::from(*b))),
        Value::String(s) => Ok(Sql::Text(s.clone())),
        Value::Number(n) if n.is_f64() => Ok(Sql::Real(n.as_f64().unwrap())),
        Value::Number(n) => n
            .as_i64()
            .map(Sql::Integer)
            .ok_or_else(|| Error::invalid("integer outside SQLite range")),
        _ => Err(Error::invalid("bind only JSON scalars with finite numbers")),
    }
}

fn bind(stmt: &mut rusqlite::Statement, params: &Value) -> Result<()> {
    let n = stmt.parameter_count();
    match params {
        Value::Array(a) => {
            if a.len() != n {
                return Err(Error::new(
                    "sqlite_error",
                    format!(
                        "Incorrect number of bindings supplied. The current statement uses {n}, and there are {} supplied.",
                        a.len()
                    ),
                ));
            }
            for (i, v) in a.iter().enumerate() {
                if stmt
                    .parameter_name(i + 1)
                    .is_some_and(|s| !s.starts_with('?'))
                {
                    return Err(Error::new(
                        "sqlite_error",
                        "use a JSON object for named bindings",
                    ));
                }
                stmt.raw_bind_parameter(i + 1, scalar(v)?)?;
            }
        }
        Value::Object(map) => {
            for i in 1..=n {
                let key=stmt.parameter_name(i).ok_or_else(||Error::new("sqlite_error",format!("Binding {i} has no name, but you supplied a dictionary (which has only names).")))?;
                let value = map.get(&key[1..]).ok_or_else(|| {
                    Error::new(
                        "sqlite_error",
                        format!("You did not supply a value for binding parameter {key}."),
                    )
                })?;
                stmt.raw_bind_parameter(i, scalar(value)?)?;
            }
        }
        _ => return Err(Error::invalid("check SQL parameter count and binding type")),
    }
    Ok(())
}

fn page(stmt: &mut rusqlite::Statement, limit: usize, start: usize, key: &str) -> Result<Value> {
    let columns = json!(stmt.column_names());
    let mut size = compact(&columns).len() + 2048;
    let mut rows = vec![];
    let mut cursor = stmt.raw_query();
    let mut truncated = false;
    let mut skipped = 0;
    while let Some(row) = cursor.next()? {
        if skipped < start {
            skipped += 1;
            continue;
        }
        if rows.len() == limit {
            truncated = true;
            break;
        }
        let values = (0..row.as_ref().column_count())
            .map(|i| cell(row.get_ref(i)?))
            .collect::<Result<Vec<_>>>()?;
        let value = Value::Array(values);
        size += compact(&value).len() + 1;
        if size > MAX_OUTPUT {
            if rows.is_empty() {
                return Err(Error::new(
                    "result_too_large",
                    "Project fewer or shorter columns",
                ));
            }
            truncated = true;
            break;
        }
        rows.push(value);
    }
    let next = start + rows.len();
    let mut result =
        json!({"columns":columns,"rows":rows,"returned":rows.len(),"truncated":truncated});
    if truncated && next <= 999999 {
        result["next_cursor"] = json!(format!("{key}.{next}"));
        result["next"] = json!(
            "Repeat the same query with cursor=next_cursor only for a stable unique ordering. Otherwise restart with ORDER BY."
        );
    } else if truncated {
        result["next"] = json!("Narrow the query with a key range and restart without a cursor.");
    }
    Ok(result)
}

fn position(cursor: Option<String>, key: &str) -> Result<usize> {
    let Some(c) = cursor else { return Ok(0) };
    c.split_once('.').filter(|(k,n)|*k==key && n.len()<=6 && n.bytes().all(|b|b.is_ascii_digit()))
        .and_then(|(_,n)|n.parse().ok()).ok_or_else(||Error::new("invalid_cursor","Repeat the original SQL and parameters on the same snapshot or restart without a cursor"))
}

fn validate_params(params: &Value) -> Result<()> {
    if params.to_string().len() > MAX_OUTPUT
        || params.as_array().is_some_and(|a| a.len() > 64)
        || params.as_object().is_some_and(|o| o.len() > 64)
    {
        return Err(Error::invalid("use at most 64 parameters in 64 KiB"));
    }
    // Validate all values, including unused names, before SQL or cursor errors.
    match params {
        Value::Array(a) => a.iter().try_for_each(|v| scalar(v).map(drop)),
        Value::Object(o) => o.values().try_for_each(|v| scalar(v).map(drop)),
        _ => Err(Error::invalid("expected a JSON array or object")),
    }
}

pub fn select_page(
    db: &Connection,
    context: &Value,
    sql: &str,
    mut params: Value,
    limit: usize,
    cursor: Option<String>,
) -> Result<Value> {
    if !(1..=MAX_ROWS).contains(&limit) {
        return Err(Error::invalid("use --limit from 1 through 200"));
    }
    if sql.trim().is_empty() || sql.len() > MAX_SQL || sql.contains('\0') {
        return Err(Error::invalid("supply one SELECT up to 8192 bytes"));
    }
    validate_params(&params)?;
    params.sort_all_objects();
    let key = hash(
        compact(&json!([
            context["source_sha256"],
            context["scope"],
            sql,
            params
        ]))
        .as_bytes(),
    );
    let start = position(cursor, &key)?;
    for (category, max) in [
        (SQLITE_LIMIT_LENGTH, MAX_OUTPUT),
        (SQLITE_LIMIT_SQL_LENGTH, MAX_SQL),
        (SQLITE_LIMIT_COLUMN, 64),
        (SQLITE_LIMIT_EXPR_DEPTH, 64),
        (SQLITE_LIMIT_VARIABLE_NUMBER, 64),
    ] {
        db.set_limit(category, max as i32)?;
    }
    let tables = relations(context["version"].as_str().unwrap());
    db.authorizer(Some(move |ctx: AuthContext<'_>| authorize(ctx, tables)))?;
    let mut batch = Batch::new(db, sql);
    let mut stmt = batch
        .next()?
        .ok_or_else(|| Error::invalid("expected a read-only query"))?;
    if !matches!(batch.next(), Ok(None)) {
        return Err(Error::new(
            "sqlite_error",
            "You can only execute one statement at a time.",
        ));
    }
    if !stmt.readonly() || stmt.column_count() == 0 {
        return Err(Error::invalid("expected one read-only query"));
    }
    bind(&mut stmt, &params)?;
    page(&mut stmt, limit, start, &key)
}
