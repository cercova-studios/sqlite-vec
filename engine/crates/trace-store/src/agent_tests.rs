use crate::{Harness::*, Request, ingest_agent, read};
use serde_json::json;
use std::fs;

#[test]
fn manifest_reuses_statement_but_rereads_the_pin() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE manifest(scope,snapshot,events,version);
        INSERT INTO manifest VALUES ('study','first',1,'agent-traces/v4');",
    )
    .unwrap();
    // SQLite calls the authorizer at prepare time, not on each execution.
    let prepares = Arc::new(AtomicUsize::new(0));
    let count = prepares.clone();
    db.authorizer(Some(move |ctx: AuthContext<'_>| {
        if matches!(
            ctx.action,
            AuthAction::Read {
                table_name: "manifest",
                column_name: "snapshot"
            }
        ) {
            count.fetch_add(1, Ordering::Relaxed);
        }
        Authorization::Allow
    }))
    .unwrap();
    assert_eq!(crate::snapshot(&db, "study", Some("first")).unwrap().2, 1);
    db.execute_batch("UPDATE manifest SET snapshot='next', events=2")
        .unwrap();
    assert_eq!(
        crate::snapshot(&db, "study", Some("first"))
            .unwrap_err()
            .code,
        "stale_snapshot"
    );
    assert_eq!(crate::snapshot(&db, "study", Some("next")).unwrap().2, 2);
    assert_eq!(prepares.load(Ordering::Relaxed), 1);
}

const CODEX: &str = concat!(
    r#"{"type":"session_meta","payload":{"id":"private-session"}}"#,
    "\n",
    r#"{"type":"event_msg","payload":{"type":"task_started"}}"#,
    "\n",
    r#"{"type":"response_item","payload":{"type":"custom_tool_call","call_id":"a","name":"exec","input":"private-data"}}"#,
    "\n",
    r#"{"type":"response_item","payload":{"type":"function_call_output","output":"unattached"}}"#,
    "\n",
    r#"{"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"a","output":[{"text":"{\"chunk_id\":\"c\",\"wall_time_seconds\":1,\"exit_code\":2,\"output\":\"private-data\"}"}]}}"#,
    "\n",
    r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":26}}}}"#,
    "\n"
);
const CLAUDE: &str = concat!(
    r#"{"type":"user","sessionId":"private-session","message":{"content":"private-data"}}"#,
    "\n",
    r#"{"type":"assistant","sessionId":"private-session","message":{"id":"m","model":"model-x","usage":{"input_tokens":5},"content":[{"type":"tool_use","id":"a","name":"Read","input":{"path":"private-data"}}]}}"#,
    "\n",
    r#"{"type":"assistant","sessionId":"private-session","message":{"id":"m","model":"model-x","usage":{"input_tokens":7},"content":[{"type":"tool_use","id":"a","name":"Read"}]}}"#,
    "\n"
);
const RESULT: &str = r#"{"type":"user","sessionId":"private-session","message":{"content":[{"type":"tool_result","tool_use_id":"a","is_error":true,"content":"private-data"}]}}"#;

#[test]
fn cross_harness_evidence_and_coverage() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let source = dir.path().join("source");
    let import = |h| ingest_agent(&db, &source, "local", h);
    fs::write(&source, CODEX).unwrap();
    let first = import(Codex).unwrap();
    assert_eq!(import(Codex).unwrap()["inserted"], 0);
    assert_eq!(
        ingest_agent(&db, &source, "wrong", Codex).unwrap_err().code,
        "wrong_scope"
    );
    fs::write(&source, CLAUDE).unwrap();
    import(ClaudeCode).unwrap();
    let report = || {
        read(&db, "local", None, Request::Report { html: false }, || {
            false
        })
        .unwrap()
    };
    assert_eq!(report()["unknown_results"], 2);
    fs::write(&source, format!("{CLAUDE}{RESULT}\n")).unwrap();
    assert_eq!(import(ClaudeCode).unwrap()["inserted"], 1);
    assert_eq!(
        read(
            &db,
            "local",
            first["source_sha256"].as_str(),
            Request::Describe {},
            || false
        )
        .unwrap_err()
        .code,
        "stale_snapshot"
    );
    let info = report();
    assert_eq!(info["calls"], 2);
    assert_eq!(info["commands"], json!({"receipts":1,"nonzero":1}));
    assert_eq!(info["unknown_results"], 1);
    assert_eq!(info["outcomes"], json!({"unknown":1}));
    assert!(info["recovery_tokens"].is_null());
    let query = |sql: &str| {
        read(
            &db,
            "local",
            None,
            Request::Query {
                sql: sql.into(),
                params: None,
                limit: None,
                cursor: None,
            },
            || false,
        )
    };
    assert_eq!(
        query("SELECT input_tokens,cache_read FROM models").unwrap()["rows"],
        json!([[7, null]])
    );
    assert_eq!(
        query("SELECT run,status FROM spans ORDER BY run").unwrap()["rows"],
        json!([[1, "unknown"], [2, "error"]])
    );
    assert_eq!(
        query("SELECT count(*) FROM events WHERE kind='unlinked_result'").unwrap()["rows"],
        json!([[1]])
    );
    assert!(query("SELECT * FROM manifest").is_err());
    assert!(query("DELETE FROM sessions").is_err());
    let bytes = fs::read(&db).unwrap();
    assert!(!bytes.windows(8).any(|w| w == b"private-"));
}

#[test]
fn reject_partial_mixed_and_rewritten_journals() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let source = dir.path().join("source");
    let import = |s: &str| {
        fs::write(&source, s).unwrap();
        ingest_agent(&db, &source, "local", ClaudeCode)
    };
    let pin = import(CLAUDE).unwrap();
    for broken in [
        format!("{CLAUDE}{RESULT}"),
        format!("{CLAUDE}{RESULT}\n{{\n"),
        CLAUDE.replace("model-x", "model-y"),
        format!("{CLAUDE}{}\n", RESULT.replace("private-session", "other")),
    ] {
        assert!(import(&broken).is_err());
        let replay = import(CLAUDE).unwrap();
        assert_eq!(replay["source_sha256"], pin["source_sha256"]);
        assert_eq!(replay["inserted"], 0);
    }
    assert!(ingest_agent(&db, &source, "local", Codex).is_err());
}
