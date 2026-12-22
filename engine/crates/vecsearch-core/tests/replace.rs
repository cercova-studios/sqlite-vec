use rusqlite::Connection;
use serde_json::json;
use std::collections::BTreeMap;
use tempfile::tempdir;
use vecsearch_core::Engine;
use vecsearch_dsl::{CreateIndexRequest, SearchRequest};

#[test]
fn failed_snapshot_rolls_back_upserts_deletions_and_derived_search() {
    let dir = tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    let mapping = CreateIndexRequest::parse_json(
        r#"{"settings":{"versioned":true},"mappings":{"properties":{"body":{"type":"text"}}}}"#,
    )
    .unwrap();
    engine.create_index("docs", &mapping).unwrap();
    let docs = BTreeMap::from([
        ("a".into(), json!({"body":"original"})),
        ("b".into(), json!({"body":"removed"})),
    ]);
    engine.replace_documents("docs", &mapping, &docs).unwrap();
    let update = BTreeMap::from([("a".into(), json!({"body":"changed"}))]);
    assert!(
        engine
            .replace_documents("docs", &mapping, &BTreeMap::new())
            .is_err()
    );
    let mut wrong = mapping.clone();
    wrong.settings.versioned = false;
    assert!(engine.replace_documents("docs", &wrong, &update).is_err());
    let conn = Connection::open(dir.path().join("docs.db")).unwrap();
    conn.execute_batch("CREATE TRIGGER fail_receipt BEFORE INSERT ON _requests BEGIN SELECT RAISE(ABORT,'receipt failure'); END;").unwrap();
    let err = engine
        .replace_documents("docs", &mapping, &update)
        .unwrap_err();
    assert!(err.to_string().contains("receipt failure"), "{err}");
    assert_eq!(
        engine.get_doc("docs", "a").unwrap()["_source"]["body"],
        "original"
    );
    assert_eq!(
        engine.get_doc("docs", "b").unwrap()["_source"]["body"],
        "removed"
    );
    let search = SearchRequest::parse_json(r#"{"query":{"match":{"body":"original"}}}"#).unwrap();
    assert_eq!(
        engine
            .search("docs", &search, None)
            .unwrap()
            .hits
            .total
            .value,
        1
    );
    conn.execute_batch("DROP TRIGGER fail_receipt").unwrap();
    let receipt = engine.replace_documents("docs", &mapping, &update).unwrap();
    assert_eq!(receipt.revision, Some(2));
    assert_eq!(
        engine
            .search("docs", &search, None)
            .unwrap()
            .hits
            .total
            .value,
        0
    );
}
