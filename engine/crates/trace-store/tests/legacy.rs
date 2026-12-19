//! Frozen outputs from the retired Python v1 implementation. Includes a store
//! generated before the first append and hashes of the exact standalone HTML.
use rusqlite::{Connection, types::ValueRef};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::Path, process::Command};

fn rows(db: &Path) -> Value {
    let conn = Connection::open(db).unwrap();
    let mut tables = vec![];
    for sql in [
        "SELECT * FROM checkpoint",
        "SELECT * FROM events ORDER BY run,seq",
    ] {
        let mut stmt = conn.prepare(sql).unwrap();
        let mut cursor = stmt.query([]).unwrap();
        let mut table = vec![];
        while let Some(row) = cursor.next().unwrap() {
            let values: Vec<Value> = (0..row.as_ref().column_count())
                .map(|i| match row.get_ref(i).unwrap() {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => json!(n),
                    ValueRef::Text(s) => json!(std::str::from_utf8(s).unwrap()),
                    _ => panic!("unexpected column type"),
                })
                .collect();
            table.push(values);
        }
        tables.push(table);
    }
    json!(tables)
}

#[test]
fn replay_v1() {
    let cases: Value = serde_json::from_str(include_str!("legacy.json")).unwrap();
    for (name, case) in cases.as_object().unwrap() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let db = root.path().join("db");
        let mut expected = Value::Null;
        let mut previous = false;
        for step in case["steps"].as_array().unwrap() {
            let args: Vec<_> = step["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap())
                .collect();
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_trace-store"));
            cmd.env("PATH", "")
                .args(&args)
                .arg("--db")
                .arg(&db)
                .arg("--scope")
                .arg(case["scope"].as_str().unwrap());
            if let Some(input) = step["input"].as_str() {
                fs::write(&source, input).unwrap();
                cmd.arg(&source);
                if name == "round_trip" && !previous && db.exists() {
                    let legacy = root.path().join("legacy");
                    Connection::open(&legacy)
                        .unwrap()
                        .execute_batch(include_str!("legacy.sql"))
                        .unwrap();
                    assert_eq!(rows(&legacy), expected);
                    fs::copy(legacy, &db).unwrap();
                    previous = true;
                }
            }
            let out = cmd.output().unwrap();
            assert_eq!(json!(out.status.code()), step["code"], "{name} {args:?}");
            if let Some(digest) = step["html_sha256"].as_str() {
                assert_eq!(format!("{:x}", Sha256::digest(out.stdout)), digest);
            } else {
                let result: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(result, step["result"], "{name} {args:?}");
                if args == ["report"] && step["code"] == 0 {
                    let single = Command::new(env!("CARGO_BIN_EXE_trace-report"))
                        .env("PATH", "")
                        .arg(&source)
                        .arg("--scope")
                        .arg(case["scope"].as_str().unwrap())
                        .output()
                        .unwrap();
                    assert!(single.status.success());
                    assert_eq!(
                        serde_json::from_slice::<Value>(&single.stdout).unwrap(),
                        result
                    );
                }
            }
            if step["rows"].is_array() {
                expected = step["rows"].clone()
            }
            if args == ["ingest"] {
                assert_eq!(rows(&db), expected)
            }
        }
    }
}
