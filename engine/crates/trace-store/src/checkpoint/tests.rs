use super::*;
use crate::{Harness, ingest_agent};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
};
use tempfile::TempDir;

struct Fixture {
    dir: TempDir,
    source: PathBuf,
    ledger: PathBuf,
    input: Vec<u8>,
}
impl Fixture {
    fn new(steps: Value, budget: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("db");
        let ledger = dir.path().join("ledger");
        let journal = dir.path().join("claude");
        fs::write(
            &journal,
            include_str!("../../../../../examples/traces/claude.ndjson"),
        )
        .unwrap();
        let info = ingest_agent(&source, &journal, "demo", Harness::ClaudeCode).unwrap();
        let input=json!({"scope":"demo","snapshot":info["source_sha256"],"nonce":"one","budget":budget,"steps":steps}).to_string().into_bytes();
        Self {
            dir,
            source,
            ledger,
            input,
        }
    }
    fn start(&self) -> Checkpoint {
        Checkpoint::create(&self.ledger, &self.source, "demo", &self.input).unwrap()
    }
    fn open(&self) -> Checkpoint {
        Checkpoint::resume(
            &self.ledger,
            &self.source,
            "demo",
            &Checkpoint::id(&self.input),
        )
        .unwrap()
    }
}
fn window() -> Value {
    json!({"name":"window","args":{"run":1,"id":4,"budget":4096}})
}

#[test]
fn checkpoint_connections_sync_journal_deletion() {
    let f = Fixture::new(json!([window()]), 4096);
    for job in [f.start(), f.open()] {
        let mode: String = job
            .connection()
            .unwrap()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        let level: i32 = job
            .connection()
            .unwrap()
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        assert_eq!(level, 3); // EXTRA
    }
}

#[test]
fn failed_commit_requires_reopen_before_any_operation() {
    let f = Fixture::new(json!([window()]), 4096);
    let mut job = f.start();
    // Veto the commit so the original position survives.
    job.connection()
        .unwrap()
        .commit_hook(Some(|| true))
        .unwrap();
    let err = job.advance(0).unwrap_err();
    assert_eq!(err.code, "checkpoint_reopen_required");
    assert_eq!(job.progress().unwrap_err().code, err.code);
    assert_eq!(job.pending().unwrap_err().code, err.code);
    assert_eq!(job.advance(0).unwrap_err().code, err.code);
    assert_eq!(job.acknowledge(b"").unwrap_err().code, err.code);

    let mut resumed = f.open();
    let prior = resumed.progress().unwrap();
    assert_eq!(prior.completed, 0);
    let end = resumed.advance(prior.completed).unwrap();
    let body = resumed.pending().unwrap();
    resumed
        .connection()
        .unwrap()
        .commit_hook(Some(|| true))
        .unwrap();
    assert_eq!(resumed.acknowledge(&body).unwrap_err().code, err.code);
    assert_eq!(resumed.pending().unwrap_err().code, err.code);
    assert_eq!(resumed.acknowledge(&body).unwrap_err().code, err.code);

    let mut retry = f.open();
    assert_eq!(retry.progress().unwrap(), end);
    assert_eq!(retry.pending().unwrap(), body);
    retry.acknowledge(&body).unwrap();
    assert!(f.open().progress().unwrap().acknowledged);
}

#[test]
fn failed_save_discards_the_connection_before_retry() {
    let f = Fixture::new(json!([window()]), 4096);
    let mut job = f.start();
    let prior = job.progress().unwrap();
    job.connection()
        .unwrap()
        .execute_batch("PRAGMA query_only=ON")
        .unwrap();
    // BEGIN IMMEDIATE fails before any state can be written.
    assert_eq!(job.advance(0).unwrap_err().code, "SQLITE_READONLY");
    assert_eq!(job.progress().unwrap(), prior);
    job.connection()
        .unwrap()
        .execute_batch(
            "PRAGMA query_only=OFF;
         CREATE TEMP TRIGGER fail_save BEFORE UPDATE ON trace_checkpoint_v1
         BEGIN SELECT RAISE(ABORT, 'injected checkpoint write failure'); END;",
        )
        .unwrap();
    let err = job.advance(0).unwrap_err();
    assert!(err.message.contains("injected checkpoint write failure"));
    assert_eq!(err.code, "checkpoint_reopen_required");
    assert_eq!(job.progress().unwrap_err().code, err.code);
    let mut retry = f.open();
    assert_eq!(retry.progress().unwrap(), prior);
    assert!(retry.advance(prior.completed).unwrap().ready);
}

#[test]
fn stale_worker_budget_and_delivery() {
    let f = Fixture::new(json!([window(), window(), window()]), 1024);
    let mut job = f.start();
    let mut stale = f.open();
    assert!(Checkpoint::create(&f.ledger, &f.source, "demo", &f.input).is_err());
    assert!(Checkpoint::resume(&f.ledger, &f.source, "other", &Checkpoint::id(&f.input)).is_err());
    assert!(Checkpoint::resume(&f.ledger, &f.source, "demo", "other").is_err());
    let p = job.advance(0).unwrap();
    assert!(p.bytes <= 1024);
    assert!(stale.advance(0).is_err());
    let p = if p.ready { p } else { job.advance(1).unwrap() };
    let body = stale.pending().unwrap();
    assert_eq!(body.len() + f.input.len(), p.bytes);
    assert_eq!(parse_json(&body).unwrap()["coverage"], "budget");
    assert!(job.acknowledge(b"wrong").is_err());
    job.acknowledge(&body).unwrap();
    assert!(stale.acknowledge(&body).is_err());
    assert!(f.open().pending().is_err());
}
#[test]
fn discovery_replays_without_caller_supplied_ids() {
    let f = Fixture::new(json!([{"name":"investigate","args":{"budget":1024}}]), 4096);
    let mut job = f.start();
    assert!(job.advance(0).unwrap().ready);
    let body = job.pending().unwrap();
    drop(job);
    let mut resumed = f.open();
    assert_eq!(resumed.pending().unwrap(), body);
    let answer = parse_json(&body).unwrap();
    assert_eq!(answer["coverage"], "complete");
    let finding = &answer["results"][0]["findings"][0];
    assert_eq!(finding["tool"], "Read");
    assert_eq!(finding["citations"].as_array().unwrap().len(), 2);
    resumed.acknowledge(&body).unwrap();
    assert!(f.open().pending().is_err());
}

#[test]
fn missing_and_truncated_survive_final_fetch() {
    for first in [
        json!({"name":"fetch","args":{"run":1,"id":999}}),
        json!({"name":"query","args":{"sql":"SELECT id FROM events ORDER BY id","limit":1}}),
    ] {
        let f = Fixture::new(
            json!([first,{"name":"fetch","args":{"run":1,"id":2}}]),
            4096,
        );
        let mut job = f.start();
        job.advance(0).unwrap();
        assert!(job.pending().is_err());
        assert!(f.open().advance(1).unwrap().ready);
        let out = parse_json(&job.pending().unwrap()).unwrap();
        assert_eq!(out["coverage"], "incomplete");
        assert_eq!(out["recovery"], "unknown");
        assert_eq!(out["results"][1]["returned"], 1);
    }
}
#[test]
fn reject_changed_evidence_and_stale_source() {
    let f = Fixture::new(json!([window()]), 4096);
    let mut job = f.start();
    job.advance(0).unwrap();
    let original = job.pending().unwrap();
    let db = Connection::open(&f.source).unwrap();
    db.execute(
        "UPDATE events SET digest=lower(hex(randomblob(32))) WHERE id=4",
        [],
    )
    .unwrap();
    assert_eq!(job.pending().unwrap_err().code, "stale_evidence");
    assert!(job.acknowledge(b"").is_err());
    db.execute("UPDATE sessions SET source_sha256='changed'", [])
        .unwrap();
    assert!(f.open_failed());
    assert!(job.pending().is_err());
    assert_eq!(parse_json(&original).unwrap()["recovery"], "unknown");
}
impl Fixture {
    fn open_failed(&self) -> bool {
        Checkpoint::resume(
            &self.ledger,
            &self.source,
            "demo",
            &Checkpoint::id(&self.input),
        )
        .is_err()
    }
}
#[test]
fn corrupted_state_and_untrusted_plan() {
    let f = Fixture::new(json!([window()]), 4096);
    let job = f.start();
    job.connection()
        .unwrap()
        .execute("UPDATE trace_checkpoint_v1 SET state=x'00'", [])
        .unwrap();
    assert!(f.open_failed());
    let dup = String::from_utf8(f.input.clone())
        .unwrap()
        .replace("\"id\":4", "\"id\":true,\"id\":4");
    assert!(Plan::parse(dup.as_bytes(), "demo").is_err());
    assert!(
        Plan::parse(
            &Fixture::new(
                json!([{"name":"window","args":{"run":1,"id":true,"budget":4096}}]),
                4096
            )
            .input,
            "demo"
        )
        .is_err()
    );
}

#[test]
fn impossible_terminal_states_fail_even_with_valid_checksums() {
    let f = evidence(
        json!([window(), {"name":"fetch","args":{"run":1,"id":999}}]),
        4096,
    );
    let mut job = f.start();
    job.advance(0).unwrap();
    let db = job.connection().unwrap();
    let original = load(db, &job.id).unwrap();
    let mut state = original;
    state.exhausted = true;
    state.save(db, &job.id).unwrap();
    assert!(f.open_failed());
    state.exhausted = false;
    state.results.push(job.plan.run(&f.source, 1).unwrap());
    state.save(db, &job.id).unwrap();
    assert!(f.open_failed());
    assert!(job.pending().is_err());
}

fn stop_here() -> ! {
    println!("kill-point");
    std::io::stdout().flush().unwrap();
    loop {
        std::thread::park();
    }
}
#[test]
fn crash_worker() {
    let Some(root) = std::env::var_os("TRACE_CHECKPOINT_TEST_DIR") else {
        return;
    };
    let root = PathBuf::from(root);
    let mut job = Checkpoint::resume(
        &root.join("ledger"),
        &root.join("db"),
        "demo",
        &std::env::var("TRACE_CHECKPOINT_TEST_ID").unwrap(),
    )
    .unwrap();
    let mode = std::env::var("TRACE_CHECKPOINT_TEST_MODE").unwrap();
    if mode.starts_with("before") {
        job.connection()
            .unwrap()
            .commit_hook(Some(|| -> bool { stop_here() }))
            .unwrap();
    }
    if mode.ends_with("ack") {
        let body = job.pending().unwrap();
        // The destination commits independently. A retry must find the same
        // bytes under the same job ID before it can acknowledge delivery.
        let sink = Connection::open(root.join("consumer")).unwrap();
        sink.execute_batch("CREATE TABLE IF NOT EXISTS accepted(id TEXT PRIMARY KEY, body BLOB)")
            .unwrap();
        let inserted = sink
            .execute(
                "INSERT INTO accepted VALUES(?1,?2) ON CONFLICT(id) DO NOTHING",
                params![job.id, body],
            )
            .unwrap();
        assert_eq!(inserted, usize::from(mode == "before-ack"));
        let saved: Vec<u8> = sink
            .query_row("SELECT body FROM accepted WHERE id=?1", [&job.id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(saved, body);
        job.acknowledge(&body).unwrap();
    } else {
        let position = job.progress().unwrap().completed;
        job.advance(position).unwrap();
    }
    assert!(mode.starts_with("after"), "commit hook did not fire");
    stop_here();
}
fn interrupt(f: &Fixture, mode: &str) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "checkpoint::tests::crash_worker", "--nocapture"])
        .env("TRACE_CHECKPOINT_TEST_DIR", f.dir.path())
        .env("TRACE_CHECKPOINT_TEST_ID", Checkpoint::id(&f.input))
        .env("TRACE_CHECKPOINT_TEST_MODE", mode)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    let reached = output.lines().any(|l| l.unwrap().contains("kill-point"));
    if reached {
        child.kill().unwrap();
    }
    assert!(!child.wait().unwrap().success() && reached);
}
#[test]
fn abrupt_death_on_both_sides_of_step_and_ack() {
    let f = Fixture::new(json!([window()]), 4096);
    drop(f.start());
    interrupt(&f, "before-step");
    assert_eq!(f.open().progress().unwrap().completed, 0);
    interrupt(&f, "after-step");
    let job = f.open();
    assert_eq!(job.progress().unwrap().completed, 1);
    let body = job.pending().unwrap();
    drop(job);
    interrupt(&f, "before-ack");
    assert_eq!(f.open().pending().unwrap(), body);
    interrupt(&f, "after-ack");
    assert!(f.open().progress().unwrap().acknowledged);
    assert!(f.open().pending().is_err());
}

#[test]
fn killed_terminal_steps_match_uninterrupted_delivery() {
    let refused = json!({"name":"query","args":{"sql":"SELECT * FROM sqlite_master"}});
    let optional = json!({"name":"fetch","args":{"run":1,"id":999}});
    for (steps, budget, linked, coverage) in [
        (json!([window(), refused]), 4096, false, "incomplete"),
        (json!([window(), window(), window()]), 1024, false, "budget"),
        (json!([optional, window()]), 4096, true, "incomplete"),
    ] {
        let make = || {
            if linked {
                evidence(steps.clone(), budget)
            } else {
                Fixture::new(steps.clone(), budget)
            }
        };
        let control = make();
        let mut job = control.start();
        let mut end = job.progress().unwrap();
        let mut position = 0;
        while !end.ready {
            position = end.completed;
            end = job.advance(position).unwrap();
        }
        let expected = job.pending().unwrap();
        let answer = parse_json(&expected).unwrap();
        assert_eq!(answer["coverage"], coverage);
        assert_eq!(answer["recovery"], "unknown");
        if linked {
            assert_eq!(answer["satisfied"], true);
        } else if coverage != "budget" {
            assert_eq!(answer["failed"]["step"], 1);
        }
        let f = make();
        let mut interrupted = f.start();
        for i in 0..position {
            interrupted.advance(i).unwrap();
        }
        let prior = interrupted.progress().unwrap();
        drop(interrupted);
        interrupt(&f, "before-step");
        assert_eq!(f.open().progress().unwrap(), prior);
        assert!(f.open().pending().is_err());
        interrupt(&f, "after-step");
        assert_eq!(f.open().progress().unwrap(), end);
        assert_eq!(f.open().pending().unwrap(), expected);
        assert_eq!(f.input.len() + expected.len(), end.bytes);
        assert!(end.bytes <= budget);
        assert!(f.open().advance(position).is_err());
        interrupt(&f, "before-ack");
        assert_eq!(f.open().pending().unwrap(), expected);
        interrupt(&f, "after-ack");
        assert!(f.open().progress().unwrap().acknowledged);
        assert!(f.open().pending().is_err());
    }
}

#[test]
fn two_workers_cannot_commit_the_same_position() {
    let f = Fixture::new(json!([window(), window()]), 4096);
    let jobs = [f.start(), f.open()];
    let barrier = std::sync::Barrier::new(2);
    let outcomes = std::thread::scope(|scope| {
        jobs.map(|mut job| {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                job.advance(0)
            })
        })
        .map(|h| h.join().unwrap())
    });
    let mut codes = outcomes.map(|r| {
        r.map(|p| {
            assert_eq!(p.completed, 1);
            "ok"
        })
        .unwrap_or_else(|e| e.code)
    });
    codes.sort();
    assert_eq!(codes, ["ok", "stale_checkpoint"]);
    assert!(f.open().advance(1).unwrap().ready);
}

#[test]
fn swapped_state_never_rebinds_to_another_budget() {
    let f = Fixture::new(json!([window()]), 4096);
    let g = Fixture::new(json!([window()]), 1024);
    let mut job = f.start();
    job.advance(0).unwrap();
    let other = g.start();
    let (state, digest): (Vec<u8>, String) = job
        .connection()
        .unwrap()
        .query_row("SELECT state,digest FROM trace_checkpoint_v1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    other
        .connection()
        .unwrap()
        .execute(
            "UPDATE trace_checkpoint_v1 SET state=?,digest=?",
            params![state, digest],
        )
        .unwrap();
    assert!(g.open_failed());
    assert!(other.pending().is_err());
}

#[test]
fn a_real_append_invalidates_the_pending_prefix() {
    let f = Fixture::new(json!([window(), window()]), 4096);
    let mut job = f.start();
    job.advance(0).unwrap();
    let mut file = OpenOptions::new()
        .append(true)
        .open(f.dir.path().join("claude"))
        .unwrap();
    writeln!(
        file,
        r#"{{"type":"user","sessionId":"demo-review","message":{{"content":"more"}}}}"#
    )
    .unwrap();
    drop(file);
    ingest_agent(
        &f.source,
        &f.dir.path().join("claude"),
        "demo",
        Harness::ClaudeCode,
    )
    .unwrap();
    assert_eq!(job.advance(1).unwrap_err().code, "stale_snapshot");
    assert_eq!(job.progress().unwrap().completed, 1);
    assert!(f.open_failed());
}

#[test]
fn exact_byte_boundary_survives_restart() {
    let f = Fixture::new(json!([window(), window()]), 4096);
    let mut job = f.start();
    job.advance(0).unwrap();
    let exact = job.advance(1).unwrap().bytes;
    assert!((1025..4096).contains(&exact));
    for budget in [exact, exact - 1] {
        let g = Fixture::new(json!([window(), window()]), budget);
        g.start().advance(0).unwrap();
        let progress = g.open().advance(1).unwrap();
        assert_eq!(progress.completed, if budget == exact { 2 } else { 1 });
        let body = g.open().pending().unwrap();
        assert_eq!(g.input.len() + body.len(), progress.bytes);
        let value = parse_json(&body).unwrap();
        if budget == exact {
            assert_eq!(progress.bytes, budget);
            assert_eq!(value["coverage"], "complete");
        } else {
            assert_eq!(value["coverage"], "budget");
            assert!(progress.bytes < budget);
        }
    }
}

fn evidence(steps: Value, budget: usize) -> Fixture {
    let mut f = Fixture::new(steps, budget);
    let mut input = parse_json(&f.input).unwrap();
    input["policy"] = json!("linked_failures");
    f.input = serde_json::to_vec(&input).unwrap();
    f
}

#[test]
fn evidence_first_survives_restart_and_skips_only_optional_reads() {
    let f = evidence(
        json!([
            {"name":"fetch","args":{"run":1,"id":999}},window()
        ]),
        4096,
    );
    let progress = f.start().advance(0).unwrap();
    assert!(progress.ready);
    let mut reopened = f.open();
    assert!(reopened.advance(1).is_err());
    let bytes = reopened.pending().unwrap();
    assert_eq!(progress.bytes, f.input.len() + bytes.len());
    let v = parse_json(&bytes).unwrap();
    assert_eq!(v["results"][0]["anchor"], 4);
    assert_eq!(v["results"].as_array().unwrap().len(), 1);
    assert_eq!(v["satisfied"], true);
    assert_eq!(v["coverage"], "incomplete");
    assert_eq!(v["recovery"], "unknown");
    let db = Connection::open(&f.source).unwrap();
    db.execute("UPDATE events SET status='ok' WHERE id=4", [])
        .unwrap();
    assert_eq!(reopened.pending().unwrap_err().code, "stale_evidence");
}

#[test]
fn every_anchor_must_itself_be_a_linked_failure() {
    let f = evidence(
        json!([window(),{"name":"fetch","args":{"run":1,"id":3}},
        {"name":"window","args":{"run":1,"id":3,"budget":4096}}]),
        4096,
    );
    let mut job = f.start();
    assert!(!job.advance(0).unwrap().ready);
    assert!(!job.advance(1).unwrap().ready);
    assert!(job.advance(2).unwrap().ready);
    let v = parse_json(&job.pending().unwrap()).unwrap();
    assert_eq!(v["results"][1]["anchor"], 3);
    assert_eq!(v["results"][2]["returned"], 1);
    assert_eq!(v["coverage"], "complete");
    assert_eq!(v["satisfied"], false);
}

#[test]
fn reject_vacuous_and_duplicate_goals() {
    for steps in [
        json!([{"name":"fetch","args":{"run":1,"id":4}}]),
        json!([window(), window()]),
    ] {
        let f = evidence(steps, 4096);
        assert!(Checkpoint::create(&f.ledger, &f.source, "demo", &f.input).is_err());
        assert!(!f.ledger.exists());
    }
}

#[test]
fn satisfaction_respects_exact_transfer_limit() {
    // Include context requests so the exact boundary exceeds the 1 KiB minimum.
    let steps = json!([window(),
        {"name":"fetch","args":{"run":1,"id":1}},
        {"name":"fetch","args":{"run":1,"id":2}},
        {"name":"fetch","args":{"run":1,"id":3}},
        {"name":"fetch","args":{"run":1,"id":4}}]);
    let f = evidence(steps.clone(), 4096);
    let exact = f.start().advance(0).unwrap().bytes;
    assert!((1025..4096).contains(&exact));
    for limit in [exact, exact - 1] {
        let f = evidence(steps.clone(), limit);
        let progress = f.start().advance(0).unwrap();
        assert!(progress.ready && progress.bytes <= limit);
        let v = parse_json(&f.open().pending().unwrap()).unwrap();
        assert_eq!(v["satisfied"], limit == exact);
        assert_eq!(
            v["coverage"],
            if limit == exact {
                "incomplete"
            } else {
                "budget"
            }
        );
    }
}

#[test]
fn incomplete_evidence_never_satisfies_a_goal() {
    let f = evidence(json!([window()]), 4096);
    f.start().advance(0).unwrap();
    let mut v = parse_json(&f.open().pending().unwrap()).unwrap();
    let packet = &mut v["results"][0];
    assert!(failed_anchor(packet));
    for coverage in ["missing", "truncated"] {
        packet["coverage"] = json!(coverage);
        assert!(!failed_anchor(packet));
    }
    packet["coverage"] = json!("complete");
    for status in ["ok", "unknown"] {
        packet["members"][1][4][0][2] = json!(status);
        assert!(!failed_anchor(packet));
    }
}

#[test]
fn a_permanent_step_error_ends_the_job_and_keeps_earlier_results() {
    let f = Fixture::new(
        json!([window(), {"name":"query","args":{"sql":"SELECT * FROM sqlite_master"}}, window()]),
        8192,
    );
    let mut job = f.start();
    assert_eq!(job.advance(0).unwrap().completed, 1);
    let progress = job.advance(1).unwrap();
    assert!(progress.ready && progress.completed == 1);
    let mut reopened = f.open();
    assert_eq!(reopened.progress().unwrap(), progress);
    assert_eq!(reopened.advance(1).unwrap_err().code, "stale_checkpoint");
    let bytes = reopened.pending().unwrap();
    assert_eq!(progress.bytes, f.input.len() + bytes.len());
    let v = parse_json(&bytes).unwrap();
    assert_eq!(v["results"].as_array().unwrap().len(), 1);
    assert_eq!(v["failed"]["step"], 1);
    assert_eq!(v["failed"]["error"]["error"], "SQLITE_AUTH");
    assert_eq!(v["coverage"], "incomplete");
    reopened.acknowledge(&bytes).unwrap();
    assert!(f.open().progress().unwrap().acknowledged);
}
