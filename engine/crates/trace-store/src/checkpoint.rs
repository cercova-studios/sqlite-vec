//! Durable, local, ordered reads against a pinned agent trace store.
//! Use a private checkpoint file per investigation. Never expose this writer over MCP.
use crate::{
    Error, Request, Result, agent, check_scope, encoding::hash, parse_json, read, reader, snapshot,
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::OpenOptions,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Default, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Policy {
    #[default]
    Ordered,
    LinkedFailures,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    #[serde(default)]
    policy: Policy,
    nonce: String,
    scope: String,
    snapshot: String,
    budget: usize,
    steps: Vec<Request>,
}

impl Plan {
    fn parse(input: &[u8], scope: &str) -> Result<Self> {
        check_scope(scope)?;
        if input.len() > 16384 {
            return Err(Error::invalid("Plan exceeds 16384 bytes"));
        }
        let mut p: Self = serde_json::from_value(parse_json(input)?)
            .map_err(|_| Error::invalid("Check nonce, scope, snapshot, budget, steps and optional ordered or linked_failures policy"))?;
        if p.scope != scope {
            return Err(Error::new(
                "wrong_scope",
                "Use the scope bound to this investigation",
            ));
        }
        if !(1..=32).contains(&p.steps.len())
            || !(1024..=16384).contains(&p.budget)
            || !(1..=128).contains(&p.nonce.len())
        {
            return Err(Error::invalid(
                "Use 1–32 steps, a 1024–16384 byte budget and a unique 1–128 byte nonce",
            ));
        }
        if !p.steps.iter().all(|step| {
            matches!(
                step,
                Request::Window { compact: false, .. }
                    | Request::Query { cursor: None, .. }
                    | Request::Fetch { .. }
            )
        }) {
            return Err(Error::invalid(
                "Use a first-page query, fetch or a named window",
            ));
        }
        if p.policy == Policy::LinkedFailures {
            p.prioritize_windows()?;
        }
        Ok(p)
    }

    fn prioritize_windows(&mut self) -> Result<()> {
        let mut targets = std::collections::BTreeSet::new();
        for step in &self.steps {
            if let Request::Window {
                run, id, budget, ..
            } = step
                && (*run <= 0
                    || *id <= 0
                    || !(1024..=16384).contains(budget)
                    || !targets.insert((*run, *id)))
            {
                return Err(Error::invalid(
                    "Use distinct positive run and event IDs with valid window budgets",
                ));
            }
        }
        if targets.is_empty() {
            return Err(Error::invalid("Include at least one failure window"));
        }
        self.steps
            .sort_by_key(|step| !matches!(step, Request::Window { .. }));
        Ok(())
    }

    fn validate_source(&self, path: &Path) -> Result<()> {
        let db = reader(path)?;
        db.execute_batch("BEGIN")?;
        let (version, _, _) = snapshot(&db, &self.scope, Some(&self.snapshot))?;
        if version != agent::VERSION || agent::session_pin(&db, version)? != self.snapshot {
            return Err(Error::new(
                "stale_snapshot",
                "Expected the original agent-traces/v4 journals",
            ));
        }
        Ok(())
    }

    fn run(&self, path: &Path, index: usize) -> Result<Value> {
        let mut out = read(
            path,
            &self.scope,
            Some(&self.snapshot),
            self.steps[index].clone(),
            || false,
        )?;
        if out["version"] != agent::VERSION {
            return Err(invalid());
        }
        // Bind these fields once in the outer envelope.
        let obj = out.as_object_mut().ok_or_else(invalid)?;
        for key in ["version", "scope", "source_sha256"] {
            obj.shift_remove(key);
        }
        Ok(out)
    }
}

fn invalid() -> Error {
    Error::new(
        "invalid_checkpoint",
        "Use the original, intact checkpoint and investigation ID",
    )
}

#[derive(Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
struct State {
    results: Vec<Value>,
    exhausted: bool,
    acknowledged: bool,
    /// A step that fails the same way on every retry against the pinned snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed: Option<Value>,
}

// Errors a pinned, validated source reproduces on every retry. Unlisted codes
// (busy, locked, interrupted, changed source) roll back and can be retried.
const PERMANENT: &[&str] = &[
    "invalid_input",
    "invalid_cursor",
    "invalid_evidence",
    "unsupported_evidence",
    "result_too_large",
    "sqlite_error",
    "SQLITE_ERROR",
    "SQLITE_AUTH",
    "SQLITE_TOOBIG",
];

// Only called on the named results of checked windows. Another observation
// sharing the same journal record cannot establish the anchor's outcome.
fn failed_anchor(packet: &Value) -> bool {
    if packet["coverage"] != "complete" {
        return false;
    }
    packet["members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|record| record[4].as_array())
        .flatten()
        .any(|obs| {
            obs[0] == packet["anchor"]
                && obs[2] == "error"
                && matches!(
                    obs[1].as_str(),
                    Some("result" | "command_completion" | "mcp_completion")
                )
        })
}

impl State {
    fn satisfied(&self, p: &Plan) -> bool {
        p.policy == Policy::LinkedFailures
            && p.steps
                .iter()
                .take_while(|step| matches!(step, Request::Window { .. }))
                .enumerate()
                .all(|(i, _)| self.results.get(i).is_some_and(failed_anchor))
    }
    fn progress(&self, plan: &Plan, input_bytes: usize) -> Result<Progress> {
        let bytes = input_bytes + self.body(plan).len();
        if bytes > plan.budget
            || self.results.len() > plan.steps.len()
            || (self.acknowledged && !self.ready(plan))
        {
            return Err(invalid());
        }
        Ok(Progress {
            completed: self.results.len(),
            ready: self.ready(plan),
            acknowledged: self.acknowledged,
            bytes,
        })
    }

    fn ready(&self, p: &Plan) -> bool {
        self.exhausted
            || self.failed.is_some()
            || self.results.len() == p.steps.len()
            || self.satisfied(p)
    }

    fn body(&self, p: &Plan) -> Vec<u8> {
        let incomplete = self.results.iter().any(|v| {
            v["truncated"] == true
                || v["coverage"].as_str().is_some_and(|c| c != "complete")
                || (v.get("event").is_some() && v["returned"] == 0)
        });
        let coverage = if self.exhausted {
            "budget"
        } else if incomplete || self.results.len() != p.steps.len() {
            "incomplete"
        } else {
            "complete"
        };
        let mut answer = json!({
            "version": agent::VERSION,
            "scope": p.scope,
            "source_sha256": p.snapshot,
            "coverage": coverage,
            "recovery": "unknown",
            "results": self.results
        });
        if let Some(failed) = &self.failed {
            answer["failed"] = failed.clone();
        }
        if p.policy == Policy::LinkedFailures {
            answer["satisfied"] = json!(self.satisfied(p));
        }
        answer.to_string().into_bytes()
    }

    fn save(&self, db: &Connection, id: &str) -> Result<()> {
        let bytes = serde_json::to_vec(self).map_err(|_| invalid())?;
        if db.execute(
            "UPDATE trace_checkpoint_v1 SET state=?1,digest=?2 WHERE id=1",
            params![bytes, checksum(id, &bytes)],
        )? != 1
        {
            return Err(invalid());
        }
        Ok(())
    }
}

/// One local job. Retain its ID independently from the checkpoint file.
pub struct Checkpoint {
    db: Connection,
    source: PathBuf,
    plan: Plan,
    id: String,
    input_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub completed: usize,
    /// Terminal, including a budget stop. Inspect coverage before drawing conclusions.
    pub ready: bool,
    pub acknowledged: bool,
    /// Plan bytes plus the current serialized answer, including its envelope.
    pub bytes: usize,
}

fn connect(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_secs(2))?;
    // An intact row contains at most 16 KiB of plan and 16 KiB of output.
    db.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH, 65536)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL")?;
    Ok(db)
}

// Bind the committed prefix to this exact plan, including its nonce and cap.
// This detects damaged or swapped records in local storage, not hostile rewrites.
fn checksum(id: &str, bytes: &[u8]) -> String {
    hash(&[id.as_bytes(), bytes].concat())
}

fn load(db: &Connection, id: &str) -> Result<State> {
    let (input, bytes, digest): (Vec<u8>, Vec<u8>, String) = db.query_row(
        "SELECT plan,state,digest FROM trace_checkpoint_v1 WHERE id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if hash(&input) != id || checksum(id, &bytes) != digest {
        return Err(invalid());
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

impl Checkpoint {
    /// Compute this before creation. A fresh nonce distinguishes intentionally repeated plans.
    pub fn id(input: &[u8]) -> String {
        hash(input)
    }

    /// Create a new checkpoint. Existing files are never overwritten.
    pub fn create(path: &Path, source: &Path, scope: &str, input: &[u8]) -> Result<Self> {
        let plan = Plan::parse(input, scope)?;
        plan.validate_source(source)?;
        let state = State::default();
        if input.len() + state.body(&plan).len() > plan.budget {
            return Err(Error::new(
                "transfer_too_large",
                "Reserve room for the answer envelope",
            ));
        }
        if path == Path::new(":memory:") {
            return Err(Error::invalid("Use a durable checkpoint path"));
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)?;
        let mut db = connect(path)?;
        let tx = db.transaction()?;
        tx.execute_batch("CREATE TABLE trace_checkpoint_v1(
          id INTEGER PRIMARY KEY CHECK(id=1), plan BLOB NOT NULL, state BLOB NOT NULL, digest TEXT NOT NULL) STRICT")?;
        tx.execute(
            "INSERT INTO trace_checkpoint_v1 VALUES(1,?1,x'','')",
            [input],
        )?;
        let id = Self::id(input);
        state.save(&tx, &id)?;
        tx.commit()?;
        Ok(Self {
            db,
            source: source.into(),
            plan,
            id,
            input_bytes: input.len(),
        })
    }

    /// Reopen the original scope and snapshot. The ledger owns progress and the byte cap.
    pub fn resume(path: &Path, source: &Path, scope: &str, id: &str) -> Result<Self> {
        let db = connect(path)?;
        let input: Vec<u8> =
            db.query_row("SELECT plan FROM trace_checkpoint_v1 WHERE id=1", [], |r| {
                r.get(0)
            })?;
        if hash(&input) != id {
            return Err(invalid());
        }
        let plan = Plan::parse(&input, scope)?;
        plan.validate_source(source)?;
        let job = Self {
            db,
            source: source.into(),
            plan,
            id: id.into(),
            input_bytes: input.len(),
        };
        job.progress()?;
        Ok(job)
    }

    /// Read committed local progress without emitting any evidence.
    pub fn progress(&self) -> Result<Progress> {
        let state = load(&self.db, &self.id)?;
        state.progress(&self.plan, self.input_bytes)
    }

    /// Atomically commit the next result. A stale worker cannot advance a second time.
    pub fn advance(&mut self, expected: usize) -> Result<Progress> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut state = load(&tx, &self.id)?;
        if state.ready(&self.plan) || state.results.len() != expected {
            return Err(Error::new(
                "stale_checkpoint",
                "Reload progress before advancing",
            ));
        }
        self.plan.validate_source(&self.source)?;
        match self.plan.run(&self.source, expected) {
            Ok(result) => state.results.push(result),
            // End the job instead of retrying it forever. Earlier results stay deliverable.
            Err(e) if PERMANENT.contains(&e.code) => {
                state.failed = Some(json!({"step": expected, "error": e.json()}));
            }
            Err(e) => return Err(e),
        }
        if self.input_bytes + state.body(&self.plan).len() > self.plan.budget {
            if state.failed.take().is_none() {
                state.results.pop();
            }
            state.exhausted = true;
        }
        state.save(&tx, &self.id)?;
        let progress = state.progress(&self.plan, self.input_bytes)?;
        tx.commit()?;
        Ok(progress)
    }

    /// Recheck each committed read before returning the unacknowledged answer.
    /// A crash before acknowledgement can repeat delivery. Deduplicate by job ID.
    pub fn pending(&self) -> Result<Vec<u8>> {
        let state = load(&self.db, &self.id)?;
        state.progress(&self.plan, self.input_bytes)?;
        if !state.ready(&self.plan) || state.acknowledged {
            return Err(Error::new(
                "no_pending_answer",
                "Finish the plan or check acknowledgement",
            ));
        }
        self.plan.validate_source(&self.source)?;
        for (i, prior) in state.results.iter().enumerate() {
            if self.plan.run(&self.source, i)? != *prior {
                return Err(Error::new(
                    "stale_evidence",
                    "The committed evidence changed",
                ));
            }
        }
        Ok(state.body(&self.plan))
    }

    /// Call only after the consumer has durably handled this ID and answer.
    pub fn acknowledge(&mut self, body: &[u8]) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut state = load(&tx, &self.id)?;
        if !state.ready(&self.plan) || state.acknowledged || state.body(&self.plan) != body {
            return Err(invalid());
        }
        state.acknowledged = true;
        state.save(&tx, &self.id)?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
