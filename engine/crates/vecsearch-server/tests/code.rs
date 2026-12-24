mod common;
use common::*;
use serde_json::json;

#[test]
fn citations_pin_indexed_bytes_and_expire_on_refresh() {
    let fixture = fixture();
    let dir = fixture.path();
    let folder = dir.join("src");
    let folder = folder.to_str().unwrap();
    let query = r#"{"query":{"match":{"body":"needle"}}}"#;
    let search = run(dir, &["search", "code", query]);
    assert_eq!(search["coverage"]["complete"], true);
    let citations = &search["citations"];
    assert_eq!(citations.as_array().unwrap().len(), 2);
    assert_eq!(search["hits"]["hits"][0]["path"], "src/a.rs");
    assert_eq!(citations[0]["id"], "src/a.rs:0");
    let raw = citations.to_string();
    std::fs::write(dir.join("src/a.rs"), "fn replaced() {}").unwrap();
    let fetched = run(dir, &["fetch", "code", &raw]);
    assert_eq!(fetched["rows"][0]["body"], "fn needle() {} // é\n");
    assert_eq!(fetched["coverage"]["complete"], true);
    assert!(!cli(dir, &["ingest-code", "code", folder]).status.success());
    std::fs::remove_file(dir.join("src/b.rs")).unwrap();
    git(dir, &["commit", "-qam", "changed"]);
    run(dir, &["ingest-code", "code", folder, "--replace"]);
    let stale = cli(dir, &["fetch", "code", &raw]);
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("stale"));
    assert!(stale.stdout.is_empty());
    let removed = run(dir, &["fetch", "code", &json!([citations[1]]).to_string()]);
    assert_eq!(
        removed["coverage"]["missing_ids"],
        json!([citations[1]["id"]])
    );
    assert_eq!(removed["coverage"]["complete"], false);
    assert_eq!(
        removed,
        run(
            dir,
            &[
                "fetch",
                "code",
                "--compact",
                &json!([citations[1]]).to_string()
            ]
        )
    );
    let stale = cli(dir, &["fetch", "code", &raw, "--compact"]);
    assert!(!stale.status.success() && stale.stdout.is_empty());
    assert_eq!(
        run(dir, &["search", "code", query])["hits"]["total"]["value"],
        0
    );
}

#[test]
fn checked_spans_preserve_utf8_crlf_and_request_order() {
    let fixture = fixture();
    let dir = fixture.path();
    let source = format!("{}é\r\nsecond line\n{}", "x".repeat(4095), "λ".repeat(2100));
    std::fs::write(dir.join("src/a.rs"), &source).unwrap();
    git(dir, &["commit", "-qam", "long lines"]);
    let receipt = run(
        dir,
        &[
            "ingest-code",
            "code",
            dir.join("src").to_str().unwrap(),
            "--replace",
        ],
    );
    let search = run(
        dir,
        &[
            "search",
            "code",
            r#"{"query":{"term":{"path":"src/a.rs"}}}"#,
        ],
    );
    let mut spans = search["citations"].as_array().unwrap().clone();
    spans.sort_by_key(|s| s["byte_start"].as_u64().unwrap());
    assert!(spans.len() > 2);
    spans.reverse();
    let fetched = run(dir, &["fetch", "code", &json!(spans).to_string()]);
    let rows = fetched["rows"].as_array().unwrap();
    assert_eq!(rows.len(), spans.len());
    let mut end = source.len();
    for (row, span) in rows.iter().zip(&spans) {
        assert_eq!(row["citation"], *span);
        let start = span["byte_start"].as_u64().unwrap() as usize;
        assert_eq!(span["byte_end"], end);
        assert_eq!(row["body"], source[start..end]);
        assert_eq!(
            span["line_start"],
            source[..start].matches('\n').count() + 1
        );
        assert_eq!(span["line_end"], source[..end].lines().count());
        end = start;
    }
    assert_eq!(end, 0);
    run(
        dir,
        &[
            "undo",
            "code",
            receipt["request_id"].as_str().unwrap(),
            "--execute",
        ],
    );
    assert_eq!(
        run(dir, &["search", "code", "{}"])["hits"]["total"]["value"],
        2
    );
}

#[test]
fn search_pages_and_input_validation() {
    let fixture = fixture();
    let dir = fixture.path();
    let page = run(dir, &["search", "code", r#"{"size":1}"#]);
    assert_eq!(page["coverage"]["truncated"], true);
    assert_eq!(page["coverage"]["complete"], false);
    let span = &page["citations"][0];
    for bad in [json!([]), json!([span, span]), json!(vec![span; 65])] {
        assert!(
            !cli(dir, &["fetch", "code", &bad.to_string()])
                .status
                .success()
        );
    }
    for field in ["index", "revision", "path", "file_sha256", "span_sha256"] {
        let mut forged = span.clone();
        forged[field] = json!("changed");
        assert!(
            !cli(dir, &["fetch", "code", &json!([forged]).to_string()])
                .status
                .success()
        );
    }
    let projected = run(dir, &["search", "code", r#"{"_source":false}"#]);
    assert_eq!(projected["citations"], json!([]));
    let empty = run(
        dir,
        &["search", "code", r#"{"query":{"match":{"body":"absent"}}}"#],
    );
    assert_eq!(empty["coverage"]["complete"], true);
    assert_eq!(empty["coverage"]["returned"], 0);
}

#[test]
fn fts_page_at_candidate_limit_reports_more_rows() {
    let fixture = fixture();
    let dir = fixture.path();
    let folder = dir.join("src");
    for i in 0..100 {
        std::fs::write(folder.join(format!("item{i}.rs")), "needle\n").unwrap();
    }
    git(dir, &["add", "src"]);
    git(dir, &["commit", "-qm", "candidate boundary"]);
    run(
        dir,
        &["ingest-code", "code", folder.to_str().unwrap(), "--replace"],
    );
    let page = run(
        dir,
        &[
            "search",
            "code",
            r#"{"query":{"match":{"body":"needle"}},"size":100}"#,
        ],
    );
    assert_eq!(page["coverage"]["returned"], 100);
    assert_eq!(page["coverage"]["complete"], false);
    assert_eq!(page["coverage"]["truncated"], true);
    assert_eq!(page["hits"]["total"]["relation"], "gte");
    assert_eq!(page["coverage"]["next_from"], 100);
    let end = run(
        dir,
        &[
            "search",
            "code",
            r#"{"query":{"match":{"body":"needle"}},"from":100,"size":2}"#,
        ],
    );
    assert_eq!(end["coverage"]["has_more"], false);
    assert_eq!(end["coverage"]["truncated"], false);
    let bounded = run(dir, &["identifier", "code", "needle", "--limit", "256"]);
    assert_eq!(bounded["files"].as_array().unwrap().len(), 64);
    let bytes = run(
        dir,
        &["identifier", "code", "needle", "--max-bytes", "65536"],
    );
    assert_eq!(
        bytes["verification"],
        json!({"verified_files":102,"verified_lines":102})
    );
    assert_eq!(bytes["coverage"]["complete"], true);
    assert_eq!(bounded["coverage"]["has_more"], true);
    let all = run(
        dir,
        &[
            "search",
            "code",
            r#"{"query":{"match":{"body":"needle"}},"size":102}"#,
        ],
    );
    assert_eq!(all["coverage"]["complete"], true);
    assert_eq!(all["hits"]["total"]["value"], 102);
}

#[test]
fn compact_lines_exclude_unrelated_text_and_fetch_checked_context() {
    let fixture = fixture();
    let dir = fixture.path();
    let text = "before\r\nfn needle() {} // é\r\nprivate_context\nneedle();\n";
    std::fs::write(dir.join("src/a.rs"), text).unwrap();
    git(dir, &["commit", "-qam", "context"]);
    run(
        dir,
        &[
            "ingest-code",
            "code",
            dir.join("src").to_str().unwrap(),
            "--replace",
        ],
    );
    let query = r#"{"query":{"match":{"body":"needle"}}}"#;
    let compact = run(dir, &["search", "code", query]);
    assert!(!compact.to_string().contains("private_context"));
    let hits = compact["hits"]["hits"].as_array().unwrap();
    let pos = hits
        .iter()
        .position(|hit| hit["path"] == "src/a.rs")
        .unwrap();
    assert_eq!(
        hits[pos]["lines"],
        json!([[2, "fn needle() {} // é"], [4, "needle();"]])
    );
    let citation = &compact["citations"][pos];
    let fetch = run(dir, &["fetch", "code", &json!([citation]).to_string()]);
    assert_eq!(fetch["rows"][0]["body"], text);
    let full = run(dir, &["search", "code", query, "--full"]);
    assert_eq!(fetch["rows"][0]["citation"], full["citations"][pos]);
    assert_eq!(full["hits"]["hits"][pos]["_source"]["body"], text);
    let explicit = run(
        dir,
        &[
            "search",
            "code",
            r#"{"query":{"match":{"body":"needle"}},"_source":true}"#,
        ],
    );
    assert_eq!(explicit["hits"], full["hits"]);
    let mismatch = run(
        dir,
        &[
            "search",
            "code",
            r#"{"query":{"match":{"body":"private-context"}}}"#,
        ],
    );
    assert_eq!(mismatch["hits"]["hits"][0]["lines"], json!([]));
    assert_eq!(mismatch["coverage"]["complete"], false);
    let duplicate = json!([citation, &full["citations"][pos]]);
    assert!(
        !cli(dir, &["fetch", "code", &duplicate.to_string()])
            .status
            .success()
    );
    let mut tampered = citation.clone();
    tampered["check"] = json!("0".repeat(64));
    let failed = cli(dir, &["fetch", "code", &json!([tampered]).to_string()]);
    assert!(String::from_utf8_lossy(&failed.stderr).contains("stale"));
    assert!(failed.stdout.is_empty());
}

#[test]
fn identifier_checks_whole_files_across_span_boundaries() {
    let fixture = fixture();
    let dir = fixture.path();
    let source = format!(
        "{}Needle Needle\r\nneedle _Needle Needle_ Needle1 éNeedle Needleλ\n{}",
        " ".repeat(4094),
        format!("Needle {}\n", " ".repeat(3700)).repeat(7)
    );
    let refresh = || {
        git(dir, &["commit", "-qam", "refresh"]);
        run(
            dir,
            &[
                "ingest-code",
                "code",
                dir.join("src").to_str().unwrap(),
                "--replace",
            ],
        )
    };
    std::fs::write(dir.join("src/a.rs"), &source).unwrap();
    refresh();
    let result = run(dir, &["identifier", "code", "Needle"]);
    assert_eq!(result["coverage"]["complete"], true);
    assert_eq!(result["occurrences"], 9);
    assert_eq!(result["files"].as_array().unwrap().len(), 1);
    let file = &result["files"][0];
    assert_eq!(file["lines"].as_array().unwrap().len(), 8);
    assert_eq!(file["lines"][0], json!([1, source.lines().next().unwrap()]));
    assert_eq!(file["lines"][7][0], 9);
    let raw = json!([file["citation"]]).to_string();
    let mut forged = file["citation"].clone();
    forged["path"] = json!("src/b.rs");
    for batch in [
        json!([file["citation"], forged]),
        json!([file["citation"], file["citation"]]),
        json!([
            file["citation"],
            run(dir, &["search", "code", "{}"])["citations"][0]
        ]),
    ] {
        let bad = cli(dir, &["fetch", "code", &batch.to_string()]);
        assert!(!bad.status.success() && bad.stdout.is_empty());
    }
    let fetch = || cli(dir, &["fetch", "code", &raw]);
    std::fs::write(dir.join("src/a.rs"), "changed").unwrap();
    assert_eq!(
        run(dir, &["fetch", "code", &raw])["rows"][0]["body"],
        source
    );
    refresh();
    let stale = fetch();
    assert!(!stale.status.success() && stale.stdout.is_empty());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("stale"));
    assert_eq!(
        run(dir, &["identifier", "code", "Needle"])["files"],
        json!([])
    );
    for name in ["", "1abc", "a.b", "foo bar"] {
        assert!(!cli(dir, &["identifier", "code", name]).status.success());
    }
}

#[test]
fn bounded_pages_verify_lines_and_reject_stale_cursors() {
    let root = fixture();
    let d = root.path();
    let page = run(d, &["identifier", "code", "needle", "--limit", "1"]);
    assert_eq!(page["coverage"]["has_more"], true);
    assert_eq!(page["coverage"]["complete"], false);
    let cursor = page["coverage"]["next_cursor"].as_str().unwrap();
    let next = [
        "identifier",
        "code",
        "needle",
        "--limit",
        "1",
        "--cursor",
        cursor,
    ];
    let last = run(d, &next);
    assert_eq!(last["coverage"]["has_more"], false);
    assert_eq!(last["coverage"]["truncated"], false);
    assert_eq!(last["coverage"]["complete"], false);
    assert_eq!(last["coverage"]["next_cursor"], json!(null));
    assert_eq!(last["files"][0]["citation"]["path"], "src/b.rs");
    let batch = page["files"].to_string();
    let verified = run(d, &["fetch", "code", &batch]);
    assert_eq!(verified, json!({"verified_files":1,"verified_lines":1}));
    let mut bad = page["files"].clone();
    bad[0]["lines"][0][1] = json!("forged");
    assert!(
        !cli(d, &["fetch", "code", &bad.to_string()])
            .status
            .success()
    );
    assert!(
        !cli(d, &["identifier", "code", "other", "--cursor", cursor])
            .status
            .success()
    );
    std::fs::write(d.join("src/b.rs"), "fn needle() { changed(); }").unwrap();
    git(d, &["commit", "-qam", "changed"]);
    run(
        d,
        &[
            "ingest-code",
            "code",
            d.join("src").to_str().unwrap(),
            "--replace",
        ],
    );
    for args in [&next[..], &["fetch", "code", &batch]] {
        let out = cli(d, args);
        assert!(!out.status.success() && out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("stale"));
    }
}

#[test]
fn ranked_pages_stop_at_exact_end() {
    let root = fixture();
    let d = root.path();
    let first = run(d, &["search", "code", r#"{"size":1}"#]);
    assert_eq!(first["coverage"]["next_from"], 1);
    for offset in [1, 2, 3] {
        let page = run(
            d,
            &[
                "search",
                "code",
                &json!({"size":1,"from":offset}).to_string(),
            ],
        );
        assert_eq!(page["coverage"]["has_more"], false);
        assert_eq!(page["coverage"]["truncated"], false);
        assert_eq!(page["coverage"]["complete"], false);
        assert_eq!(page["coverage"]["next_from"], json!(null));
    }
}

#[test]
fn byte_budget_and_line_limits_never_silently_drop_matches() {
    let root = fixture();
    let d = root.path();
    let line = format!("word  {}", "é".repeat(32765));
    std::fs::write(
        d.join("src/a.rs"),
        format!("{line}\nword\n{}", "word\n".repeat(256)),
    )
    .unwrap();
    git(d, &["commit", "-qam", "large"]);
    run(
        d,
        &[
            "ingest-code",
            "code",
            d.join("src").to_str().unwrap(),
            "--replace",
        ],
    );
    let page = run(d, &["identifier", "code", "word", "--limit", "256"]);
    let oversized = cli(d, &["identifier", "code", "word", "--max-bytes", "65536"]);
    assert!(!oversized.status.success() && oversized.stdout.is_empty());
    assert!(String::from_utf8_lossy(&oversized.stderr).contains("no complete matching line"));
    assert_eq!(
        page["verification"],
        json!({"verified_files":1,"verified_lines":1})
    );
    assert_eq!(page["occurrences"], 1);
    let fetch = |files: &serde_json::Value| cli(d, &["fetch", "code", &files.to_string()]);
    assert!(fetch(&page["files"]).status.success());
    let mut bad = page["files"].clone();
    bad[0]["lines"]
        .as_array_mut()
        .unwrap()
        .push(json!([2, "word"]));
    assert!(!fetch(&bad).status.success());
    let next = run(
        d,
        &[
            "identifier",
            "code",
            "word",
            "--cursor",
            page["coverage"]["next_cursor"].as_str().unwrap(),
        ],
    );
    assert_eq!(next["occurrences"], 256);
    assert_eq!(
        next["verification"],
        json!({"verified_files":1,"verified_lines":256})
    );
    let end = run(
        d,
        &[
            "identifier",
            "code",
            "word",
            "--limit",
            "256",
            "--cursor",
            next["coverage"]["next_cursor"].as_str().unwrap(),
        ],
    );
    assert_eq!(end["coverage"]["has_more"], false);
    assert_eq!(
        end["verification"],
        json!({"verified_files":1,"verified_lines":1})
    );
    assert_eq!(end["files"][0]["lines"], json!([[258, "word"]]));
    let absent = run(d, &["identifier", "code", "absent", "--limit", "256"]);
    assert_eq!(
        absent["verification"],
        json!({"verified_files":0,"verified_lines":0})
    );
    assert_eq!(absent["coverage"]["complete"], true);
    assert_eq!(next["coverage"]["has_more"], true);
    let mut too_many = next["files"].clone();
    too_many[0]["lines"]
        .as_array_mut()
        .unwrap()
        .push(json!([258, "word"]));
    assert!(!fetch(&too_many).status.success());
    for n in ["0", "257"] {
        assert!(
            !cli(d, &["identifier", "code", "word", "--limit", n])
                .status
                .success()
        );
    }
}

#[test]
fn byte_pages_fit_the_wire_and_resume_without_gaps() {
    let root = fixture();
    let d = root.path();
    let text = "word word \"é\"\t\\\n";
    std::fs::write(d.join("src/a.rs"), text.repeat(600)).unwrap();
    git(d, &["commit", "-qam", "dense"]);
    run(
        d,
        &[
            "ingest-code",
            "code",
            d.join("src").to_str().unwrap(),
            "--replace",
        ],
    );
    let request = |budget: usize, cursor: &str| {
        let budget = budget.to_string();
        let mut args = vec!["identifier", "code", "word", "--max-bytes", &budget];
        if !cursor.is_empty() {
            args.extend(["--cursor", cursor]);
        }
        let out = cli(d, &args);
        assert!(
            out.status.success(),
            "{:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.len() <= budget.parse().unwrap());
        (
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
            out.stdout.len(),
        )
    };
    let (full, size) = request(65536, "");
    assert_eq!(full["verification"]["verified_lines"], 600);
    assert_eq!(full["occurrences"], 1200);
    assert_eq!(full["coverage"]["complete"], true);
    assert_eq!(request(size, "").0, full);
    assert_eq!(request(size - 1, "").0["coverage"]["has_more"], true);
    let mut cursor = String::new();
    let mut count = 0;
    loop {
        let (page, _) = request(2048, &cursor);
        let rows = page["files"][0]["lines"].as_array().unwrap();
        assert!(!rows.is_empty());
        for row in rows {
            count += 1;
            assert_eq!(*row, json!([count, text.trim_end_matches('\n')]));
        }
        assert_eq!(page["verification"]["verified_lines"], rows.len());
        if page["coverage"]["has_more"] == false {
            break;
        }
        cursor = page["coverage"]["next_cursor"].as_str().unwrap().into();
    }
    assert_eq!(count, 600);
    for flags in [
        vec!["--max-bytes", "0"],
        vec!["--max-bytes", "65537"],
        vec!["--max-bytes", "1024", "--limit", "1"],
    ] {
        let mut args = vec!["identifier", "code", "word"];
        args.extend(flags);
        let out = cli(d, &args);
        assert!(!out.status.success() && out.stdout.is_empty());
    }
}

#[test]
fn python_sites_distinguish_calls_definitions_and_prose() {
    let root = fixture();
    let d = root.path();
    let body = r#"# needle()
text = """needle()"""
async def needle(x):
    return obj.needle(x) + needle(x)
class Other:
    def needle(self):
        return (needle)(1)
x = (obj
     .needle(2))
"#;
    std::fs::write(d.join("src/demo.py"), body).unwrap();
    git(d, &["add", "src"]);
    git(d, &["commit", "-qm", "sites"]);
    let refresh = || {
        run(
            d,
            &[
                "ingest-code",
                "code",
                d.join("src").to_str().unwrap(),
                "--replace",
            ],
        )
    };
    refresh();
    let find = |kind: &str| run(d, &["identifier", "code", "needle", "--kind", kind]);
    let defs = find("definition");
    assert_eq!(
        defs["files"][0]["lines"],
        json!([[3, "async def needle(x):"], [6, "    def needle(self):"]])
    );
    assert_eq!(
        defs["scope"],
        json!({"language":"python","kind":"definition","files":1,"excluded_files":2,"unparsed_files":0})
    );
    let calls = find("call");
    assert_eq!(
        calls["files"][0]["lines"],
        json!([
            [4, "    return obj.needle(x) + needle(x)"],
            [7, "        return (needle)(1)"],
            [9, "     .needle(2))"]
        ])
    );
    assert_eq!(calls["occurrences"], 4);
    assert_eq!(calls["verification"]["verified_lines"], 3);
    assert_eq!(run(d, &["identifier", "code", "needle"])["occurrences"], 10);
    let page = run(
        d,
        &[
            "identifier",
            "code",
            "needle",
            "--kind",
            "call",
            "--limit",
            "1",
        ],
    );
    let cursor = page["coverage"]["next_cursor"].as_str().unwrap();
    assert!(
        !cli(
            d,
            &[
                "identifier",
                "code",
                "needle",
                "--kind",
                "definition",
                "--cursor",
                cursor
            ]
        )
        .status
        .success()
    );
    std::fs::write(d.join("src/demo.py"), "def needle(:\n").unwrap();
    git(d, &["commit", "-qam", "incomplete"]);
    refresh();
    // A broken file that mentions the name is an explicit gap.
    let gap = find("call");
    assert_eq!(gap["files"], json!([]));
    assert_eq!(gap["coverage"]["complete"], false);
    assert_eq!(
        gap["scope"],
        json!({"language":"python","kind":"call","files":0,"excluded_files":2,"unparsed_files":1})
    );
    // It cannot hide a name that it does not contain.
    std::fs::write(d.join("src/good.py"), "def other(): pass\n").unwrap();
    git(d, &["add", "src"]);
    git(d, &["commit", "-qm", "valid neighbor"]);
    refresh();
    let other = run(d, &["identifier", "code", "other", "--kind", "definition"]);
    assert_eq!(other["files"][0]["citation"]["path"], "src/good.py");
    assert_eq!(other["coverage"]["complete"], true);
    assert_eq!(other["scope"]["files"], 2);
    assert_eq!(other["scope"]["unparsed_files"], 0);
}

#[test]
fn only_documents_claiming_their_own_span_are_checked_as_code() {
    let root = fixture();
    let d = root.path();
    let engine = vecsearch_core::Engine::open(d.join("data")).unwrap();
    let mapping = vecsearch_dsl::CreateIndexRequest::parse_json(
        r#"{"mappings":{"properties":{"body":{"type":"text"}}}}"#,
    )
    .unwrap();
    engine.create_index("notes", &mapping).unwrap();
    let mut copied = engine.get_doc("code", "src/a.rs:0").unwrap()["_source"].clone();
    let docs = [
        (
            "plain".into(),
            json!({"body":"needle","code_span":"x","code_id":7}),
        ),
        ("copy".into(), copied.clone()),
    ]
    .into();
    engine.replace_documents("notes", &mapping, &docs).unwrap();
    let query = r#"{"query":{"match":{"body":"needle"}}}"#;
    let page = run(d, &["search", "notes", query]);
    assert_eq!(page["hits"]["total"]["value"], 2);
    assert_eq!(page["citations"], json!([]));

    // A document that claims this exact span must still match its digest.
    copied["code_span"]["index"] = json!("notes");
    copied["body"] = json!("needle changed");
    let docs = [("src/a.rs:0".into(), copied)].into();
    engine.replace_documents("notes", &mapping, &docs).unwrap();
    let out = cli(d, &["search", "notes", query]);
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("stale"));
}
