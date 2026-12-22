use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn session(flags: &[&str], check: impl FnOnce(&mut dyn FnMut(&str, Value) -> Value)) {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_vecsearch"))
        .arg("--data-dir")
        .arg(dir.path())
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
        assert_eq!(names, ["indices", "search", "get"]);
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
