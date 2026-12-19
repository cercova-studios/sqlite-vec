use crate::encoding::{self, hash};
use crate::store::{Error, Result, VERSION, check_scope, open};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

const LINE: u64 = 1 << 20;
const MAX_BYTES: u64 = 64 << 20;

#[derive(Default)]
pub(crate) struct State {
    pub hash: String,
    pub events: u64,
    bytes: u64,
    lines: u64,
    tail: u64,
}

pub(crate) fn checkpoint(db: &Connection, scope: &str) -> Result<State> {
    let sql = "SELECT version,scope,source_sha256,events,source_bytes,lines,tail
        FROM checkpoint WHERE singleton=1";
    let (version, bound, state) = db
        .query_row(sql, [], |row| {
            let state = State {
                hash: row.get(2)?,
                events: row.get(3)?,
                bytes: row.get(4)?,
                lines: row.get(5)?,
                tail: row.get(6)?,
            };
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, state))
        })
        .map_err(|e| match e.sqlite_error_code() {
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                e.into()
            }
            _ => Error::new("wrong_store", "Check the database path and store version"),
        })?;
    if version != VERSION
        || state.tail > state.bytes
        || state.tail > LINE
        || state.bytes > MAX_BYTES
        || state.lines > 200000
        || state.events > state.lines
    {
        return Err(Error::new(
            "wrong_store",
            "Expected a trace-store/v1 database",
        ));
    }
    if bound != scope {
        return Err(Error::new(
            "wrong_scope",
            "Use the scope bound to this database",
        ));
    }
    Ok(state)
}

fn resume(
    db: &Connection,
    input: &mut BufReader<File>,
    state: &mut State,
    digest: &mut Sha256,
) -> Result<()> {
    let mut prefix = input.by_ref().take(state.bytes);
    let mut buf = [0; 65536];
    loop {
        let n = prefix.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    if prefix.limit() != 0 {
        return Err(Error::new(
            "source_changed",
            "Source truncated. Use a new database",
        ));
    }
    if format!("{:x}", digest.clone().finalize()) != state.hash {
        return Err(Error::new(
            "source_changed",
            "Stored prefix changed. Use a new database",
        ));
    }
    if state.tail > 0 && !input.fill_buf()?.is_empty() {
        // The old last event gains a delimiter, so its byte citation changes.
        let start = state.bytes - state.tail;
        let mut line = Vec::new();
        input.by_ref().take(2).read_until(b'\n', &mut line)?;
        if line != b"\n" && line != b"\r\n" {
            return Err(Error::invalid("append a newline before the next record"));
        }
        digest.update(&line);
        state.bytes += line.len() as u64;
        state.tail = 0;
        input.seek(SeekFrom::Start(start))?;
        line.clear();
        input.by_ref().take(LINE + 1).read_until(b'\n', &mut line)?;
        if line.len() as u64 > LINE {
            return Err(Error::invalid("terminated line exceeds 1 MiB"));
        }
        db.execute(
            "UPDATE events SET size=?,digest=? WHERE offset=?",
            params![line.len(), hash(&line), start],
        )?;
    }
    Ok(())
}

fn insert(
    stmt: &mut rusqlite::Statement,
    event: &Value,
    sig: Option<String>,
    offset: u64,
    line: &[u8],
) -> Result<()> {
    let id = |key: &str| {
        event[key]
            .as_i64()
            .filter(|v| *v >= 0)
            .ok_or_else(|| Error::invalid("invalid run, seq, id or parent"))
    };
    let parent = (!event["parent"].is_null())
        .then(|| id("parent"))
        .transpose()?;
    let tokens = if event["tokens"].is_null() {
        None
    } else {
        Some(
            event["tokens"]
                .as_i64()
                .filter(|v| (0..=i32::MAX as i64).contains(v))
                .ok_or_else(|| Error::invalid("expected nonnegative 31-bit tokens or null"))?,
        )
    };
    let kind = event["kind"].as_str().unwrap_or_default();
    let status = event["status"].as_str().unwrap_or_default();
    if !matches!(
        (kind, status),
        ("start", "open")
            | ("call", "ok" | "error")
            | ("think", "ok")
            | ("end", "closed" | "interrupted")
    ) {
        return Err(Error::invalid("unsupported kind or status"));
    }
    let tool = if kind == "call" {
        event["tool"].as_str()
    } else {
        None
    };
    stmt.execute(params![
        id("run")?,
        id("seq")?,
        id("id")?,
        parent,
        kind,
        status,
        sig,
        tokens,
        offset,
        line.len(),
        hash(line),
        tool
    ])
    .map_err(|e| {
        if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
            Error::invalid("duplicate run id or seq")
        } else {
            e.into()
        }
    })?;
    Ok(())
}

fn validate(db: &Connection) -> Result<()> {
    let gap = db
        .query_row(
            "SELECT run FROM events WHERE run IN (SELECT run FROM changed) GROUP BY run
        HAVING min(seq)!=0 OR max(seq)!=count(*)-1 OR sum(kind='start' AND seq!=0)>0
        OR min(CASE WHEN kind='end' THEN seq END)<max(seq) LIMIT 1",
            [],
            |r| r.get::<_, i64>(0),
        )
        .optional()?;
    if let Some(run) = gap {
        return Err(Error::invalid(format!(
            "run {run} has a gap or misplaced start/end"
        )));
    }
    let bad = db
        .query_row(
            "SELECT e.run,e.id FROM events e LEFT JOIN events p
        ON e.run=p.run AND e.parent=p.id AND p.seq<e.seq
        WHERE e.parent IS NOT NULL AND e.run IN (SELECT run FROM changed) AND (p.id IS NULL OR
        (e.kind='call' AND (p.kind!='call' OR p.parent IS NOT NULL OR p.status!='error'))) LIMIT 1",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?;
    if let Some((run, id)) = bad {
        return Err(Error::invalid(format!(
            "run {run} event {id} has an invalid parent"
        )));
    }
    Ok(())
}

fn append(
    db: &Connection,
    input: &mut BufReader<File>,
    scope: &str,
    state: &mut State,
    digest: &mut Sha256,
) -> Result<()> {
    db.execute_batch("CREATE TEMP TABLE changed(run INTEGER PRIMARY KEY);
        CREATE TEMP TRIGGER track AFTER INSERT ON events BEGIN INSERT OR IGNORE INTO changed VALUES(new.run); END;")?;
    let mut stmt = db.prepare("INSERT INTO events VALUES(?,?,?,?,?,?,?,?,?,?,?,?)")?;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = input.by_ref().take(LINE + 1).read_until(b'\n', &mut line)? as u64;
        if n == 0 {
            break;
        }
        state.lines += 1;
        if n > LINE || state.bytes + n > MAX_BYTES || state.lines > 200000 {
            return Err(Error::invalid(
                "input exceeds 1 MiB per line, 64 MiB or 200000 records",
            ));
        }
        let annotate = |e: Error| {
            if e.code == "invalid_input" {
                Error::invalid(format!("line {} — {}", state.lines, e.message))
            } else {
                e
            }
        };
        if let Some((event, sig)) = encoding::event(&line, scope).map_err(annotate)? {
            insert(&mut stmt, &event, sig, state.bytes, &line).map_err(annotate)?;
            state.events += 1;
        }
        digest.update(&line);
        state.bytes += n;
        state.tail = if line.ends_with(b"\n") { 0 } else { n };
    }
    if state.events == 0 {
        return Err(Error::invalid(
            "no events in scope, check the file and --scope",
        ));
    }
    validate(db)
}

pub(crate) fn import(db: &mut Connection, path: &Path, scope: &str) -> Result<(State, u64)> {
    check_scope(scope)?;
    let mut input = BufReader::new(File::open(path)?);
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let before = input.get_ref().metadata()?;
    if before.len() > MAX_BYTES {
        return Err(Error::invalid("source exceeds 64 MiB"));
    }
    let mut digest = Sha256::new();
    let mut state = if tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master)", [], |r| {
        r.get::<_, bool>(0)
    })? {
        checkpoint(&tx, scope)?
    } else {
        tx.execute_batch(include_str!("schema.sql"))?;
        State::default()
    };
    let old_count = state.events;
    let unchanged = !state.hash.is_empty() && state.bytes == before.len();
    if !state.hash.is_empty() {
        resume(&tx, &mut input, &mut state, &mut digest)?;
    }
    if !unchanged {
        append(&tx, &mut input, scope, &mut state, &mut digest)?;
        state.hash = format!("{:x}", digest.finalize());
        tx.execute(
            "INSERT OR REPLACE INTO checkpoint VALUES(1,?,?,?,?,?,?,?)",
            params![
                VERSION,
                scope,
                state.hash,
                state.bytes,
                state.lines,
                state.tail,
                state.events
            ],
        )?;
    }
    let after = input.get_ref().metadata()?;
    if before.len() != after.len()
        || after.len() != state.bytes
        || before.modified()? != after.modified()?
    {
        return Err(Error::new(
            "source_busy",
            "File changed during import. Retry on a stable snapshot",
        ));
    }
    tx.commit()?;
    let inserted = state.events - old_count;
    Ok((state, inserted))
}

pub fn ingest(db: &Path, source: &Path, scope: &str) -> Result<Value> {
    check_scope(scope)?;
    if !source.is_file()
        || db
            .canonicalize()
            .is_ok_and(|p| Some(p) == source.canonicalize().ok())
    {
        return Err(Error::invalid(
            "choose an existing source file and separate store path",
        ));
    }
    let (state, inserted) = import(&mut open(db, true)?, source, scope)?;
    Ok(
        json!({"version":VERSION,"scope":scope,"source_sha256":state.hash,"source_bytes":state.bytes,"events":state.events,"inserted":inserted}),
    )
}
