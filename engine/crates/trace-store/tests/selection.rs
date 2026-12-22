use serde_json::{Value, json};
use std::fs;
use trace_store::{Harness, Investigation, Request, Selection, ingest_agent, read, resolve_index};

fn select(db: &std::path::Path, selection: Selection, overhead: usize) -> Value {
    let request = Request::Delivery {
        host: Investigation {
            selection,
            overhead,
            total_budget: Some(1024),
            ..Default::default()
        },
        budget: 1024,
        limit: None,
        cursor: None,
    };
    let page = read(db, "test", None, request, || false).unwrap();
    assert_eq!(page["spent"], overhead + page.to_string().len());
    assert!(page["spent"].as_u64().unwrap() <= 1024);
    assert!(page["next_cursor"].is_null());
    page
}

#[test]
fn index_recovers_checked_findings_and_rejects_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let journals = [
        (
            Harness::Codex,
            include_bytes!("../../../../examples/traces/child.ndjson").as_slice(),
        ),
        (
            Harness::ClaudeCode,
            include_bytes!("../../../../examples/traces/claude.ndjson").as_slice(),
        ),
    ];
    let path = dir.path().join("journal");
    for (h, bytes) in journals {
        fs::write(&path, bytes).unwrap();
        ingest_agent(&db, &path, "test", h).unwrap();
    }
    let page = select(&db, Selection::Index, 400);
    let expected = read(
        &db,
        "test",
        None,
        Request::Investigate {
            budget: 4096,
            limit: None,
            cursor: None,
        },
        || false,
    )
    .unwrap();
    assert_eq!(page["coverage"], "complete");
    for (i, (_, bytes)) in journals.into_iter().enumerate() {
        let item = &page["findings"][i];
        assert_eq!(
            resolve_index(item, bytes).unwrap(),
            vec![expected["findings"][i].clone()]
        );
        assert!(resolve_index(item, &bytes[1..]).is_err());
        let mut changed = item.clone();
        changed["i1"][0] = json!(42);
        assert!(resolve_index(&changed, bytes).is_err());
        let mut bad = item["i1"][2].as_str().unwrap().to_owned();
        bad.pop();
        changed["i1"][0] = item["i1"][0].clone();
        changed["i1"][2] = json!(bad);
        assert!(resolve_index(&changed, bytes).is_err());
    }
    let mut exact = page.clone();
    exact["spent"] = json!(1024);
    let edge = 1024 - exact.to_string().len();
    assert_eq!(select(&db, Selection::Index, edge)["spent"], 1024);
    let short = select(&db, Selection::Index, edge + 1);
    assert_eq!(short["coverage"], "budget");
    assert_eq!(short["findings"], json!([page["findings"][0]]));
}

#[test]
fn verified_chain_after_standalone_failures_is_ranked_before_limit() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let path = dir.path().join("journal");
    let (session, child) = include_str!("../../../../examples/traces/child.ndjson")
        .split_once('\n')
        .unwrap();
    let mut source = format!("{session}\n");
    for id in 1..=129 {
        let event = json!({"type":"event_msg","payload":{"type":"item_completed","item":{
            "id":format!("failure{id}"),"type":"CommandExecution","status":"failed","exit_code":1}}});
        source.push_str(&format!("{event}\n"));
    }
    source.push_str(child);
    fs::write(&path, &source).unwrap();
    ingest_agent(&db, &path, "test", Harness::Codex).unwrap();
    let linked = select(&db, Selection::Linked, 400);
    assert_eq!(linked["findings"][0]["f1"][1], 131);
    assert_eq!(linked["coverage"], "budget");
    let index = select(&db, Selection::Index, 400);
    assert_eq!(index["coverage"], "limit");
    let restored = resolve_index(&index["findings"][0], source.as_bytes()).unwrap();
    assert_eq!(restored.len(), 128);
    let small = select(&db, Selection::Index, 650);
    assert_eq!(small["coverage"], "budget");
    let prefix = resolve_index(&small["findings"][0], source.as_bytes()).unwrap();
    assert!(!prefix.is_empty() && prefix.len() < 128);
    assert_eq!(prefix, restored[..prefix.len()]);
}
