//! Multi-session store. Each journal is append-only and has its own content checkpoint.
use crate::{
    Error, Harness, Result,
    encoding::hash,
    store::{check_scope, open},
};
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek},
    path::Path,
};

pub const VERSION: &str = "agent-traces/v4";
pub const V3: &str = "agent-traces/v3";
pub const V2: &str = "agent-traces/v2";
pub const LEGACY: &str = "agent-traces/v1";
pub(crate) fn coverage(db: &Connection, version: &str) -> Result<Value> {
    let mut result=db.query_row("SELECT count(*),sum(turns),sum(calls),sum(errors),sum(unknown_results) FROM runs",[],|r|{
        Ok(json!({"runs":r.get::<_,i64>(0)?,"turns":r.get::<_,i64>(1)?,"calls":r.get::<_,i64>(2)?,
            "call_errors":r.get::<_,i64>(3)?,"unknown_results":r.get::<_,i64>(4)?,"retry_links":"unavailable"}))
    })?;
    result["commands"] = db.query_row(
        "SELECT count(*),count(*) FILTER(WHERE exit_code<>0) FROM events WHERE kind='command'",
        [],
        |r| Ok(json!({"receipts":r.get::<_,i64>(0)?,"nonzero":r.get::<_,i64>(1)?})),
    )?;
    result["missing_results"] = json!(db.query_row(
        "SELECT count(*) FROM spans WHERE result_id IS NULL",
        [],
        |r| r.get::<_, i64>(0)
    )?);
    if version == VERSION {
        result["nested_calls"] =
            json!(db.query_row("SELECT count(*) FROM nested_calls", [], |r| {
                r.get::<_, i64>(0)
            })?);
    }
    if matches!(version, VERSION | V3) {
        result["linked_completions"] = json!(db.query_row(
            "SELECT count(completion_id) FROM spans",
            [],
            |r| r.get::<_, i64>(0)
        )?);
    }
    if version != LEGACY {
        result["item_completions"]=db.query_row(
            "SELECT count(*),count(*) FILTER(WHERE status='error'),count(*) FILTER(WHERE status IS NULL)
             FROM completions",[],|r|Ok(json!({"items":r.get::<_,i64>(0)?,"errors":r.get::<_,i64>(1)?,"unknown":r.get::<_,i64>(2)?})))?;
    }
    Ok(result)
}
const LINE: u64 = 1 << 20;
const MAX_BYTES: u64 = 64 << 20;

pub(crate) fn manifest(
    db: &Connection,
    scope: &str,
) -> Result<Option<(&'static str, String, u64)>> {
    if !db.table_exists(None, "manifest")? {
        return Ok(None);
    }
    // Reuse the statement on the window connection. Read the pin in this transaction.
    let (bound, pin, n, version): (String, String, u64, String) = db
        .prepare_cached("SELECT scope,snapshot,events,version FROM manifest")?
        .query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                Error::new("wrong_store", "Unknown agent trace version")
            }
            other => other.into(),
        })?;
    if bound != scope {
        return Err(Error::new(
            "wrong_scope",
            "Use the scope bound to this database",
        ));
    }
    let version = [VERSION, V3, V2, LEGACY]
        .into_iter()
        .find(|v| *v == version)
        .ok_or_else(|| Error::new("wrong_store", "Unknown agent trace version"))?;
    Ok(Some((version, pin, n)))
}

fn read_line(input: &mut impl BufRead, buf: &mut Vec<u8>, watch: bool, limit: u64) -> Result<bool> {
    buf.clear();
    let n = input.by_ref().take(limit + 1).read_until(b'\n', buf)?;
    if n == 0 {
        return Ok(false);
    }
    if watch && n < limit as usize && !buf.ends_with(b"\n") {
        return Ok(false);
    }
    if n as u64 > limit || !buf.ends_with(b"\n") {
        return Err(Error::invalid(format!(
            "expected complete newline-terminated records up to {} MiB",
            limit / LINE
        )));
    }
    Ok(true)
}

fn identity(input: &mut BufReader<File>, h: Harness, len: u64, watch: bool) -> Result<String> {
    let mut buf = Vec::new();
    let mut prefix = input.by_ref().take(len);
    while read_line(
        &mut prefix,
        &mut buf,
        watch,
        if h == Harness::Codex { 4 * LINE } else { LINE },
    )? {
        let row: Value = serde_json::from_slice(&buf)
            .map_err(|_| Error::invalid("invalid JSON before session identifier"))?;
        if let Some(key) = h.session(&row) {
            input.rewind()?;
            return Ok(key);
        }
    }
    if watch {
        return Err(Error::new(
            "waiting_identity",
            "Waiting for session ID. Check --format",
        ));
    }
    Err(Error::invalid("missing session ID, check --format"))
}

struct Source {
    version: &'static str,
    run: i64,
    session: String,
    harness: Harness,
    bytes: u64,
    lines: u64,
    turn: u64,
    id: u64,
    digest: Sha256,
}

impl Source {
    fn resume(
        db: &Connection,
        input: &mut BufReader<File>,
        h: Harness,
        version: &'static str,
        session: String,
    ) -> Result<Self> {
        db.execute(
            "INSERT INTO sessions(harness,session) VALUES(?,?) ON CONFLICT DO NOTHING",
            params![h.name(), session],
        )?;
        let mut s = Self {
            version,
            session,
            harness: h,
            run: 0,
            bytes: 0,
            lines: 0,
            turn: 0,
            id: 0,
            digest: Sha256::new(),
        };
        let previous: Option<String> = db.query_row(
            "SELECT run,bytes,lines,turns,(SELECT count(*) FROM events WHERE events.run=sessions.run),source_sha256
             FROM sessions WHERE harness=? AND session=?",
            params![h.name(),s.session],
            |r| {
                s.run=r.get(0)?;
                s.bytes=r.get(1)?;
                s.lines=r.get(2)?;
                s.turn=r.get(3)?;
                s.id=r.get(4)?;
                r.get(5)
            },
        )?;
        if let Some(expected) = previous {
            let n = std::io::copy(&mut input.by_ref().take(s.bytes), &mut s.digest)?;
            if n != s.bytes || s.pin() != expected {
                return Err(Error::new(
                    "source_changed",
                    "Stored journal prefix changed. Use a separate database",
                ));
            }
        }
        Ok(s)
    }

    fn pin(&self) -> String {
        format!("{:x}", self.digest.clone().finalize())
    }

    fn record(&mut self, db: &Connection, line: &[u8]) -> Result<()> {
        let row: Value = serde_json::from_slice(line)
            .map_err(|_| Error::invalid(format!("invalid JSON at line {}", self.lines + 1)))?;
        if !row["type"].is_string()
            || self
                .harness
                .session(&row)
                .is_some_and(|id| id != self.session)
        {
            return Err(Error::invalid(
                "expected one session and typed JSON records per file",
            ));
        }
        let events = self.harness.decode(&row, self.version != LEGACY)?;
        let ts = row["timestamp"].as_str().filter(|s| {
            s.len() <= 40
                && s.bytes()
                    .all(|c| c.is_ascii_digit() || b".:-TZ+".contains(&c))
        });
        let digest = hash(line);
        let mut stmt =
            db.prepare_cached("INSERT INTO events VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")?;
        for e in events {
            self.turn += u64::from(e.kind == "start");
            self.id += 1;
            if self.id > 200000 {
                return Err(Error::invalid("limit each session to 200000 events"));
            }
            stmt.execute(params![
                self.run,
                self.id,
                self.turn,
                e.kind,
                ts,
                e.tool,
                e.status,
                e.link,
                e.model,
                e.input,
                e.output,
                e.read,
                e.write,
                e.exit,
                self.lines + 1,
                self.bytes,
                line.len(),
                digest
            ])?;
            self.record_keys(db, &row, &e)?;
        }
        self.lines += 1;
        self.bytes += line.len() as u64;
        self.digest.update(line);
        Ok(())
    }

    fn record_keys(&self, db: &Connection, row: &Value, e: &crate::adapter::Event) -> Result<()> {
        if self.harness != Harness::Codex || !matches!(self.version, VERSION | V3) {
            return Ok(());
        }
        if let Some((turn, signature)) = crate::adapter::mcp_key(row, e.kind, &self.session) {
            db.prepare_cached("INSERT INTO mcp_keys VALUES(?,?,?,?)")?
                .execute(params![self.run, self.id, turn, signature])?;
        }
        if self.version == VERSION
            && let Some(turn) = crate::adapter::boundary_turn(row, e, &self.session)
        {
            db.prepare_cached("INSERT INTO boundary_keys VALUES(?,?,?,?,?)")?
                .execute(params![self.run, self.id, turn, e.marker, e.kind])?;
        }
        Ok(())
    }

    fn append(&mut self, db: &Connection, input: &mut impl BufRead, watch: bool) -> Result<()> {
        let mut line = Vec::new();
        let limit = if matches!(self.version, VERSION | V3) && self.harness == Harness::Codex {
            4 * LINE
        } else {
            LINE
        };
        while read_line(input, &mut line, watch, limit)? {
            if self.lines >= 200000 || self.bytes + line.len() as u64 > MAX_BYTES {
                return Err(Error::invalid(
                    "limit each journal to 64 MiB and 200000 lines",
                ));
            }
            self.record(db, &line)?;
        }
        if self.id == 0 {
            if watch {
                return Err(Error::new(
                    "waiting_events",
                    "Waiting for a recognized event. Check --format",
                ));
            }
            return Err(Error::invalid("no recognized events, check --format"));
        }
        Ok(())
    }
}

fn publish(db: &Connection, s: &Source, scope: &str, total: u64) -> Result<String> {
    db.execute(
        "UPDATE sessions SET source_sha256=?,bytes=?,lines=?,turns=? WHERE run=?",
        params![s.pin(), s.bytes, s.lines, s.turn, s.run],
    )?;
    let pin = session_pin(db, s.version)?;
    db.execute("DELETE FROM manifest", [])?;
    db.execute(
        "INSERT INTO manifest VALUES(?,?,?,?)",
        params![s.version, scope, pin, total],
    )?;
    Ok(pin)
}

pub(crate) fn session_pin(db: &Connection, version: &str) -> Result<String> {
    let mut digest = Sha256::new();
    digest.update(version);
    let mut stmt =
        db.prepare_cached("SELECT run,harness,session,source_sha256 FROM sessions ORDER BY run")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        digest.update(r.get::<_, i64>(0)?.to_be_bytes());
        for i in 1..4 {
            digest.update(r.get::<_, String>(i)?)
        }
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub fn ingest_agent(path: &Path, source: &Path, scope: &str, h: Harness) -> Result<Value> {
    import(path, source, scope, h, false)
}

/// Poll one append-only journal. Leave any unfinished last record for the next poll.
pub fn poll_agent(path: &Path, source: &Path, scope: &str, h: Harness) -> Result<Value> {
    if !source.try_exists()? {
        check_scope(scope)?;
        return Err(Error::new("waiting_source", "Waiting for journal creation"));
    }
    import(path, source, scope, h, true)
}

fn import(path: &Path, source: &Path, scope: &str, h: Harness, watch: bool) -> Result<Value> {
    check_scope(scope)?;
    if !source.is_file()
        || path
            .canonicalize()
            .is_ok_and(|p| Some(p) == source.canonicalize().ok())
    {
        return Err(Error::invalid(
            "choose an existing source and separate database",
        ));
    }
    let mut input = BufReader::new(File::open(source)?);
    let before = input.get_ref().metadata()?;
    if before.len() > MAX_BYTES {
        return Err(Error::invalid("journal exceeds 64 MiB"));
    }
    let session = identity(&mut input, h, before.len(), watch)?;
    let mut db = open(path, true)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (version, old_pin, total) =
        if tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| {
            r.get::<_, bool>(0)
        })? {
            manifest(&tx, scope)?
                .ok_or_else(|| Error::new("wrong_store", "Use a separate agent trace database"))?
        } else {
            tx.execute_batch(include_str!("agent.sql"))?;
            (VERSION, String::new(), 0)
        };
    let mut s = Source::resume(&tx, &mut input, h, version, session)?;
    let old = (s.bytes, s.id);
    let remaining = before
        .len()
        .checked_sub(s.bytes)
        .ok_or_else(|| Error::new("source_busy", "Retry after concurrent append"))?;
    s.append(&tx, &mut input.by_ref().take(remaining), watch)?;
    let pending = verify_batch(&s, &mut input, before, watch)?;
    let inserted = s.id - old.1;
    if matches!(version, VERSION | V3) && h == Harness::Codex && inserted > 0 {
        // A duplicate can invalidate an earlier link, even if its metadata is missing.
        tx.execute(
            "DELETE FROM mcp_links WHERE run=?1 AND link IN
            (SELECT link FROM events WHERE run=?1 AND id>?2 AND kind IN
             ('call','result','mcp_completion','command_completion','file_completion'))",
            params![s.run, old.1],
        )?;
        tx.execute(
            concat!(
                "INSERT INTO mcp_links(run,link,call_id,completion_id,result_id) ",
                include_str!("link_mcp.sql")
            ),
            params![s.run, old.1],
        )?;
        if version == VERSION {
            tx.execute("DELETE FROM nested_calls WHERE run=?", [s.run])?;
            tx.execute(
                concat!(
                    "INSERT INTO nested_calls(run,parent_id,child_id,result_id,receipt_id) ",
                    include_str!("link_nested.sql")
                ),
                [s.run],
            )?;
        }
    }
    let pin = if s.bytes == old.0 {
        old_pin
    } else {
        publish(&tx, &s, scope, total + inserted)?
    };
    tx.commit()?;
    let mut receipt = json!({"version":version,"scope":scope,"source_sha256":pin,"session_sha256":s.pin(),
      "events":total+inserted,"inserted":inserted,"run":s.run,"harness":h.name(),"lines":s.lines});
    if watch {
        receipt["pending"] = json!(pending);
    }
    Ok(receipt)
}

fn verify_batch(
    s: &Source,
    input: &mut BufReader<File>,
    before: std::fs::Metadata,
    watch: bool,
) -> Result<bool> {
    let after = input.get_ref().metadata()?;
    let stable = if watch && after.len() > before.len() {
        // A live writer may have appended while we decoded. Recheck the
        // committed prefix before accepting a growing file.
        input.rewind()?;
        let mut digest = Sha256::new();
        std::io::copy(&mut input.by_ref().take(s.bytes), &mut digest)? == s.bytes
            && digest.finalize() == s.digest.clone().finalize()
    } else {
        (watch || before.len() == s.bytes)
            && before.len() == after.len()
            && before.modified()? == after.modified()?
    };
    if !stable {
        return Err(Error::new(
            "source_busy",
            "Journal changed during import. Retry on a stable snapshot",
        ));
    }
    Ok(s.bytes < after.len())
}
