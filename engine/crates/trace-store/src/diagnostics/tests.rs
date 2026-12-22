use super::*;
use serde_json::json;
fn run(h: Harness, rows: &[Value]) -> Result<Report> {
    let raw = rows.iter().map(|v| format!("{v}\n")).collect::<String>();
    inspect(h, raw.as_bytes(), &hash(raw.as_bytes()))
}
fn command(id: &str, start: i64, output: &str, failed: bool) -> Value {
    let args = if failed { "build" } else { "read" };
    let parsed = if failed {
        json!([])
    } else {
        json!([{"type":"read","path":"/private/sample"}])
    };
    json!({"type":"event_msg","payload":{"thread_id":"s","type":"item_completed","started_at_ms":start,"completed_at_ms":start+1,
       "item":{"type":"CommandExecution","id":id,"source":"tool","cwd":"/private","command":[args],"parsed_cmd":parsed,
         "aggregated_output":output,"exit_code":i32::from(failed),"status":if failed{"failed"}else{"completed"}}}})
}
fn marked() -> Vec<Value> {
    let output = format!(
        "{}\n{}\n",
        crate::child_marker("f"),
        target_marker("f", "/private/sample").unwrap()
    );
    vec![
        json!({"type":"session_meta","payload":{"id":"s"}}),
        command("f", 1, &output, true),
        command("d", 3, "sensitive", false),
        command("z", 5, "", true),
    ]
}
#[test]
fn target_markers_bind_child_and_interval() {
    let mut rows = marked();
    let r = run(Harness::Codex, &rows).unwrap();
    assert_eq!(r.failures[0].status, Status::EvidenceObserved);
    assert_eq!(r.failures[0].related_reads, [r.reads[0].result.clone()]);
    let body = serde_json::to_string(&r).unwrap();
    assert!(!body.contains("sensitive") && !body.contains("/private"));
    assert_eq!(
        run(Harness::Codex, &rows[..3]).unwrap().failures[0].status,
        Status::NoObservedRepeat
    );
    rows[2]["payload"]["completed_at_ms"] = json!(5);
    assert_eq!(
        run(Harness::Codex, &rows).unwrap().failures[0].status,
        Status::NoVerifiedRead
    );
    rows[1]["payload"]["item"]["id"] = json!("forged");
    assert!(run(Harness::Codex, &rows).is_err());
    assert!(target_marker("child", "relative").is_err());
}
#[test]
fn output_history_and_request_identity() {
    let mut rows = marked();
    rows.extend([
        command("a", 7, "different", false),
        command("b", 9, "sensitive", false),
        command("c", 11, "other", false),
    ]);
    rows[6]["payload"]["item"]["command"] = json!(["another"]);
    let r = run(Harness::Codex, &rows).unwrap();
    assert_eq!(r.reads[0].comparison, Comparison::FirstObserved);
    assert_eq!(r.reads[1].comparison, Comparison::Changed);
    assert_eq!(r.reads[2].comparison, Comparison::Repeated);
    assert_eq!(r.reads[2].prior.as_ref().unwrap().line, 3);
    assert_eq!(r.reads[3].comparison, Comparison::DifferentRequest);
    rows[1]["payload"]["item"]["aggregated_output"] = json!("");
    assert_eq!(
        run(Harness::Codex, &rows).unwrap().failures[0].status,
        Status::MissingTarget
    );
}

#[test]
fn identical_output_prefers_the_same_request_as_its_witness() {
    let mut rows = marked();
    rows.push(command("other", 7, "sensitive", false));
    rows[4]["payload"]["item"]["command"] = json!(["alternate"]);
    rows.push(command("again", 9, "sensitive", false));
    let report = run(Harness::Codex, &rows).unwrap();
    assert_eq!(report.reads[2].comparison, Comparison::Repeated);
    assert_eq!(report.reads[2].prior, Some(report.reads[0].result.clone()));
}

#[test]
fn conflicting_declarations_do_not_confirm_a_repeat() {
    let mut rows = marked();
    let other = format!(
        "{}\n{}\n",
        crate::child_marker("z"),
        target_marker("z", "/other").unwrap()
    );
    rows[3]["payload"]["item"]["aggregated_output"] = json!(other);
    let report = run(Harness::Codex, &rows).unwrap();
    assert_eq!(report.failures[0].status, Status::ConflictingTarget);
    assert!(report.failures[0].related_reads.is_empty());
}
fn tool(i: usize, name: &str, id: &str) -> Value {
    json!({"type":"assistant","uuid":i.to_string(),"parentUuid":(i-1).to_string(),"sessionId":"s",
      "message":{"content":[{"type":"tool_use","name":name,"id":id,"input":{"file_path":"/a","v":1}}]}})
}
fn result(i: usize, id: &str, failed: bool) -> Value {
    json!({"type":"user","uuid":i.to_string(),"parentUuid":(i-1).to_string(),"sessionId":"s",
      "message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":failed}]},
      "toolUseResult":{"file":{"filePath":"/a","content":"sample"}}})
}
#[test]
fn branch_status_target_and_typed_repeat() {
    let rows = [
        tool(1, "Edit", "a"),
        result(2, "a", true),
        tool(3, "Read", "b"),
        result(4, "b", false),
        tool(5, "Edit", "c"),
    ];
    let status = |v: &[Value]| {
        run(Harness::ClaudeCode, v)
            .unwrap()
            .failures
            .remove(0)
            .status
    };
    assert_eq!(status(&rows), Status::EvidenceObserved);
    let mut sibling = rows.clone();
    sibling[4]["parentUuid"] = json!("2");
    assert_eq!(status(&sibling), Status::NoVerifiedRead);
    sibling[4]["parentUuid"] = json!("1");
    assert_eq!(status(&sibling), Status::NoObservedRepeat);
    for value in [json!(true), json!(1.0)] {
        let mut bad = rows.clone();
        bad[4]["message"]["content"][0]["input"]["v"] = value;
        assert_eq!(status(&bad), Status::NoObservedRepeat);
    }
    let mut bad = rows.clone();
    bad[3]["toolUseResult"]["file"]["filePath"] = json!("/b");
    assert_eq!(status(&bad), Status::NoVerifiedRead);
    bad[3]["parentUuid"] = json!("2");
    assert!(run(Harness::ClaudeCode, &bad).is_err());
    let mut fork = rows.to_vec();
    let mut other = tool(6, "Edit", "d");
    other["parentUuid"] = json!("2");
    fork.push(other);
    assert_eq!(status(&fork), Status::AmbiguousRepeat);
}
#[test]
fn reject_stale_torn_duplicate_and_mixed() {
    for data in [b"{}".as_slice(), b"{\"a\":0,\"a\":1}\n"] {
        assert!(inspect(Harness::ClaudeCode, data, &hash(data)).is_err());
    }
    assert_eq!(
        inspect(Harness::Codex, b"{}\n", "stale").unwrap_err().code,
        "stale_snapshot"
    );
    let mut rows = marked();
    rows.push(rows[1].clone());
    assert!(run(Harness::Codex, &rows).is_err());
    let mut rows = marked();
    rows[1]["payload"]["thread_id"] = json!("wrong");
    assert!(run(Harness::Codex, &rows).is_err());
}

#[test]
fn copied_blocks_and_unbound_results_cannot_supply_a_read() {
    let mut rows = vec![tool(1, "Read", "a"), result(2, "a", false)];
    let mut copy = rows[0].clone();
    copy["type"] = json!("metadata");
    copy.as_object_mut().unwrap().shift_remove("uuid");
    rows.push(copy);
    assert_eq!(run(Harness::ClaudeCode, &rows).unwrap().reads.len(), 1);
    rows[1]["toolUseResult"]["interrupted"] = json!(true);
    assert!(run(Harness::ClaudeCode, &rows).unwrap().reads.is_empty());
    rows[1]["message"]["content"][0]["tool_use_id"] = json!("wrong");
    assert!(run(Harness::ClaudeCode, &rows).is_err());
}

#[test]
fn cap_rejects_instead_of_silently_dropping_calls() {
    let mut rows = marked();
    for i in 0..4094 {
        rows.push(command(&i.to_string(), 12, "", true));
    }
    assert_eq!(
        run(Harness::Codex, &rows).unwrap_err().code,
        "result_too_large"
    );
}

fn shell(rows: &mut [Value], index: usize, command: &str) {
    let item = &mut rows[index]["payload"]["item"];
    item["command"] = json!(["/bin/zsh", "-lc", command]);
    item["parsed_cmd"] = json!([{"type":"unknown","cmd":command}]);
}

#[test]
fn declared_target_matches_relative_reads_only_in_its_directory() {
    let mut rows = marked();
    rows[2]["payload"]["item"]["parsed_cmd"][0]["path"] = json!("sample");
    let check = |v: &[Value]| run(Harness::Codex, v).unwrap().failures.remove(0).status;
    assert_eq!(check(&rows), Status::EvidenceObserved);
    rows[2]["payload"]["item"]["cwd"] = json!("/other");
    assert_eq!(check(&rows), Status::NoVerifiedRead);
}

fn repeated_shell(cmd: &str) -> Vec<Value> {
    let mut rows = marked();
    rows[1]["payload"]["item"]["aggregated_output"] = json!("");
    for i in 1..4 {
        shell(&mut rows, i, cmd);
    }
    rows
}

#[test]
fn remote_selectors_are_not_file_reads() {
    for (cmd, source) in [
        (
            "git ls-remote --symref origin HEAD 'refs/heads/*'",
            Some(TargetSource::GitRemote),
        ),
        (
            "gh issue list -R a/b --state open --limit 5 --json title,number --jq '.[] | .title'",
            Some(TargetSource::GithubQuery),
        ),
        (
            "gh issue artifact view 3 4 -R a/b --json name",
            Some(TargetSource::GithubQuery),
        ),
        (
            "gh api repos/a/b/issues --jq '.[] | .title'",
            Some(TargetSource::GithubQuery),
        ),
        ("git ls-remote --upload-pack=other origin", None),
        ("git ls-remote $REMOTE", None),
        ("gh api repos/a/b -X POST", None),
        ("gh issue list -R a/b --jq '.'; false", None),
        ("gh issue list -R a/b --jq '.' && true", None),
        ("gh issue list -R a/b --jq '.\n.'", None),
    ] {
        let r = run(Harness::Codex, &repeated_shell(cmd)).unwrap();
        assert_eq!(r.failures[0].target_source, source, "{cmd}");
        assert_eq!(r.failures[0].status == Status::QueryOnly, source.is_some());
        assert!(r.reads.is_empty());
    }
}

#[test]
fn preview_history_preserves_request_and_cutoff() {
    let mut rows = marked();
    rows.insert(3, command("d2", 5, "new", false));
    rows.insert(4, command("d3", 7, "new", false));
    rows[5] = command("z", 9, "", true);
    shell(&mut rows, 2, "head -n 5 sample");
    shell(&mut rows, 3, "head -n 5 sample");
    shell(&mut rows, 4, "tail -n 5 sample");
    let partial = run(Harness::Codex, &rows[..5]).unwrap();
    assert!(partial.failures[0].related_reads.is_empty());
    let report = run(Harness::Codex, &rows).unwrap();
    assert_eq!(report.failures[0].related_reads.len(), 3);
    assert_eq!(report.reads[1].comparison, Comparison::Changed);
    assert_eq!(report.reads[2].comparison, Comparison::Repeated);
    shell(&mut rows, 3, "head -n 6 sample");
    let report = run(Harness::Codex, &rows).unwrap();
    assert_eq!(report.reads[1].comparison, Comparison::DifferentRequest);
    shell(&mut rows, 3, "head -n 5 elsewhere");
    let report = run(Harness::Codex, &rows).unwrap();
    assert_eq!(report.failures[0].related_reads.len(), 2);
    assert_eq!(report.reads[2].comparison, Comparison::DifferentRequest);
}

#[test]
fn unparsed_single_read_is_distinct_from_shell_activity() {
    let mut rows = marked();
    for command in [
        "rtk read sample",
        "/bin/cat /private/sample",
        "cat ./sample",
        "head -n 5 sample",
        "tail -n 2 sample",
        "rtk read sample --head-lines 12",
        "rtk read sample --tail-lines 1",
    ] {
        shell(&mut rows, 2, command);
        let report = run(Harness::Codex, &rows).unwrap();
        assert_eq!(report.failures[0].status, Status::EvidenceObserved);
    }
    for command in [
        "rtk read sample extra",
        "rtk read sample --head-lines -1",
        "head -n 1 sample other",
        "tail -f sample",
        "cat sample | head",
        "cat $x",
        "cat sample\ntrue",
        "cat *.txt",
        "cat --help",
        "cat ../sample",
        "cat sample;",
        "echo sample",
        "cat sample && true",
        "/untrusted/cat sample",
    ] {
        shell(&mut rows, 2, command);
        assert!(run(Harness::Codex, &rows).unwrap().reads.is_empty());
    }
}

#[test]
fn preserve_symbolic_cwd_and_distinguish_command_source() {
    let mut rows = marked();
    rows[1]["payload"]["item"]["aggregated_output"] = json!("");
    for r in &mut rows[1..] {
        r["payload"]["item"]["cwd"] = json!("workspace");
        r["payload"]["item"]["parsed_cmd"] = json!([{"type":"read","path":"../sibling"}]);
    }
    let report = run(Harness::Codex, &rows).unwrap();
    assert_eq!(report.failures[0].status, Status::EvidenceObserved);
    rows[3]["payload"]["item"]["source"] = json!("different");
    assert_eq!(
        run(Harness::Codex, &rows).unwrap().failures[0].status,
        Status::NoObservedRepeat
    );
}

#[test]
fn script_operands_are_targets_but_never_read_witnesses() {
    let mut rows = marked();
    rows[1]["payload"]["item"]["aggregated_output"] = json!("");
    for i in 1..4 {
        shell(&mut rows, i, "python -B test.py");
    }
    let report = run(Harness::Codex, &rows).unwrap();
    assert_eq!(
        report.failures[0].target_source,
        Some(TargetSource::ScriptOperand)
    );
    assert_eq!(report.failures[0].status, Status::NoVerifiedRead);
    assert!(report.reads.is_empty());
}

#[test]
fn python_entry_points_require_separate_read_evidence() {
    for (command, expected) in [
        (
            "env MODE=1 /bin/python -B test.py other.py",
            Some(TargetSource::ScriptOperand),
        ),
        (
            "python3 -B -m pytest -q test.py",
            Some(TargetSource::PytestSelector),
        ),
        ("env -C elsewhere python test.py", None),
        ("env =bad python test.py", None),
        ("env X=$HOME python test.py", None),
        ("python -m pytest test.py other.py", None),
        ("python -m pytest test.py::case", None),
        ("python -m pytest -q ../test.py", None),
        ("python -c run test.py", None),
        ("python test.py && false", None),
    ] {
        let mut rows = repeated_shell(command);
        let report = run(Harness::Codex, &rows).unwrap();
        assert_eq!(report.failures[0].target_source, expected, "{command}");
        assert!(report.reads.is_empty());
        shell(&mut rows, 2, "cat test.py");
        let report = run(Harness::Codex, &rows).unwrap();
        assert_eq!(
            report.failures[0].status == Status::EvidenceObserved,
            expected.is_some(),
            "{command}"
        );
    }
}

#[test]
fn local_file_uri_directory_resolves_only_unambiguous_reads() {
    let mut rows = marked();
    shell(&mut rows, 2, "rtk read sample");
    for (cwd, expected) in [
        ("file:///private", true),
        ("file:///private/", true),
        ("file:///%70rivate", true),
        ("file://host/private", false),
        ("file:////private", false),
        ("file:/private", false),
        ("file:///private#foo", false),
        ("file:///private?x", false),
        ("file:///private%2f", false),
        ("file:///private%5C", false),
        ("file:///priv%00ate", false),
        ("file:///private/%2E", false),
        ("file:///x/../private", false),
        ("file:///private%", false),
        ("file:///private%FF", false),
        ("file:///%2570rivate", false),
    ] {
        rows[2]["payload"]["item"]["cwd"] = json!(cwd);
        let r = run(Harness::Codex, &rows).unwrap();
        assert_eq!(
            r.failures[0].status == Status::EvidenceObserved,
            expected,
            "{cwd}"
        );
    }
}
#[test]
fn one_ambiguous_command_does_not_invalidate_the_journal() {
    let meta = json!({"type":"session_meta","payload":{"id":"s"}});
    // Output that only resembles a declaration is ordinary output.
    let read = command(
        "r",
        1,
        "notes\n{\"trace_target_v1\":[\"x\",\"y\"]}\n",
        false,
    );
    assert_eq!(
        run(Harness::Codex, &[meta.clone(), read])
            .unwrap()
            .reads
            .len(),
        1
    );
    // A declaration still binds when the parsed path keeps a parent component.
    let declared = format!(
        "{}\n{}\n",
        crate::child_marker("f"),
        target_marker("f", "/private/shared/x").unwrap()
    );
    let mut failed = command("f", 1, &declared, true);
    failed["payload"]["item"]["cwd"] = json!("file:///private/work");
    failed["payload"]["item"]["parsed_cmd"] = json!([{"type":"read","path":"../shared/x"}]);
    let r = run(Harness::Codex, &[meta.clone(), failed.clone()]).unwrap();
    assert!(r.failures[0].declared_target);
    // An exact native path that disagrees with the declaration still fails closed.
    failed["payload"]["item"]["parsed_cmd"] = json!([{"type":"read","path":"/private/other"}]);
    assert!(run(Harness::Codex, &[meta, failed]).is_err());
}
