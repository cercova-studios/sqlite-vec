use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::fs;
use trace_store::{Harness, Investigation, Request, Selection, ingest_agent, read, resolve_index};

#[test]
fn local_index_requires_exact_source_and_framing() {
    use trace_store::{PacketRequest, resolve_local};
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let path = dir.path().join("journal");
    let bytes = include_bytes!("../../../../examples/traces/child.ndjson");
    fs::write(&path, bytes).unwrap();
    let receipt = ingest_agent(&db, &path, "test", Harness::Codex).unwrap();
    let pin = receipt["source_sha256"].as_str().unwrap();
    let fetch = |overhead, pin, limit| {
        read(
            &db,
            "test",
            pin,
            Request::Delivery {
                budget: 1024,
                limit,
                cursor: None,
                host: Investigation {
                    selection: Selection::Local,
                    overhead,
                    ..Default::default()
                },
            },
            || false,
        )
    };
    assert!(fetch(0, None, None).is_err());
    assert!(fetch(0, Some(pin), Some(1)).is_err());
    let client = || PacketRequest::admit_local("test", pin, 1024, 100, 512).unwrap();
    assert_eq!(&client().plan()[..10], b"i2\x04test\x80\x04\x00");
    assert!(PacketRequest::admit_local("test", pin, 1024, 471, 512).is_err());
    let first = fetch(0, Some(pin), None).unwrap();
    let decode = |v: &Value| URL_SAFE_NO_PAD.decode(v["i2"].as_str().unwrap()).unwrap();
    let overhead = 1024 - first.to_string().len() - client().plan().len() - decode(&first).len();
    let reply = fetch(overhead, Some(pin), None).unwrap();
    let rx = overhead - 100 + reply.to_string().len();
    assert!(client().finish(&reply, rx - 1).is_err());
    assert!(client().finish(&reply, rx + 1).is_err());
    assert!(
        PacketRequest::admit_local("test", &"0".repeat(64), 1024, 100, 512)
            .unwrap()
            .finish(&reply, rx)
            .is_err()
    );
    let raw = client().finish(&reply, rx).unwrap();
    let page = resolve_local(&raw, bytes).unwrap();
    assert_eq!(page["coverage"], "complete");
    assert_eq!(page["spent"], 1024);
    assert_eq!(
        page["findings"][0]["citations"].as_array().unwrap().len(),
        4
    );
    assert!(resolve_local(&raw, &bytes[1..]).is_err());
    for i in [5, raw.len() - 1, raw.len() - 5] {
        let mut bad = raw.clone();
        bad[i] ^= 1;
        assert!(resolve_local(&bad, bytes).is_err());
    }
    let partial = decode(&fetch(overhead + 1, Some(pin), None).unwrap());
    assert!(resolve_local(&partial, &bytes[1..]).is_err());
    let page = resolve_local(&partial, bytes).unwrap();
    assert_eq!(page["coverage"], "budget");
    assert_eq!(page["findings"], json!([]));
}

#[test]
fn chain_stop_is_partial_and_skips_charge_the_candidate_limit() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let path = dir.path().join("journal");
    let child = include_str!("../../../../examples/traces/child.ndjson");
    let (meta, rest) = child.split_once('\n').unwrap();
    let single = json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":"s",
        "turn_id":"t","item":{"type":"CommandExecution","id":"single","status":"failed",
        "exit_code":1,"aggregated_output":""}}});
    fs::write(&path, format!("{meta}\n{single}\n{rest}")).unwrap();
    ingest_agent(&db, &path, "test", Harness::Codex).unwrap();
    let fetch = |selection, limit, overhead| {
        let response = read(
            &db,
            "test",
            None,
            Request::Delivery {
                host: Investigation {
                    selection,
                    overhead,
                    ..Default::default()
                },
                budget: 1024,
                limit: Some(limit),
                cursor: None,
            },
            || false,
        )
        .unwrap();
        URL_SAFE_NO_PAD
            .decode(response["p1"].as_str().unwrap())
            .unwrap()
    };
    let decode = |b: &[u8]| trace_store::decode_packet(b).unwrap();
    let oldest = decode(&fetch(Selection::Oldest, 2, 0));
    let batch = decode(&fetch(Selection::Packet, 2, 0));
    assert_eq!(oldest["coverage"], "complete");
    assert_eq!(oldest["findings"][1], batch["findings"][0]);
    assert_eq!(oldest["findings"][0], batch["findings"][1]);
    let linked = decode(&fetch(Selection::Chains, 2, 0));
    assert_eq!(linked["coverage"], "satisfied");
    assert_eq!(linked["findings"], json!([batch["findings"][0]]));
    assert_eq!(decode(&fetch(Selection::Chains, 1, 0))["coverage"], "limit");
    let room = 1024
        - decode(&fetch(Selection::Oldest, 1, 0))["spent"]
            .as_u64()
            .unwrap() as usize;
    for policy in [Selection::Chains, Selection::Packet] {
        let first = decode(&fetch(policy, 1, room));
        assert_eq!(first["findings"], json!([]));
        assert_eq!(first["coverage"], "budget");
    }
    let mut bytes = fetch(Selection::Chains, 2, room);
    let fallback = decode(&bytes);
    assert_eq!(fallback["spent"], 1024);
    assert_eq!(fallback["coverage"], "budget");
    assert_eq!(fallback["findings"], json!([oldest["findings"][0]]));
    assert_eq!(
        decode(&fetch(Selection::Chains, 2, room + 1))["findings"],
        json!([])
    );
    bytes[4] |= 3;
    assert!(trace_store::decode_packet(&bytes).is_err());
}

#[test]
fn packet_charges_both_copies_and_never_splits_a_chain() {
    use trace_store::{PacketRequest, decode_packet};
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let path = dir.path().join("journal");
    fs::write(
        &path,
        include_bytes!("../../../../examples/traces/child.ndjson"),
    )
    .unwrap();
    ingest_agent(&db, &path, "test", Harness::Codex).unwrap();
    let named = read(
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
    let pin = named["source_sha256"].as_str().unwrap();
    let admit = |tx| PacketRequest::admit("test", Some(pin), 32, 1024, tx, 384);
    assert!(admit(598).is_ok());
    assert!(admit(599).is_err());
    assert!(admit(usize::MAX).is_err());
    let client = admit(100).unwrap();
    let plan = client.plan();
    assert_eq!(&plan[..10], b"p1\x04test\x20\x04\x00");
    assert_eq!(plan.len(), 42);
    let fetch = |overhead| {
        read(
            &db,
            "test",
            Some(pin),
            Request::Delivery {
                host: Investigation {
                    selection: Selection::Packet,
                    overhead,
                    ..Default::default()
                },
                budget: 1024,
                limit: None,
                cursor: None,
            },
            || false,
        )
    };
    let raw = |v: &Value| URL_SAFE_NO_PAD.decode(v["p1"].as_str().unwrap()).unwrap();
    let first = fetch(0).unwrap();
    let overhead = 1024 - first.to_string().len() - raw(&first).len() - plan.len();
    let bytes = raw(&fetch(overhead).unwrap());
    let response = fetch(overhead).unwrap();
    let rx = overhead - 100 + response.to_string().len();
    assert_eq!(client.finish(&response, rx).unwrap(), bytes);
    assert!(admit(100).unwrap().finish(&response, rx - 1).is_err());
    assert!(admit(100).unwrap().finish(&response, rx + 1).is_err());
    let page = decode_packet(&bytes).unwrap();
    assert_eq!(page["spent"], 1024);
    assert_eq!(page["source_sha256"], pin);
    assert_eq!(page["findings"], named["findings"]);
    assert_eq!(page["coverage"], "complete");
    for end in 0..bytes.len() {
        assert!(decode_packet(&bytes[..end]).is_err());
    }
    let mut invalid = bytes.clone();
    invalid[4] = 0;
    assert!(decode_packet(&invalid).is_err());
    let partial = decode_packet(&raw(&fetch(overhead + 1).unwrap())).unwrap();
    assert_eq!(partial["coverage"], "budget");
    assert_eq!(partial["findings"], json!([]));
    assert!(fetch(1024).is_err());
}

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
