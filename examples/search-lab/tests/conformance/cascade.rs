use super::*;
use rusqlite::params;
use sqlite_vec_search_lab::receipt::{Presets, Query, calibrate_rerank_gate, run_receipt_replay};
use std::io::{self, Read};
use std::os::fd::FromRawFd;

const WORKER_MODE: &str = "SQLITE_VEC_CONFORMANCE_WORKER_MODE";
const WORKER_PATH: &str = "SQLITE_VEC_CONFORMANCE_WORKER_PATH";

fn worker_config(fixture: &Fixture, mode: &str, parameter: &Path) {
    // The test runner writes its own protocol to stdout. Keep it separate from
    // the reranker protocol on fd 3 while executing the same test binary.
    let script = format!(
        "export {WORKER_MODE}=\"$1\" {WORKER_PATH}=\"$2\"; shift 2; exec \"$1\" --exact cascade::worker --nocapture 3>&1 >/dev/null"
    );
    let command = json!([
        "/bin/sh",
        "-c",
        script,
        "cascade-worker",
        mode,
        parameter,
        std::env::current_exe().unwrap()
    ]);
    fixture.configure(|cfg| {
        let demo = &mut cfg["corpora"]["demo"];
        demo["cascade"] =
            json!({"title_column":"title","command":command,"persistent":mode!="once"});
        if mode != "receipt" {
            let mut empty = demo.clone();
            empty["tenant"] = json!("missing");
            cfg["corpora"]["empty"] = empty;
        }
    });
}

#[test]
fn worker() {
    let Ok(mode) = std::env::var(WORKER_MODE) else {
        return;
    };
    let path = PathBuf::from(std::env::var_os(WORKER_PATH).unwrap());
    // SAFETY: worker_config passes the response pipe as owned descriptor 3.
    let mut output = unsafe { fs::File::from_raw_fd(3) };
    if mode == "persistent" {
        let mut starts = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path.clone())
            .unwrap();
        writeln!(starts, "{}", std::process::id()).unwrap();
    }
    if mode == "once" {
        score_once(&mut output, &path);
        return;
    }
    for line in io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let query = request["query"].as_str().unwrap();
        match query {
            "quit" => std::process::exit(1),
            "malformed" => {
                writeln!(output, "bad response").unwrap();
                continue;
            }
            _ => {}
        }
        let candidates = request["candidates"].as_array().unwrap();
        let size = candidates.len().min(15);
        let scores: Vec<_> = candidates
            .iter()
            .take(size)
            .enumerate()
            .map(|(i, row)| {
                let score = match mode.as_str() {
                    "persistent" => 1,
                    "receipt" if query.contains("flip") => i,
                    "receipt" => size - i,
                    _ => panic!("invalid worker mode: {mode}"),
                };
                json!({"id":row["id"],"score":score})
            })
            .collect();
        writeln!(output, "{}", json!(scores)).unwrap();
    }
}

fn score_once(output: &mut impl Write, database: &Path) {
    let mut bytes = Vec::new();
    io::stdin().read_to_end(&mut bytes).unwrap();
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    let query = request["query"].as_str().unwrap();
    match query {
        "exit" => std::process::exit(1),
        "oversize" => {
            writeln!(output, "{}", "x".repeat(4097)).unwrap();
            return;
        }
        _ => {}
    }
    let db = Connection::open(database).unwrap();
    db.busy_timeout(std::time::Duration::ZERO).unwrap();
    db.execute_batch("begin exclusive; rollback").unwrap();
    let candidates = request["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 25);
    assert!(candidates.iter().all(|row| row["title"] == "fixture title"
        && ![6, 7, 8, 9].contains(&row["id"].as_i64().unwrap())
        && row.get("source_id").is_none()));
    let mut selected: Vec<_> = candidates[10..]
        .iter()
        .map(|r| json!({"id":r["id"],"score":r["id"]}))
        .collect();
    if query == "foreign" {
        selected[0]["id"] = json!(6);
    }
    if query == "duplicate" {
        selected[0]["id"] = selected[1]["id"].clone();
    }
    writeln!(output, "{}", json!(selected)).unwrap();
}

fn cascade_fixture(mode: &str) -> Fixture {
    let fixture = Fixture::new();
    let mut db = fixture.db();
    let tx = db.transaction().unwrap();
    tx.execute_batch(
        "alter table documents add column title text; update documents set title='fixture title'",
    )
    .unwrap();
    for id in 11..38 {
        tx.execute("insert into documents values (?,?,'ours',0,null,null,?,'deploy fixture',0,1,'fixture title')",
                   params![id,id.to_string(),id.to_string()]).unwrap();
        tx.execute(
            "insert into lexical(rowid,body) values (?,'deploy fixture')",
            [id],
        )
        .unwrap();
        tx.execute(
            "insert into vectors(rowid,embedding) values (?,'[1,0]')",
            [id],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let parameter = fixture.directory.path().join(if mode == "once" {
        "fixture.db"
    } else {
        "starts"
    });
    worker_config(&fixture, mode, &parameter);
    fixture
}

fn search(query: &str) -> Value {
    request(
        "search",
        json!({"text":"deploy","vector":[1,0],"candidates":25,"limit":15,
                           "preset":"cascade15","rerank_query":query}),
    )
}

#[test]
fn public_cascade_checks_scope_snapshot_errors_and_cli_mcp_parity() {
    let fixture = cascade_fixture("once");
    let mut cli = fixture.cli();
    assert_eq!(
        cli.call(request("describe", json!({})))["search_presets"],
        json!(["rrf", "cascade15"])
    );
    let mut rrf = request(
        "search",
        json!({"text":"deploy","vector":[1,0],"candidates":25,"limit":25}),
    );
    let baseline = cli.call(rrf.clone());
    rrf["args"]["preset"] = json!("rrf");
    assert_eq!(clean(baseline.clone()), clean(cli.call(rrf)));
    let successful = cli.call(search("how to deploy"));
    assert_eq!(successful["ok"], true, "{successful}");
    assert_eq!(successful["shortlist_count"], 25);
    assert_eq!(successful["reranked_count"], 15);
    assert_eq!(successful["candidate_union"], baseline["candidate_union"]);
    let mut expected = baseline["rows"].as_array().unwrap()[10..].to_vec();
    expected.sort_by_key(|row| std::cmp::Reverse(row["id"].as_i64().unwrap()));
    for (actual, old) in successful["rows"].as_array().unwrap().iter().zip(expected) {
        assert_eq!(actual["id"], old["id"]);
        assert_eq!(actual["score"].as_f64(), old["id"].as_f64());
        assert_eq!(actual["rrf_score"], old["score"]);
    }
    assert_eq!(successful["truncated"], true);
    assert_eq!(successful["complete"], false);
    let mut empty = search("not used");
    empty["corpus"] = json!("empty");
    let empty = cli.call(empty);
    assert_eq!(empty["ok"], true);
    assert_eq!(empty["returned"], 0);
    assert_eq!(empty["complete"], true);
    for (key, value, code) in [
        ("candidates", json!(24), "invalid_input"),
        ("limit", json!(16), "invalid_input"),
        ("mode", json!("dense"), "invalid_input"),
        ("rerank_query", json!(" "), "invalid_input"),
        ("rerank_query", json!("exit"), "reranker_failed"),
        ("rerank_query", json!("oversize"), "reranker_response"),
        ("rerank_query", json!("foreign"), "reranker_response"),
        ("rerank_query", json!("duplicate"), "reranker_response"),
    ] {
        let mut req = search("how to deploy");
        req["args"][key] = value;
        assert_eq!(cli.call(req)["error"]["code"], code);
    }
    assert_eq!(
        clean(cli.call(search("how to deploy"))),
        clean(successful.clone())
    );
    cli.finish(1);

    let mut mcp = fixture.mcp();
    let tools = mcp.rpc(2, "tools/list", json!({}));
    let schema = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "search")
        .unwrap();
    assert_eq!(
        schema["inputSchema"]["properties"]["args"]["properties"]["preset"]["enum"],
        json!(["rrf", "cascade15"])
    );
    let result = mcp.tool(3, search("how to deploy"));
    assert_ne!(result["isError"], true);
    assert_eq!(
        clean(result["structuredContent"].clone()),
        clean(successful)
    );
    let result = mcp.tool(4, search("foreign"));
    assert_eq!(result["isError"], true);
    assert_eq!(
        result["structuredContent"]["error"]["code"],
        "reranker_response"
    );
    fixture.configure(|cfg| {
        cfg["corpora"]["demo"]
            .as_object_mut()
            .unwrap()
            .shift_remove("cascade");
    });
    let output = batch(
        command(&fixture.config, "cli"),
        records(&[search("how to deploy")]),
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty());
    assert_eq!(replies(&output)[0]["error"]["code"], "preset_unavailable");
}

#[test]
fn persistent_cascade_reuses_and_reaps_helpers() {
    let fixture = cascade_fixture("persistent");
    let path = fixture.directory.path().join("starts");
    let pids = || {
        fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let reaped = |pid: &str| {
        !Command::new("/bin/kill")
            .args(["-0", pid])
            .output()
            .unwrap()
            .status
            .success()
    };
    let mut cli = fixture.cli();
    let mut empty = search("deploy");
    empty["corpus"] = json!("empty");
    assert_eq!(cli.call(empty)["returned"], 0);
    assert!(!path.exists());
    let first = cli.call(search("deploy"));
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(clean(cli.call(search("deploy"))), clean(first.clone()));
    assert_eq!(pids().len(), 1);
    for (query, code) in [
        ("quit", "reranker_failed"),
        ("malformed", "reranker_response"),
    ] {
        let old = pids().pop().unwrap();
        assert_eq!(cli.call(search(query))["error"]["code"], code);
        assert!(reaped(&old));
        assert_eq!(clean(cli.call(search("deploy"))), clean(first.clone()));
    }
    assert_eq!(pids().len(), 3);
    cli.finish(1);
    assert!(pids().iter().all(|pid| reaped(pid)));
}

#[test]
fn receipt_replay_exercises_repair_rerank_calibration_and_reader_hook() {
    use super::revision::{APPROVED, OLD, QUERY, RevisionIndex};
    let index = RevisionIndex::new();
    let fixture = &index.fixture;
    fixture
        .db()
        .execute_batch(
            "alter table documents add column title text; update documents set title='doc title'",
        )
        .unwrap();
    worker_config(fixture, "receipt", &fixture.config);
    let input = json!([
        {"id":"q1_repair","text":QUERY,"rerank_query":"keep order","vector":[0,0],
         "revision_intent":"current","question":"What is the native build command?"},
        {"id":"q2_noop_flip","text":"unrelated query","rerank_query":"flip order","vector":[0,0],
         "revision_intent":"current","question":"Unrelated question?"}
    ]);
    let queries: Vec<Query> = serde_json::from_value(input.clone()).unwrap();
    let mut reader = |question: &str, packet: &str| {
        let answer = if packet.contains(APPROVED) {
            APPROVED
        } else {
            OLD
        };
        let usage = json!({"prompt_tokens":packet.split_whitespace().count()+question.split_whitespace().count(),
                          "completion_tokens":3});
        Ok((answer.to_owned(), usage))
    };
    let report = run_receipt_replay(
        Path::new(BINARY),
        &fixture.config,
        "demo",
        &queries,
        Presets {
            cascade: true,
            repair: true,
        },
        1,
        Some(&mut reader),
    )
    .unwrap();
    assert_eq!(
        report["presets_run"],
        json!({"rrf":true,"cascade15":true,"revision_repair":true})
    );
    assert!(
        report["summary"]["boot"]["adapter_startup_ms"]
            .as_f64()
            .unwrap()
            > 0.0
    );
    assert!(
        report["summary"]["boot"]["reranker_cold_ms"]
            .as_f64()
            .unwrap()
            >= 0.0
    );
    assert_eq!(report["cold_receipts"].as_array().unwrap().len(), 1);
    assert_eq!(report["cold_receipts"][0]["boot_kind"], "cold");
    let report_rows = report["warm_receipts"].as_array().unwrap();
    assert_eq!(report_rows.len(), 2);
    let (r1, r2) = (&report_rows[0], &report_rows[1]);
    for r in report_rows {
        assert_eq!(r["boot_kind"], "warm");
        for key in [
            "retrieval_ms",
            "packing_ms",
            "reranking_ms",
            "generation_ms",
        ] {
            assert!(r["timings_ms"][key].as_f64().unwrap() >= 0.0);
        }
    }
    for key in [
        "vector_returned",
        "candidate_union",
        "shortlist_count",
        "reranked_count",
    ] {
        assert!(r1["candidates"][key].as_u64().unwrap() >= 4);
    }
    assert_eq!(r1["candidates"]["edge_hit_count"], 6);
    assert_eq!(r1["candidates"]["packed_spans"], 4);
    assert!(r1["rrf"]["top1"].is_number() && r1["rrf"]["margin_1_2"].is_number());
    assert_eq!(r1["minilm"]["agrees_top1"], true);
    assert_eq!(r2["minilm"]["agrees_top1"], false);
    assert_eq!(r1["evidence"]["action"], "replaced");
    assert_eq!(r1["evidence"]["supplemental_fetch"], true);
    assert!(r1["evidence"]["bytes_hashed"].as_u64().unwrap() > 0);
    assert!(r1["evidence"]["packet_encodes"].as_u64().unwrap() >= 1);
    assert_eq!(r2["evidence"]["action"], "unchanged");
    assert_eq!(r2["evidence"]["supplemental_fetch"], false);
    assert_eq!(report["summary"]["supplemental_fetches"], 1);
    assert!(r1["tokens"]["packet_tokens"].as_u64().unwrap() <= 128);
    assert!(r1["tokens"]["prompt_tokens"].as_u64().unwrap() > 0);
    assert_eq!(r1["tokens"]["completion_tokens"], 3);
    assert_eq!(r1["answer"], APPROVED);
    assert_eq!(r2["answer"], OLD);
    let cal = report["summary"]["calibration"].as_array().unwrap();
    assert!(
        cal.len() >= 2
            && cal
                .iter()
                .all(|row| row["rrf_margin_threshold"].is_number() && row["skip_rate"].is_number())
    );

    let queries_path = fixture.directory.path().join("queries.json");
    fs::write(&queries_path, input.to_string()).unwrap();
    let args = [
        "--config",
        fixture.config.to_str().unwrap(),
        "--queries",
        queries_path.to_str().unwrap(),
        "--cascade",
        "--revision-repair",
    ];
    let output_path = fixture.directory.path().join("report.json");
    let output = Command::new(env!("CARGO_BIN_EXE_search-lab-receipt"))
        .args(args)
        .arg("--output")
        .arg(&output_path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    let disk: Value = serde_json::from_slice(&fs::read(output_path).unwrap()).unwrap();
    assert_eq!(disk["warm_receipts"][0]["evidence"], r1["evidence"]);
    assert!(disk["warm_receipts"][0]["tokens"]["prompt_tokens"].is_null());
}

#[test]
fn calibrated_thresholds_preserve_monotonic_tradeoff() {
    let receipts = [
        json!({"rrf":{"margin_1_2":0.010},"minilm":{"agrees_top1":true,"top4_overlap":4,"top_ids":[1,2,3,4]},
            "timings_ms":{"retrieval_ms":0.3,"reranking_ms":12.0}}),
        json!({"rrf":{"margin_1_2":0.001},"minilm":{"agrees_top1":false,"top4_overlap":2,"top_ids":[5,2,3,6]},
            "timings_ms":{"retrieval_ms":0.3,"reranking_ms":12.0}}),
    ];
    let table = calibrate_rerank_gate(&receipts, Some(&[0.0, 0.005, 0.020]));
    assert_eq!(table[0]["skipped_count"], 2);
    assert_eq!(table[0]["top1_agreement_rate"], 0.5);
    assert_eq!(table[0]["estimated_warm_p95_ms"], 0.3);
    assert_eq!(table[1]["skipped_count"], 1);
    assert_eq!(table[1]["rerank_calls"], 1);
    assert_eq!(table[1]["top1_agreement_rate"], 1.0);
    assert_eq!(table[1]["avg_top4_recall_vs_minilm"], 1.0);
    assert_eq!(table[2]["skipped_count"], 0);
    assert_eq!(table[2]["rerank_calls"], 2);
    assert_eq!(table[2]["top1_agreement_rate"], 1.0);
}
