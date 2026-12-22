mod common;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn session(flags: &[&str], check: impl FnOnce(&mut dyn FnMut(&str, Value) -> Value)) {
    let dir = tempfile::tempdir().unwrap();
    with_data(dir.path(), flags, check);
}

fn with_data(
    dir: &std::path::Path,
    flags: &[&str],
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
        writeln!(input, "{msg}").unwrap();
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
        assert_eq!(names, ["indices", "search", "identifier", "fetch", "get"]);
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
