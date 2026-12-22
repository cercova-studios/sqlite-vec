use super::*;
use serde_json::json;

fn invalid() -> Error {
    Error::new(
        "invalid_evidence",
        "Expected unique, ordered tool observations from one session",
    )
}
fn field(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| !s.is_empty()).ok_or_else(invalid)
}
fn fingerprint(mut v: Value) -> String {
    v.sort_all_objects();
    hash(v.to_string().as_bytes())
}

fn declaration(item: &Value) -> Result<Option<String>> {
    let Some(output) = item["aggregated_output"].as_str() else {
        return Ok(None);
    };
    let mut lines = output.lines();
    let Some(first) = lines.next() else {
        return Ok(None);
    };
    let Some(second) = lines
        .next()
        .filter(|s| s.starts_with("{\"trace_target_v1\":"))
    else {
        return Ok(None);
    };
    // Without a child marker first, this is ordinary output (for example a
    // file that contains saved markers). A marker for another call fails below.
    let Some(child) = parse_json(first.as_bytes())
        .ok()
        .filter(|v| v.get("trace_child_v1").is_some())
    else {
        return Ok(None);
    };
    let id = field(&item["id"])?;
    let marker = parse_json(second.as_bytes())?;
    let target = field(&marker["trace_target_v1"][1])?;
    if child != crate::child_marker(id)
        || target.len() != 64
        || !target
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        || marker != json!({"trace_target_v1":[hash(id.as_bytes()),target]})
        || lines.any(|s| s.starts_with("{\"trace_target_v1\":"))
    {
        return Err(invalid());
    }
    Ok(Some(target.into()))
}

#[derive(Default)]
struct Decoder {
    journal: Journal,
    session: Option<String>,
    calls: HashMap<String, usize>,
    parents: HashMap<String, usize>,
}
impl Decoder {
    fn add(&mut self, id: &Value, call: Call) -> Result<()> {
        if self.journal.calls.len() >= 4096 {
            return Err(Error::new(
                "result_too_large",
                "Use a prefix with at most 4096 tool calls",
            ));
        }
        if self
            .calls
            .insert(hash(field(id)?.as_bytes()), self.journal.calls.len())
            .is_some()
        {
            return Err(invalid());
        }
        self.journal.calls.push(call);
        Ok(())
    }

    fn codex(&mut self, row: &Value, at: Citation) -> Result<()> {
        let p = &row["payload"];
        let a = &p["item"];
        if row["type"] != "event_msg"
            || p["type"] != "item_completed"
            || a["type"] != "CommandExecution"
        {
            return Ok(());
        }
        let start = p["started_at_ms"].as_i64().ok_or_else(invalid)?;
        let end = p["completed_at_ms"].as_i64().ok_or_else(invalid)?;
        let cwd = field(&a["cwd"])?;
        let command_source = field(&a["source"])?;
        let args = a["command"].as_array().ok_or_else(invalid)?;
        if args.is_empty()
            || !args.iter().all(Value::is_string)
            || start > end
            || Some(hash(field(&p["thread_id"])?.as_bytes())) != self.session
        {
            return Err(invalid());
        }
        let native = target::command(a, cwd, args);
        let source = native.as_ref().map(|n| n.1);
        let declared = declaration(a)?;
        // An exact native path must agree with the declaration. A symbolic
        // spelling (a `..` or non-absolute cwd) cannot be compared, so the
        // declared absolute target identifies the call instead.
        let target = match (native, &declared) {
            (Some((key, _, true)), Some(marker)) if key != *marker => return Err(invalid()),
            (Some((key, _, exact)), marker) if exact || marker.is_none() => Some(key),
            (_, marker) => marker.clone(),
        };
        self.add(
            &a["id"],
            Call {
                claude_read: false,
                target_source: if declared.is_some() {
                    Some(TargetSource::Declared)
                } else if source.is_none() && a["status"] == "failed" {
                    target::query_target(a, args)
                } else {
                    source
                },
                signature: fingerprint(json!([cwd, command_source, args])),
                request: at.clone(),
                result: Some(at),
                start,
                end,
                target,
                output: command_output(a, source),
                failed: a["status"] == "failed",
            },
        )
    }
}

fn command_output(a: &Value, source: Option<TargetSource>) -> Option<String> {
    if matches!(
        source,
        Some(TargetSource::ParsedRead | TargetSource::LiteralRead)
    ) && a["status"] == "completed"
        && a["exit_code"] == 0
    {
        field(&a["aggregated_output"])
            .ok()
            .map(|s| hash(s.as_bytes()))
    } else {
        None
    }
}

impl Decoder {
    fn claude(&mut self, row: &Value, mut at: Citation) -> Result<()> {
        let parent = row["parentUuid"]
            .as_str()
            .and_then(|p| self.parents.get(p))
            .copied()
            .unwrap_or(0);
        self.journal.parents.push(parent);
        if let Some(id) = row["uuid"].as_str()
            && self.parents.insert(id.into(), at.line).is_some()
        {
            return Err(invalid());
        }
        if !matches!(row["type"].as_str(), Some("assistant" | "user")) {
            return Ok(());
        }
        let Some(blocks) = row["message"]["content"].as_array() else {
            return Ok(());
        };
        let single_result = blocks.iter().filter(|b| b["type"] == "tool_result").count() == 1;
        for (i, b) in blocks.iter().enumerate() {
            if matches!(b["type"].as_str(), Some("tool_use" | "tool_result"))
                && (Harness::ClaudeCode.session(row).is_none() || field(&row["uuid"]).is_err())
            {
                return Err(invalid());
            }
            at.block = Some(i);
            match (row["type"].as_str(), b["type"].as_str()) {
                (Some("assistant"), Some("tool_use")) => {
                    let name = field(&b["name"])?;
                    if !b["input"].is_object() {
                        return Err(invalid());
                    }
                    let target = b["input"]["file_path"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(|s| hash(s.as_bytes()));
                    self.add(
                        &b["id"],
                        Call {
                            claude_read: name == "Read",
                            target_source: target.as_ref().map(|_| TargetSource::ClaudeFile),
                            request: at.clone(),
                            signature: fingerprint(json!([name, b["input"]])),
                            start: at.line as i64,
                            end: 0,
                            target,
                            result: None,
                            failed: false,
                            output: None,
                        },
                    )?;
                }
                (Some("user"), Some("tool_result")) => {
                    let state = if single_result {
                        &row["toolUseResult"]
                    } else {
                        &Value::Null
                    };
                    self.result(b, state, at.clone())?
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn result(&mut self, b: &Value, state: &Value, at: Citation) -> Result<()> {
        let id = hash(field(&b["tool_use_id"])?.as_bytes());
        let Some(&index) = self.calls.get(&id) else {
            return Err(invalid());
        };
        if !self
            .journal
            .before(self.journal.calls[index].request.line, at.line)
        {
            return Err(invalid());
        }
        let call = &mut self.journal.calls[index];
        if call.result.is_some() {
            return Err(invalid());
        }
        call.failed = b["is_error"] == true;
        call.end = at.line as i64;
        call.result = Some(at);
        if call.claude_read
            && b.get("is_error").is_none_or(|v| v == false)
            && state.get("interrupted").is_none_or(|v| v == false)
            && let Ok(path) = field(&state["file"]["filePath"])
            && Some(hash(path.as_bytes())) == call.target
            && let Ok(text) = field(&state["file"]["content"])
        {
            call.output = Some(hash(text.as_bytes()));
        }
        Ok(())
    }
}

pub(super) fn decode(h: Harness, bytes: &[u8]) -> Result<Journal> {
    let mut d = Decoder::default();
    let mut offset = 0;
    for (i, line) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
        let row = parse_json(line)?;
        if let Some(key) = h.session(&row)
            && d.session.replace(key.clone()).is_some_and(|old| old != key)
        {
            return Err(invalid());
        }
        let at = Citation {
            line: i + 1,
            offset,
            size: line.len(),
            digest: hash(line),
            block: None,
        };
        match h {
            Harness::Codex => d.codex(&row, at)?,
            Harness::ClaudeCode => d.claude(&row, at)?,
        }
        offset += line.len();
    }
    if d.session.is_none() {
        return Err(invalid());
    }
    Ok(d.journal)
}
