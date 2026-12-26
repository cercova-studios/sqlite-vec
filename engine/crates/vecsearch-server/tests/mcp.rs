mod common;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use vecsearch_core::{BinaryDocOp, Engine};
use vecsearch_dsl::{BulkAction, CreateIndexRequest};

fn session(flags: &[&str], check: impl FnOnce(&mut dyn FnMut(&str, Value) -> Value)) {
    let dir = tempfile::tempdir().unwrap();
    with_data(dir.path(), flags, check);
}

fn with_data(
    dir: &std::path::Path,
    flags: &[&str],
    check: impl FnOnce(&mut dyn FnMut(&str, Value) -> Value),
) {
    with_encoder(dir, flags, Value::to_string, check);
}

fn with_encoder(
    dir: &std::path::Path,
    flags: &[&str],
    encode: impl Fn(&Value) -> String,
    check: impl FnOnce(&mut dyn FnMut(&str, Value) -> Value),
) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_vecsearch"))
        .arg("--data-dir")
        .arg(dir)
        .arg("mcp")
        .args(flags)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in output.lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let mut id = 0;
    let mut rpc = |method: &str, params: Value| {
        id += 1;
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        writeln!(input, "{}", encode(&msg)).unwrap();
        let line = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id, "{response}");
        if method == "initialize" {
            writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0","method":"notifications/initialized"})
            )
            .unwrap();
        }
        response
    };
    let init = rpc(
        "initialize",
        json!({"protocolVersion":"2025-11-25","capabilities":{},
        "clientInfo":{"name":"test","version":"1"}}),
    );
    assert!(init["result"].is_object(), "{init}");
    check(&mut rpc);
    drop(input);
    assert!(child.wait().unwrap().success());
}

fn create() -> Value {
    json!({"index":"docs","body":{"mappings":{"properties":{"title":{"type":"text"}}}}})
}

#[test]
fn search_help_explains_oneshot_without_opening_data() {
    let dir = tempfile::tempdir().unwrap();
    for args in [["search", "--help"].as_slice(), &["search", "papers", "-h"]] {
        let output = common::cli(dir.path(), args);
        assert!(output.status.success(), "{output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(help.contains("--oneshot      Use a fresh reader for one search"));
        assert!(help.contains("4,097 through 8,192 rows"));
        assert!(help.contains("one-off filtered vector lookup"));
        assert!(help.contains("persistent vecsearch mcp session"));
        assert!(!dir.path().join("data").exists());
    }
}

#[test]
fn one_shot_reader_is_opt_in_and_bounds_exact_hnsw_scoring() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let engine = Engine::open(&data).unwrap();
    let mapping = CreateIndexRequest::parse_json(
        r#"{"mappings":{"properties":{
            "ordinal":{"type":"integer"},
            "emb":{"type":"knn_vector","dimension":2,"space_type":"l2","index_kind":"hnsw"}
        }}}"#,
    )
    .unwrap();
    engine.create_index("docs", &mapping).unwrap();
    let ops: Vec<_> = (1..=8194)
        .map(|ordinal| {
            let x = if ordinal == 8194 { 0.0 } else { ordinal as f32 };
            BinaryDocOp {
                action: BulkAction::Index,
                id: ordinal.to_string(),
                source: Some(json!({"ordinal": ordinal})),
                vectors: [("emb".into(), [x, 0.0].map(f32::to_le_bytes).concat())].into(),
            }
        })
        .collect();
    let bulk = engine.bulk_binary("docs", &ops, None, false).unwrap();
    assert!(!bulk.errors);
    drop(engine);

    let query = |limit| {
        json!({"size":10,"knn":{
            "field":"emb","vector":[0.0,0.0],"k":10,
            "filter":{"bool":{"filter":[{"range":{"ordinal":{"lte":limit}}}]}}
        }})
    };
    let hnsw = "vec0_knn_hnsw_filtered";
    let exact_ids: Vec<_> = (1..=10).map(|id| id.to_string()).collect();
    for (limit, mode) in [
        (4096, hnsw),
        (4097, "exact_one_shot_reader"),
        (8192, "exact_one_shot_reader"),
        (8193, hnsw),
    ] {
        let response = common::run(
            dir.path(),
            &["search", "docs", &query(limit).to_string(), "--oneshot"],
        );
        assert_eq!(response["_strategy"]["mode"], mode, "limit {limit}");
        assert_eq!(response["_strategy"]["approximate"], mode == hnsw);
        if mode == "exact_one_shot_reader" {
            assert_eq!(response["_strategy"]["candidates_evaluated"], limit);
            let hits = response["hits"]["hits"].as_array().unwrap();
            let ids: Vec<_> = hits
                .iter()
                .map(|hit| hit["_id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, exact_ids);
            for (rank, hit) in hits.iter().enumerate() {
                let expected_score = 1.0 / (rank + 2) as f64;
                assert!((hit["_score"].as_f64().unwrap() - expected_score).abs() < 1e-12);
            }
        }
    }

    let request = query(8192);
    let default = common::run(dir.path(), &["search", "docs", &request.to_string()]);
    assert_eq!(default["_strategy"]["mode"], hnsw);
    assert_eq!(default["_strategy"]["approximate"], true);
    with_data(&data, &[], |rpc| {
        for _ in 0..2 {
            let response = rpc(
                "tools/call",
                json!({"name":"search","arguments":{"index":"docs","query":request}}),
            );
            let result = &response["result"]["structuredContent"];
            assert_eq!(result["_strategy"], default["_strategy"], "{response}");
            assert_eq!(result["hits"], default["hits"], "{response}");
        }
    });
}

#[test]
fn default_denies_direct_writes_and_lists_only_reads() {
    session(&[], |rpc| {
        for name in ["create_index", "bulk", "undo", "optimize"] {
            let response = rpc("tools/call", json!({"name":name,"arguments":create()}));
            assert_eq!(response["error"]["code"], -32602, "{response}");
        }
        let list = rpc("tools/list", json!({}));
        let names: Vec<_> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "indices",
                "search",
                "identifier",
                "fetch",
                "get",
                "traverse",
                "reach",
                "witness"
            ]
        );
        let result = rpc("tools/call", json!({"name":"indices","arguments":{}}));
        assert_eq!(result["result"]["structuredContent"]["indices"], json!([]));
    });
}

#[test]
fn host_can_enable_writes() {
    session(&["--allow-writes"], |rpc| {
        let result = rpc(
            "tools/call",
            json!({"name":"create_index","arguments":create()}),
        );
        assert_eq!(result["result"]["isError"], false, "{result}");
        let result = rpc("tools/call", json!({"name":"indices","arguments":{}}));
        assert_eq!(
            result["result"]["structuredContent"]["indices"][0]["index"], "docs",
            "{result}"
        );
    });
}

#[test]
fn bad_flags_fail_before_opening_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    for flags in [
        vec!["--allow-write"],
        vec!["--allow-writes", "--allow-writes"],
        vec!["--oneshot"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_vecsearch"))
            .arg("--data-dir")
            .arg(&path)
            .arg("mcp")
            .args(flags)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!path.exists());
    }
}

#[test]
fn default_mcp_verifies_cli_citations_and_recovers_after_rejection() {
    let fixture = common::fixture();
    let dir = fixture.path();
    let cli = common::run(dir, &["search", "code", "{}"]);
    with_data(&dir.join("data"), &[], |rpc| {
        let exact = rpc(
            "tools/call",
            json!({"name":"identifier","arguments":{"index":"code","name":"needle"}}),
        );
        let answer = &exact["result"]["structuredContent"];
        assert_eq!(*answer, common::run(dir, &["identifier", "code", "needle"]));
        let files = &answer["files"];
        let bytes = rpc(
            "tools/call",
            json!({"name":"identifier","arguments":{"index":"code","name":"needle","max_bytes":1024}}),
        );
        assert_eq!(
            bytes["result"]["structuredContent"],
            common::run(
                dir,
                &["identifier", "code", "needle", "--max-bytes", "1024"]
            )
        );
        assert_eq!(
            bytes["result"]["structuredContent"]["verification"]["verified_files"],
            2
        );
        let first = rpc(
            "tools/call",
            json!({"name":"identifier","arguments":{"index":"code","name":"needle","limit":1}}),
        );
        let page = &first["result"]["structuredContent"];
        assert_eq!(
            *page,
            common::run(dir, &["identifier", "code", "needle", "--limit", "1"])
        );
        let verified = rpc(
            "tools/call",
            json!({"name":"fetch","arguments":{"index":"code","citations":page["files"]}}),
        );
        assert_eq!(
            page["verification"],
            verified["result"]["structuredContent"]
        );
        assert_eq!(
            verified["result"]["structuredContent"],
            json!({"verified_files":1,"verified_lines":1})
        );
        let last = rpc(
            "tools/call",
            json!({"name":"identifier","arguments":{"index":"code","name":"needle","cursor":page["coverage"]["next_cursor"]}}),
        );
        assert_eq!(
            last["result"]["structuredContent"]["coverage"]["has_more"],
            false
        );
        let citations = json!([files[1]["citation"], files[0]["citation"]]);
        let read = rpc(
            "tools/call",
            json!({"name":"fetch","arguments":{"index":"code","citations":citations}}),
        );
        assert_eq!(
            read["result"]["structuredContent"]["rows"][0]["body"],
            "fn needle() {}\n"
        );
        let found = rpc(
            "tools/call",
            json!({"name":"search","arguments":{"index":"code","query":{}}}),
        );
        let content = &found["result"]["structuredContent"];
        assert_eq!(content["citations"], cli["citations"]);
        assert_eq!(content["coverage"], cli["coverage"]);
        let query = json!({"query":{"match":{"body":"needle"}}});
        let compact = rpc(
            "tools/call",
            json!({"name":"search","arguments":{"index":"code","query":query}}),
        );
        let page = &compact["result"]["structuredContent"];
        assert_eq!(
            *page,
            common::run(dir, &["search", "code", &query.to_string()])
        );
        assert_eq!(compact["result"]["content"][0]["text"], page.to_string());
        let context = rpc(
            "tools/call",
            json!({"name":"fetch","arguments":{"index":"code","citations":page["citations"]}}),
        );
        assert_eq!(
            context["result"]["structuredContent"]["rows"][0]["citation"],
            cli["citations"][0]
        );
        let full = rpc(
            "tools/call",
            json!({"name":"search","arguments":{"index":"code","query":query,"full":true}}),
        );
        assert_eq!(
            full["result"]["structuredContent"]["citations"],
            cli["citations"]
        );
        let mut citations = cli["citations"].clone();
        citations[1]["byte_end"] = json!(1);
        let fetch = |citations: &Value| json!({"name":"fetch","arguments":{"index":"code","citations":citations}});
        let error = rpc("tools/call", fetch(&citations));
        assert_eq!(error["result"]["isError"], true);
        assert_eq!(error["result"]["structuredContent"]["status"], 409);
        assert!(error["result"]["structuredContent"].get("rows").is_none());
        let good = rpc("tools/call", fetch(&cli["citations"]));
        assert_eq!(
            good["result"]["structuredContent"],
            common::run(dir, &["fetch", "code", &cli["citations"].to_string()])
        );
        assert_eq!(
            rpc("tools/call", json!({"name":"ingest-code","arguments":{}}))["error"]["code"],
            -32602
        );
    });
}

#[test]
fn python_call_pages_match_cli_with_scope_inside_the_budget() {
    let fixture = common::fixture();
    let d = fixture.path();
    std::fs::write(
        d.join("src/calls.py"),
        "def needle(): pass\n".to_owned() + &"obj.needle() # needle()\n".repeat(3000),
    )
    .unwrap();
    common::git(d, &["add", "src"]);
    common::git(d, &["commit", "-qm", "calls"]);
    common::run(
        d,
        &[
            "ingest-code",
            "code",
            d.join("src").to_str().unwrap(),
            "--replace",
        ],
    );
    with_data(&d.join("data"), &[], |rpc| {
        let mut args = json!({"index":"code","name":"needle","kind":"call"});
        let mut total = 0;
        for _ in 0..3 {
            let response = rpc("tools/call", json!({"name":"identifier","arguments":args}));
            let page = &response["result"]["structuredContent"];
            assert!(page.to_string().len() < 65536);
            if total == 0 {
                assert_eq!(
                    *page,
                    common::run(d, &["identifier", "code", "needle", "--kind", "call"])
                );
                assert_eq!(page["coverage"]["has_more"], true);
            }
            total += page["verification"]["verified_lines"].as_u64().unwrap();
            if page["coverage"]["has_more"] == false {
                break;
            }
            args["cursor"] = page["coverage"]["next_cursor"].clone();
        }
        assert_eq!(total, 3000);
    });
}

fn graph_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let engine = vecsearch_core::Engine::open(dir.path().join("data")).unwrap();
    let mapping = vecsearch_dsl::CreateIndexRequest::parse_json(
        r#"{"mappings":{"properties":{"node_type":{"type":"keyword"}}}}"#,
    )
    .unwrap();
    engine.create_index("demo", &mapping).unwrap();
    let graph = json!({"node_type":"Function","edge_type":"CALLS",
        "nodes":[1,2,3,4,5,i64::MIN,i64::MAX],
        "edges":[[10,1,3],[11,1,2],[12,1,2],[13,2,4],[14,3,4],[15,4,1],[16,2,2],[17,i64::MIN,i64::MAX]]});
    engine.put_doc("demo", "graph", graph, None, false).unwrap();
    dir
}

fn witness() -> Value {
    json!({"version":"g2/1","node_type":"Function","edge_type":"CALLS","direction":"out",
        "source":1,"target":4,"work":1000000,"bytes":65536})
}

#[test]
fn graph_cli_mcp_scope_and_distances() {
    let dir = graph_fixture();
    let reach = json!({"version":"g1/1","node_type":"Function","edge_type":"CALLS",
        "direction":"out","anchors":[1,3,5,9],"max_depth":2,"limit":4});
    let out = common::run(dir.path(), &["reach", "demo", &reach.to_string()]);
    assert_eq!(out["rows"], json!([[1, 0], [3, 0], [5, 0], [2, 1]]));
    assert_eq!(out["missing_ids"], json!([9]));
    assert_eq!(out["total"], 5);
    assert_eq!(out["truncated"], true);
    assert_eq!(out["complete"], false);
    assert_eq!(out["_version"], 1);
    let t = common::run(
        dir.path(),
        &["traverse", "demo", &json!({"ids":[i64::MIN]}).to_string()],
    );
    assert_eq!(t["rows"], json!([[i64::MIN, 0], [i64::MAX, 1]]));
    with_data(&dir.path().join("data"), &[], |rpc| {
        let mut call = |name: &str, query: Value| {
            let r = rpc(
                "tools/call",
                json!({"name":name,"arguments":{"index":"demo","query":query}}),
            );
            r["result"]["structuredContent"].clone()
        };
        assert_eq!(call("reach", reach), out);
        assert_eq!(
            call("traverse", json!({"ids":[1],"depth":8}))["rows"],
            json!([[1, 0], [2, 1], [3, 1], [4, 2]])
        );
        let path = call("witness", witness())["path"].clone();
        assert!(
            [
                json!([[1, null], [2, 11], [4, 13]]),
                json!([[1, null], [2, 12], [4, 13]]),
                json!([[1, null], [3, 10], [4, 14]])
            ]
            .contains(&path),
            "{path}"
        );
        for (key, val, code) in [
            ("work", 1, "work_limit"),
            ("work", 16, "work_limit"),
            ("bytes", 128, "memory_limit"),
        ] {
            let mut w = witness();
            w[key] = json!(val);
            let r = call("witness", w);
            assert_eq!(r["error"]["type"], code, "{r}");
            assert!(r.get("path").is_none());
        }
        let mut w = witness();
        w["target"] = json!(5);
        assert_eq!(call("witness", w.clone())["path"], json!([]));
        w["source"] = json!(5);
        assert_eq!(call("witness", w.clone())["path"], json!([[5, null]]));
        w["source"] = json!(9);
        w["target"] = json!(9);
        let missing = call("witness", w);
        assert_eq!(missing["path"], json!([]));
        assert_eq!(missing["missing_ids"], json!([9]));
    });
}

#[test]
fn graph_validation_precedes_even_zero_hop_answers() {
    let dir = graph_fixture();
    let engine = vecsearch_core::Engine::open(dir.path().join("data")).unwrap();
    let check = |op, query| {
        vecsearch_core::graph::graph_query(&engine, "demo", op, query, &Default::default())
    };
    for q in [
        json!({"ids":[1,1]}),
        json!({"ids":[1],"extra":0}),
        json!({"ids":[1.0]}),
        json!({"ids":[1],"depth":9}),
        json!({"ids":[1],"limit":0}),
        json!({"ids":[1],"work":0}),
        json!({"ids":[1],"bytes":null}),
        json!([[1], 1, 1, 100, 65536]),
    ] {
        assert!(check("traverse", q).is_err());
    }
    for key in ["node_type", "edge_type", "direction", "version", "unknown"] {
        let mut w = witness();
        w[key] = json!("other");
        assert!(check("witness", w).is_err());
    }
    let cancelled = vecsearch_core::graph::Control::default();
    cancelled.cancel();
    assert!(matches!(
        vecsearch_core::graph::graph_query(&engine, "demo", "witness", witness(), &cancelled),
        Err(vecsearch_dsl::DslError::Cancelled)
    ));
    for edges in [
        json!([[1, 1, 9]]),
        json!([[1, 1, 1], [1, 1, 1]]),
        json!([[1, null, 1]]),
    ] {
        let doc = json!({"node_type":"Function","edge_type":"CALLS","nodes":[1],"edges":edges});
        engine.put_doc("demo", "graph", doc, None, false).unwrap();
        assert!(check("traverse", json!({"ids":[1],"depth":0})).is_err());
        let mut w = witness();
        w["target"] = json!(1);
        assert!(check("witness", w).is_err());
    }
}

#[test]
fn strict_requests_reject_duplicate_keys_before_dispatch() {
    let dir = graph_fixture();
    for (op, q) in [
        ("traverse", r#"{"ids":[1],"\u0069ds":[2]}"#),
        (
            "search",
            r#"{"query":{"term":{"node_type":"bad","node_type":"Function"}}}"#,
        ),
    ] {
        let out = common::cli(dir.path(), &[op, "demo", q]);
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("duplicate"),
            "{out:?}"
        );
    }
    for raw in [
        "{\"index\":{\"_id\":\"a\",\"_id\":\"b\"}}\n{}\n",
        "{\"index\":{\"_id\":\"a\"}}\n{\"x\":1,\"x\":2}\n",
    ] {
        assert!(vecsearch_dsl::parse_bulk_ndjson(raw, Some("demo")).is_err());
    }
    session(&[], |rpc| {
        for args in [
            json!({"index":"demo","query":{},"full":"false"}),
            json!({"index":"demo","query":{},"foo":0}),
        ] {
            assert_eq!(
                rpc("tools/call", json!({"name":"search","arguments":args}))["error"]["code"],
                -32602
            );
        }
    });
}

#[test]
fn compact_fetch_checks_the_whole_batch_and_preserves_order() {
    let fixture = common::fixture();
    let dir = fixture.path();
    let hits = common::run(
        dir,
        &["search", "code", r#"{"query":{"match":{"body":"needle"}}}"#],
    );
    let refs = &hits["citations"];
    let full = common::run(dir, &["fetch", "code", &refs.to_string()]);
    let mixed = json!([full["rows"][1]["citation"], refs[0]]);
    let compact = common::run(dir, &["fetch", "code", &mixed.to_string(), "--compact"]);
    assert_eq!(compact["coverage"], full["coverage"]);
    for i in 0..2 {
        assert_eq!(compact["rows"][i]["citation"], refs[1 - i]);
        assert_eq!(compact["rows"][i]["body"], full["rows"][1 - i]["body"]);
    }
    let back = json!([
        compact["rows"][1]["citation"],
        compact["rows"][0]["citation"]
    ]);
    assert_eq!(
        common::run(dir, &["fetch", "code", &back.to_string()]),
        full
    );
    assert!(
        !common::cli(
            dir,
            &["fetch", "code", "--compact", &back.to_string(), "--compact"]
        )
        .status
        .success()
    );
    let files = common::run(dir, &["identifier", "code", "needle"]);
    with_data(&dir.join("data"), &[], |rpc| {
        let mut call = |citations: &Value, flag: Value| {
            rpc(
                "tools/call",
                json!({"name":"fetch","arguments":{"index":"code","citations":citations,"compact":flag}}),
            )
        };
        for flag in [Value::Null, json!(1), json!("true")] {
            let reply = call(&mixed, flag);
            assert!(reply.get("error").is_some() || reply["result"]["isError"] == true);
        }
        let mut stale = mixed.clone();
        stale[1]["check"] = json!("changed");
        for bad in [
            stale,
            json!([refs[0], refs[0]]),
            json!([files["files"][0]["citation"]]),
            files["files"].clone(),
        ] {
            let reply = call(&bad, json!(true));
            assert_eq!(reply["result"]["isError"], true);
            assert!(!reply.to_string().contains("fn needle"));
        }
        let result = call(&mixed, json!(true));
        assert_eq!(result["result"]["structuredContent"], compact);
        assert_eq!(result["result"]["content"][0]["text"], compact.to_string());
        assert_eq!(
            call(refs, json!(false))["result"]["structuredContent"],
            full
        );
    });
}

#[test]
fn scoped_traversals_match_shared_graph_cases() {
    let fixtures: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/graph-fixtures.json"
    ))
    .unwrap();
    let dir = graph_fixture();
    let engine = vecsearch_core::Engine::open(dir.path().join("data")).unwrap();
    for graph in fixtures["graphs"].as_array().unwrap() {
        let edges = graph["edges"].as_array().unwrap();
        let doc = json!({"node_type":graph["node_type"], "edge_type":"CALLS",
                         "nodes":graph["nodes"], "edges":edges});
        engine.put_doc("demo", "graph", doc, None, false).unwrap();
        let run = |op, args| {
            vecsearch_core::graph::graph_query(&engine, "demo", op, args, &Default::default())
        };
        if edges
            .iter()
            .any(|edge| edge[1].is_null() || edge[2].is_null())
        {
            // Native BFS skips NULLs. Engine admission rejects the entire export.
            assert!(run("traverse", json!({"ids":[1],"depth":0})).is_err());
            continue;
        }
        for case in graph["cases"].as_array().unwrap() {
            let start = &case["start"];
            let depth = case["depth"].as_u64().unwrap_or(8);
            let t = run("traverse", json!({"ids":[start],"depth":depth})).unwrap();
            let r = run("reach", json!({"version":"g1/1","node_type":graph["node_type"],
                "edge_type":"CALLS","direction":"out","anchors":[start],"max_depth":depth,"limit":50})).unwrap();
            let eligible = graph["nodes"].as_array().unwrap().contains(start);
            for result in [t, r] {
                assert_eq!(result["complete"], eligible, "{case}");
                if eligible {
                    assert_eq!(result["rows"], case["expected"], "{case}");
                } else {
                    assert_eq!(result["rows"], json!([]));
                    assert_eq!(result["missing_ids"], json!([start]));
                }
            }
        }
    }
}

#[test]
fn graph_read_denials_preserve_document_and_file_state() {
    let dir = graph_fixture();
    let path = dir.path().join("denied.db");
    let before = common::run(dir.path(), &["get", "demo", "graph"]);
    let query = |text: &str| {
        json!({"work":1000000,"bytes":4096,"request":{
        "generation":1,"node_type":"Function","edge_type":"CALLS","cypher":text}})
    };
    let call = |q: &Value| json!({"name":"graph_read","arguments":{"index":"demo","query":q}});
    let attach = format!("ATTACH DATABASE '{}' AS extra", path.display());
    let mut unknown = query("MATCH (n:Function) RETURN n.id");
    unknown["unexpected"] = json!("restricted");
    let bad = [
        unknown,
        query("MATCH (n:Function) RETURN n.id; DELETE n"),
        query(&attach),
        query("MATCH (n:Function) DELETE n"),
        query("CALL readfile('restricted')"),
    ];
    let denied = |response: &Value| {
        assert!(response["error"]["category"].is_string(), "{response}");
        assert!(response.get("result").is_none());
        assert!(!response.to_string().contains("restricted"));
    };
    session(&[], |rpc| {
        assert_eq!(rpc("tools/call", call(&bad[0]))["error"]["code"], -32602)
    });
    let data = dir.path().join("data");
    for q in &bad {
        let out = common::cli(dir.path(), &["graph_read", "demo", &q.to_string()]);
        assert!(!out.status.success());
        denied(&serde_json::from_slice(&out.stdout).unwrap());
    }
    let mut tiny = bad[1].clone();
    tiny["bytes"] = json!(1);
    let out = common::cli(dir.path(), &["graph_read", "demo", &tiny.to_string()]);
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("output_limit"));
    with_data(&data, &["--graph-read"], |rpc| {
        for q in &bad {
            let response = rpc("tools/call", call(q));
            assert_eq!(response["result"]["isError"], true, "{response}");
            denied(&response["result"]["structuredContent"]);
        }
        assert_eq!(rpc("tools/call", call(&tiny))["error"]["code"], -32602);
        assert_eq!(
            rpc("tools/call", json!({"name":"bulk","arguments":{}}))["error"]["code"],
            -32602
        );
    });
    let duplicate = |value: &Value| {
        value
            .to_string()
            .replace(r#""work":1000000"#, r#""work":1,"\u0077ork":1000000"#)
    };
    let out = common::cli(dir.path(), &["graph_read", "demo", &duplicate(&bad[1])]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("duplicate"));
    with_encoder(&data, &["--graph-read"], duplicate, |rpc| {
        let response = rpc("tools/call", call(&bad[1]));
        assert_eq!(response["error"]["code"], -32600, "{response}");
    });
    assert_eq!(common::run(dir.path(), &["get", "demo", "graph"]), before);
    assert!(!path.exists());
}

#[test]
fn graph_read_transport_parity_and_recovery() {
    let dir = graph_fixture();
    let query = |mut request: Value| {
        request["generation"] = json!(1);
        request["node_type"] = json!("Function");
        request["edge_type"] = json!("CALLS");
        json!({"work":1000000,"bytes":4096,"request":request})
    };
    let fixed = query(json!({"tool":"find","args":{"id":1}}));
    let mut stale = fixed.clone();
    stale["request"]["generation"] = json!(2);
    let mut denied = fixed.clone();
    denied["request"]["edge_type"] = json!("restricted");
    let mut limit = query(
        json!({"cypher":"MATCH p=(a:Function)-[e:CALLS*4..4]->(b:Function) RETURN a.id,b.id,properties(rels(p),'eid')"}),
    );
    limit["bytes"] = json!(512);
    let mut repeated = limit.clone();
    repeated["request"]["cypher"] = json!("MATCH (a:Function) RETURN a.id LIMIT 1");
    let cases = [
        (
            query(json!({"tool":"query","args":{"op":"find","type":"Function"}})),
            "ambiguous_entity",
        ),
        (
            query(json!({"tool":"find","args":{"id":99}})),
            "empty_scope",
        ),
        (
            query(json!({"tool":"fetch","args":{"ref":99}})),
            "unavailable_evidence",
        ),
        (
            query(json!({"tool":"query","args":{"op":"find","id":1},"extra":true})),
            "invalid_request",
        ),
        (
            query(json!({"cypher":"MATCH (n:Function) RETURN n.id","args":{}})),
            "invalid_request",
        ),
        (stale, "stale_generation"),
        (denied, "denied"),
        (limit, "exhausted_allowance"),
    ];
    let pattern = query(
        json!({"cypher":"MATCH (n:Function) WHERE n.id=$id RETURN n.id AS k","params":{"id":1}}),
    );
    let path = query(json!({"tool":"query","args":{"op":"path","id":1,"to":4}}));
    let mut probes = vec![fixed.clone(), pattern, path, repeated];
    for (bad, _) in &cases {
        probes.push(bad.clone())
    }
    let cli: Vec<Value> = probes
        .iter()
        .map(|q| {
            let out = common::cli(dir.path(), &["graph_read", "demo", &q.to_string()]);
            assert!(out.stdout.len() <= q["bytes"].as_u64().unwrap() as usize);
            let value: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(out.status.success(), value.get("result").is_some());
            value
        })
        .collect();
    assert_eq!(cli[0]["result"]["evidence"]["id"], 1, "{cli:?}");
    assert_eq!(cli[1]["result"]["rows"], json!([[1]]));
    assert_eq!(cli[2]["result"]["evidence"]["route"][1]["dst"], 4);
    assert_eq!(cli[3]["result"]["rows"].as_array().unwrap().len(), 1);
    with_data(&dir.path().join("data"), &["--graph-read"], |rpc| {
        let mut call = |q: &Value| {
            let res = rpc(
                "tools/call",
                json!({"name":"graph_read","arguments":{"index":"demo","query":q}}),
            );
            assert!(
                serde_json::to_vec(&res).unwrap().len() < q["bytes"].as_u64().unwrap() as usize
            );
            res["result"]["structuredContent"].clone()
        };
        for (i, q) in probes.iter().enumerate() {
            let value = call(q);
            assert_eq!(value, cli[i], "{q}");
            if i >= 4 {
                let category = cases[i - 4].1;
                assert_eq!(value["error"]["category"], category, "{q} {value}");
                assert!(!value.to_string().contains("restricted"));
                if value["error"].get("action").is_some() {
                    let retry = if category == "exhausted_allowance" {
                        3
                    } else {
                        0
                    };
                    assert_eq!(probes[retry]["bytes"], q["bytes"]);
                    assert_eq!(probes[retry]["work"], q["work"]);
                    assert_eq!(call(&probes[retry]), cli[retry]);
                }
            }
        }
    });
}

fn evidence_fixture(coverage: &str, revision: &str, extra: bool, gap: bool) -> tempfile::TempDir {
    use sha2::{Digest, Sha256};
    let dir = graph_fixture();
    let engine = vecsearch_core::Engine::open(dir.path().join("data")).unwrap();
    let mut edges = vec![[10, 5, 6], [11, 6, 7]];
    if extra {
        edges.extend([[12, 5, 7], [13, 5, 7]])
    }
    let mut start = 0;
    let spans:Vec<_>=edges.iter().map(|[edge,a,b]|{
        let body=format!("{edge} {a} CALLS {b}\n");
        let end=start+body.len();
        let sha256=if *edge==12{"bad".to_string()}else{format!("{:x}",Sha256::digest(body.as_bytes()))};
        let span=json!({"edge":edge,"revision":revision,"start":start,"end":end,"body":body,"sha256":sha256});
        start=end;span
    }).collect();
    let graph = json!({"node_type":"Function","edge_type":"CALLS","nodes":[5,6,7,8,9],"edges":edges,
        "evidence":{"revision":revision,"coverage":coverage,"gap":gap,"spans":spans,
            "labels":[{"id":8,"name":"Sync","zone":"east"},{"id":9,"name":"Sync","zone":"west"}]}});
    engine.put_doc("demo", "graph", graph, None, false).unwrap();
    dir
}

fn evidence_query(tool: &str, args: Value) -> Value {
    json!({"work":1000000,"bytes":4096,"request":{"generation":2,"node_type":"Function","edge_type":"CALLS","tool":tool,"args":args}})
}

fn evidence_cli(dir: &tempfile::TempDir, q: &Value) -> Value {
    let out = common::cli(dir.path(), &["graph_read", "demo", &q.to_string()]);
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.success(), value.get("result").is_some());
    value
}

#[test]
fn graph_claim_holds_across_views_and_requires_its_own_citation() {
    let dir = evidence_fixture("partial", "r1", false, false);
    let discover = json!({"work":1000000,"bytes":4096,"request":{"tool":"describe","args":{}}});
    assert_eq!(evidence_cli(&dir, &discover)["result"]["generation"], 2);
    let verify = evidence_query("query", json!({"op":"verify","id":5,"to":7,"via":6}));
    let path = evidence_query("path", json!({"id":5,"to":7}));
    let mut expanded = path.clone();
    expanded["request"]["view"] = json!("expanded");
    expanded["request"]["context"] = json!(true);
    let existence = evidence_cli(&dir, &path);
    let detail = evidence_cli(&dir, &expanded);
    let claim = evidence_cli(&dir, &verify);
    assert_eq!(claim["result"]["evidence"]["verdict"], "unknown");
    assert_eq!(claim["result"]["time"], Value::Null);
    assert_ne!(claim["result"]["citation"], existence["result"]["citation"]);
    assert_eq!(
        existence["result"]["citation"],
        detail["result"]["citation"]
    );
    assert_eq!(existence["result"]["sources"][0]["start"], 0);
    assert_eq!(detail["result"]["sources"][0]["body"], "10 5 CALLS 6\n");
    assert_eq!(detail["result"]["context"]["edges"][0]["edge"], 10);
    let fetch = evidence_query("fetch", json!({"ref":existence["result"]["citation"]}));
    let fetched = evidence_cli(&dir, &fetch);
    assert_eq!(fetched["result"]["sources"], detail["result"]["sources"]);
    assert_eq!(fetched["result"]["checked"], true);
    let mut forged = fetch.clone();
    forged["request"]["args"]["ref"]["request"] = claim["result"]["request"].clone();
    assert_eq!(
        evidence_cli(&dir, &forged)["error"]["category"],
        "stale_generation"
    );
    let restored = evidence_fixture("partial", "r2", false, false);
    assert_eq!(
        evidence_cli(&restored, &fetch)["error"]["category"],
        "stale_generation"
    );
    let fresh = evidence_cli(&restored, &path);
    assert_ne!(fresh["result"]["citation"], existence["result"]["citation"]);
    let ambiguous = evidence_query("find", json!({"name":"Sync"}));
    let exact = evidence_query("find", json!({"name":"Sync","zone":"west"}));
    assert_eq!(
        evidence_cli(&dir, &ambiguous)["error"]["candidates"][1]["zone"],
        "west"
    );
    assert_eq!(evidence_cli(&dir, &exact)["result"]["evidence"]["id"], 9);
    let bad = evidence_query("find", json!({"idd":8}));
    assert_eq!(
        evidence_cli(&dir, &bad)["error"]["category"],
        "invalid_request"
    );
    let requests = [
        discover, path, verify, expanded, fetch, forged, ambiguous, exact, bad,
    ];
    let outputs: Vec<_> = requests.iter().map(|q| evidence_cli(&dir, q)).collect();
    with_data(&dir.path().join("data"), &["--graph-read"], |rpc| {
        for (q, want) in requests.iter().zip(outputs) {
            let r = rpc(
                "tools/call",
                json!({"name":"graph_read","arguments":{"index":"demo","query":q}}),
            );
            assert_eq!(r["result"]["structuredContent"], want, "{q}");
        }
    });
}

#[test]
fn graph_absence_requires_independent_coverage_and_a_valid_route() {
    let verify = evidence_query("verify", json!({"id":5,"to":7,"via":6}));
    for (coverage, extra, gap, want) in [
        ("complete", false, false, "true"),
        ("complete", false, true, "unknown"),
        ("unknown", true, false, "false"),
        ("complete", true, true, "false"),
    ] {
        let dir = evidence_fixture(coverage, "r1", extra, gap);
        let output = evidence_cli(&dir, &verify);
        let result = &output["result"];
        assert_eq!(result["evidence"]["verdict"], want);
        if want == "true" {
            assert_eq!(result["evidence"]["route"][1]["dst"], 7);
            assert_eq!(result["sources"].as_array().unwrap().len(), 2);
            let empty = evidence_query("verify", json!({"id":5,"to":8,"via":6}));
            assert_eq!(
                evidence_cli(&dir, &empty)["result"]["evidence"]["verdict"],
                "not_applicable"
            );
        }
        if want == "false" {
            assert_eq!(result["sources"][0]["edge"], 13);
            assert_eq!(result["evidence"]["bypass"][0]["edge"], 13);
        }
        let mut tiny = verify.clone();
        tiny["work"] = json!(500);
        let error = evidence_cli(&dir, &tiny);
        assert!(error.get("result").is_none());
        assert_eq!(error["error"]["category"], "exhausted_allowance");
    }
}

#[test]
fn graph_clips_optional_context_without_changing_the_claim() {
    let dir = graph_fixture();
    {
        let engine = vecsearch_core::Engine::open(dir.path().join("data")).unwrap();
        let edges: Vec<_> = (0..200).map(|i| [i, 1, 2]).collect();
        let graph = json!({"node_type":"Function","edge_type":"CALLS","nodes":[1,2],"edges":edges});
        engine.put_doc("demo", "graph", graph, None, false).unwrap();
    }
    let query = evidence_query("path", json!({"id":1,"to":2}));
    let direct = evidence_cli(&dir, &query);
    let mut context = query.clone();
    context["request"]["context"] = json!(true);
    let clipped = evidence_cli(&dir, &context);
    assert_eq!(clipped["result"]["clipped"], true, "{clipped}");
    assert_eq!(clipped["result"]["omitted"], json!(["context"]));
    assert_eq!(clipped["result"]["evidence"], direct["result"]["evidence"]);
    assert_eq!(clipped["result"]["citation"], direct["result"]["citation"]);
    assert_eq!(clipped["result"]["checked"], true);
    assert_eq!(clipped["result"]["citation"].get("checked"), None);
    let mut full = context.clone();
    full["bytes"] = json!(65536);
    let expanded = evidence_cli(&dir, &full);
    assert_eq!(
        expanded["result"]["context"]["edges"]
            .as_array()
            .unwrap()
            .len(),
        200
    );
    let mut tight = full.clone();
    tight["bytes"] = json!(serde_json::to_vec(&expanded).unwrap().len());
    assert_eq!(evidence_cli(&dir, &tight), clipped);
    with_data(&dir.path().join("data"), &["--graph-read"], |rpc| {
        let r = rpc(
            "tools/call",
            json!({"name":"graph_read","arguments":{"index":"demo","query":context}}),
        );
        assert_eq!(r["result"]["structuredContent"], clipped);
    });
}

#[test]
fn labels_without_spans_keep_routes_and_gaps_explain_empty_answers() {
    let dir = graph_fixture();
    let engine = vecsearch_core::Engine::open(dir.path().join("data")).unwrap();
    let mut graph = json!({"node_type":"Function","edge_type":"CALLS","nodes":[1,2,3],"edges":[[10,1,2],[11,2,3]],
        "evidence":{"revision":"r1","coverage":"complete","labels":[{"id":1,"name":"a","zone":"z"}]}});
    engine
        .put_doc("demo", "graph", graph.clone(), None, false)
        .unwrap();
    let path = evidence_query("path", json!({"id":1,"to":3}));
    let found = &evidence_cli(&dir, &path)["result"];
    assert_eq!(found["evidence"]["route"][1]["dst"], 3, "{found}");
    assert_eq!(found["gap"], true);
    let verify = evidence_query("verify", json!({"id":1,"to":3,"via":2}));
    let claim = &evidence_cli(&dir, &verify)["result"];
    assert_eq!(claim["evidence"]["verdict"], "unknown");

    // One rejected record hides both edges, so absence proves nothing.
    graph["evidence"]["spans"] =
        json!([{"edge":10,"revision":"r1","start":0,"end":1,"body":"x","sha256":"bad"}]);
    engine.put_doc("demo", "graph", graph, None, false).unwrap();
    for (tool, args) in [
        ("path", json!({"id":1,"to":3})),
        ("neighbors", json!({"id":1})),
        ("impact", json!({"id":3})),
    ] {
        let mut q = evidence_query(tool, args);
        q["request"]["generation"] = json!(3);
        let result = &evidence_cli(&dir, &q)["result"];
        assert_eq!(result["reason"], "insufficient_coverage", "{result}");
    }
}

#[test]
fn broken_stored_graphs_do_not_blame_the_request() {
    for (nodes, edges) in [
        (json!([1, 2]), json!([[10, 1, 99]])),
        (json!([1, 2]), json!([[10, 1, 2], [10, 2, 1]])),
        (json!([1, 1]), json!([])),
        (json!("bad"), json!([])),
    ] {
        let dir = graph_fixture();
        let engine = vecsearch_core::Engine::open(dir.path().join("data")).unwrap();
        let graph = json!({"node_type":"Function","edge_type":"CALLS","nodes":nodes,"edges":edges});
        engine.put_doc("demo", "graph", graph, None, false).unwrap();
        let error = evidence_cli(&dir, &evidence_query("find", json!({"id":1})));
        assert_eq!(
            error["error"]["category"], "unavailable_evidence",
            "{edges}"
        );
        assert!(error["error"].get("action").is_none());
    }
}

#[cfg(feature = "immutable-flat")]
#[test]
fn immutable_mode_limits_tools_and_refuses_wrong_generation() {
    use vecsearch_core::immutable_flat::{Generation, Row, Store, canonical_rows_sha256};

    let dir = tempfile::tempdir().unwrap();
    let authority = dir.path().join("authority.db");
    let images = dir.path().join("images");
    std::fs::create_dir(&images).unwrap();
    let rows = vec![Row {
        rowid: -1,
        vector: vec![3.0],
    }];
    let generation = Generation {
        scope: "mcp-test".into(),
        serial: 1,
        cutoff: 1,
        source_sha256: "a".repeat(64),
        model: "f32".into(),
        dimension: 1,
        rows_sha256: canonical_rows_sha256(&rows, 1).unwrap(),
    };
    Store::new(&authority, &images)
        .unwrap()
        .publish(generation.clone(), &rows, None, false)
        .unwrap();

    session(&[], |rpc| {
        let response = rpc(
            "tools/call",
            json!({"name":"immutable_search","arguments":{"generation":generation,"vector":[3]}}),
        );
        assert_eq!(response["error"]["code"], -32602);
    });
    with_data(
        &dir.path().join("unused-engine-directory"),
        &[
            "--immutable-flat",
            authority.to_str().unwrap(),
            images.to_str().unwrap(),
        ],
        |rpc| {
            let response = rpc("tools/list", json!({}));
            let tools = response["result"]["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0]["name"], "immutable_search");
            assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
            for name in ["search", "bulk", "immutable_publish"] {
                let response = rpc("tools/call", json!({"name":name,"arguments":{}}));
                assert_eq!(response["error"]["code"], -32602);
            }
            let response = rpc(
                "tools/call",
                json!({"name":"immutable_search","arguments":{
                    "generation":generation,"vector":[3],"authority":"override.db"
                }}),
            );
            assert_eq!(response["error"]["code"], -32602);
            let response = rpc(
                "tools/call",
                json!({"name":"immutable_search","arguments":{
                    "generation":generation,"vector":[3],"rowids":[-1]
                }}),
            );
            assert_eq!(
                response["result"]["structuredContent"]["hits"][0]["rowid"],
                -1
            );
            let mut stale = generation.clone();
            stale.serial = 2;
            let response = rpc(
                "tools/call",
                json!({"name":"immutable_search","arguments":{
                    "generation":stale,"vector":[3]
                }}),
            );
            assert_eq!(response["result"]["isError"], true);
            assert_eq!(
                response["result"]["structuredContent"]["error"]["code"],
                "generation_refused"
            );
        },
    );
    assert!(!dir.path().join("unused-engine-directory").exists());
}
