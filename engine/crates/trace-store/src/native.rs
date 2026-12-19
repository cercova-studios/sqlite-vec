use super::*;
use std::fs;

const DEMO: &str = include_str!("../../../../examples/retries.ndjson");

#[test]
fn append_rollback_and_pinned_reads() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.db");
    let source = dir.path().join("events");
    fs::write(&source, DEMO.lines().next().unwrap()).unwrap();
    let old = ingest(&db, &source, "demo").unwrap();
    let pin = old["source_sha256"].as_str();
    fs::write(&source, format!("{DEMO}{{")).unwrap();
    assert!(ingest(&db, &source, "demo").is_err());
    let describe = || read(&db, "demo", pin, Request::Describe {}, || false);
    assert_eq!(describe().unwrap()["events"], 1);
    fs::write(&source, DEMO).unwrap();
    assert_eq!(ingest(&db, &source, "demo").unwrap()["inserted"], 6);
    assert_eq!(ingest(&db, &source, "demo").unwrap()["inserted"], 0);
    assert_eq!(describe().unwrap_err().code, "stale_snapshot");
    let expected = analyze(&source, "demo").unwrap();
    assert_eq!(expected["recovery_tokens"], 18);
    fs::remove_file(&source).unwrap();
    assert_eq!(
        read(&db, "demo", None, Request::Report { html: false }, || false).unwrap(),
        expected
    );
}

#[test]
fn interrupted_query_does_not_affect_the_next_reader() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.db");
    let source = dir.path().join("events");
    fs::write(&source, DEMO).unwrap();
    ingest(&db, &source, "demo").unwrap();
    let query = |sql: &str| Request::Query {
        sql: sql.into(),
        params: None,
        limit: None,
        cursor: None,
    };
    let long = query(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n) SELECT sum(i) FROM n",
    );
    assert_eq!(
        read(&db, "demo", None, long, || true).unwrap_err().code,
        "SQLITE_INTERRUPT"
    );
    for sql in [
        "DELETE FROM events",
        "SELECT count(*) FROM checkpoint",
        "SELECT 1; SELECT 2",
    ] {
        assert!(read(&db, "demo", None, query(sql), || false).is_err());
    }
    assert_eq!(
        read(
            &db,
            "demo",
            None,
            query("SELECT count(*) FROM events"),
            || false
        )
        .unwrap()["rows"],
        json!([[7]])
    );
}
