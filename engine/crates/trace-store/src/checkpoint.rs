//! Durable, local, ordered reads against a pinned agent trace store.
//! Use a private checkpoint file per investigation. Never expose this writer over MCP.
use crate::{
    Error, Request, Result, agent, check_scope, encoding::hash, parse_json, read, reader, snapshot,
};
use evidence_ledger::{Coverage, Ledger};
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
                    | Request::Investigate { cursor: None, .. }
                    | Request::Query { cursor: None, .. }
                    | Request::Fetch { .. }
            )
        }) {
            return Err(Error::invalid(
                "Use a first-page query or investigation, fetch or a named window",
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
    // Slots identify read obligations within this exact plan, never trace event IDs.
    // Local SQLite reads cost no wire bytes. Reserve the balance for one delivery.
    fn replay(&self, p: &Plan, id: &str, input: usize, slots: &[i64]) -> Result<Ledger> {
        if self.results.len() > slots.len() {
            return Err(invalid());
        }
        let mut ledger = Ledger::new(
            id,
            slots,
            true,
            p.budget,
            input,
            p.budget.saturating_sub(input),
        )
        .map_err(|_| too_large())?;
        let mut verified = Vec::new();
        for (&slot, v) in slots.iter().zip(&self.results) {
            if v["truncated"] != true
                && v["coverage"].as_str().is_none_or(|c| c == "complete")
                && !(v.get("event").is_some() && v["returned"] == 0)
            {
                verified.push(slot);
            }
        }
        ledger.admit(0).map_err(|_| invalid())?;
        ledger.settle(id, 0, &verified).map_err(|_| invalid())?;
        Ok(ledger)
    }

    fn checked_ready(&self, steps: usize, goals: usize, satisfied: bool) -> Result<bool> {
        let completed = self.results.len();
        let terminal = self.exhausted || self.failed.is_some();
        let ready = terminal || completed == steps || satisfied;
        if (self.acknowledged && !ready)
            || (terminal && (completed == steps || satisfied))
            || (satisfied && completed != goals)
            || self.failed.as_ref().is_some_and(|v| {
                self.exhausted
                    || v["step"] != completed
                    || !v["error"]["error"]
                        .as_str()
                        .is_some_and(|code| PERMANENT.contains(&code))
            })
        {
            return Err(invalid());
        }
        Ok(ready)
    }

    fn receipt(&self, p: &Plan, id: &str, input: usize) -> Result<(Progress, Vec<u8>)> {
        let slots: Vec<_> = (0..p.steps.len() as i64).collect();
        let ledger = self.replay(p, id, input, &slots)?;
        let goals = p
            .steps
            .iter()
            .take_while(|s| matches!(s, Request::Window { .. }))
            .count();
        let satisfied = p.policy == Policy::LinkedFailures
            && ledger.supports(id, &slots[..goals])
            && self.results[..goals].iter().all(failed_anchor);
        let ready = self.checked_ready(slots.len(), goals, satisfied)?;
        let coverage = if self.exhausted {
            "budget"
        } else if ledger.coverage() != Coverage::Complete {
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
            answer["satisfied"] = json!(satisfied);
        }
        let body = answer.to_string().into_bytes();
        let (bytes, _) = ledger.finish(body.len()).map_err(|_| too_large())?;
        Ok((
            Progress {
                completed: self.results.len(),
                ready,
                acknowledged: self.acknowledged,
                bytes,
            },
            body,
        ))
    }

    fn append(
        &mut self,
        p: &Plan,
        id: &str,
        input: usize,
        result: Result<Value>,
    ) -> Result<Progress> {
        match result {
            Ok(value) => self.results.push(value),
            Err(e) if PERMANENT.contains(&e.code) => {
                self.failed = Some(json!({"step": self.results.len(), "error": e.json()}));
            }
            Err(e) => return Err(e),
        }
        match self.receipt(p, id, input) {
            Ok((progress, _)) => Ok(progress),
            Err(e) if e.code == "transfer_too_large" => {
                if self.failed.take().is_none() {
                    self.results.pop();
                }
                self.exhausted = true;
                Ok(self.receipt(p, id, input)?.0)
            }
            Err(e) => Err(e),
        }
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

fn too_large() -> Error {
    Error::new("transfer_too_large", "Reserve room for the answer envelope")
}

/// One local job. Retain its ID independently from the checkpoint file.
/// After `checkpoint_reopen_required`, resume with that ID and check progress.
pub struct Checkpoint {
    db: Option<Connection>,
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
    // In DELETE mode, also sync the directory after removing the rollback journal.
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=EXTRA")?;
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

fn reopen_required() -> Error {
    Error::new(
        "checkpoint_reopen_required",
        "Resume the original checkpoint with its saved ID and check progress before retrying",
    )
}

fn write_failed(cause: Error) -> Error {
    let mut error = reopen_required();
    error
        .message
        .push_str(&format!(". Checkpoint write failed ({cause})"));
    error
}

// Validation errors precede the write. Once persistence starts, even a failed
// commit may be visible to other connections. Discard the handle in that case.
fn update<T>(
    db: &mut Option<Connection>,
    id: &str,
    change: impl FnOnce(&mut State) -> Result<T>,
) -> Result<T> {
    let tx = db
        .as_mut()
        .ok_or_else(reopen_required)?
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut state = load(&tx, id)?;
    let value = change(&mut state)?;
    let result = state.save(&tx, id).and_then(|()| Ok(tx.commit()?));
    if let Err(cause) = result {
        *db = None;
        return Err(write_failed(cause));
    }
    Ok(value)
}

impl Checkpoint {
    fn connection(&self) -> Result<&Connection> {
        self.db.as_ref().ok_or_else(reopen_required)
    }

    /// Compute this before creation. A fresh nonce distinguishes intentionally repeated plans.
    pub fn id(input: &[u8]) -> String {
        hash(input)
    }

    /// Create a new checkpoint. Existing files are never overwritten.
    pub fn create(path: &Path, source: &Path, scope: &str, input: &[u8]) -> Result<Self> {
        let plan = Plan::parse(input, scope)?;
        plan.validate_source(source)?;
        let state = State::default();
        let id = Self::id(input);
        state.receipt(&plan, &id, input.len())?;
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
        let db = Self::initialize(path, input, &id, &state).map_err(write_failed)?;
        Ok(Self {
            db: Some(db),
            source: source.into(),
            plan,
            id,
            input_bytes: input.len(),
        })
    }

    fn initialize(path: &Path, input: &[u8], id: &str, state: &State) -> Result<Connection> {
        let mut db = connect(path)?;
        let tx = db.transaction()?;
        tx.execute_batch("CREATE TABLE trace_checkpoint_v1(
          id INTEGER PRIMARY KEY CHECK(id=1), plan BLOB NOT NULL, state BLOB NOT NULL, digest TEXT NOT NULL) STRICT")?;
        tx.execute(
            "INSERT INTO trace_checkpoint_v1 VALUES(1,?1,x'','')",
            [input],
        )?;
        state.save(&tx, id)?;
        tx.commit()?;
        Ok(db)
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
            db: Some(db),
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
        let state = load(self.connection()?, &self.id)?;
        Ok(state.receipt(&self.plan, &self.id, self.input_bytes)?.0)
    }

    /// Atomically commit the next result. A stale worker cannot advance a second time.
    pub fn advance(&mut self, expected: usize) -> Result<Progress> {
        update(&mut self.db, &self.id, |state| {
            let (prior, _) = state.receipt(&self.plan, &self.id, self.input_bytes)?;
            if prior.ready || prior.completed != expected {
                return Err(Error::new(
                    "stale_checkpoint",
                    "Reload progress before advancing",
                ));
            }
            self.plan.validate_source(&self.source)?;
            let result = self.plan.run(&self.source, expected);
            state.append(&self.plan, &self.id, self.input_bytes, result)
        })
    }

    /// Recheck each committed read before returning the unacknowledged answer.
    /// A crash before acknowledgement can repeat delivery. Deduplicate by job ID.
    pub fn pending(&self) -> Result<Vec<u8>> {
        let state = load(self.connection()?, &self.id)?;
        let (progress, body) = state.receipt(&self.plan, &self.id, self.input_bytes)?;
        if !progress.ready || state.acknowledged {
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
        Ok(body)
    }

    /// Call only after the consumer has durably handled this ID and answer.
    pub fn acknowledge(&mut self, body: &[u8]) -> Result<()> {
        update(&mut self.db, &self.id, |state| {
            let (progress, expected) = state.receipt(&self.plan, &self.id, self.input_bytes)?;
            if !progress.ready || state.acknowledged || expected != body {
                return Err(invalid());
            }
            state.acknowledged = true;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;
