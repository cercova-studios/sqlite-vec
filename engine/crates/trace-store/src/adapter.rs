//! One source record yields zero or more allowlisted observations. No raw payload crosses this boundary.
use crate::{Error, Result, encoding::hash};
use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    Codex,
    ClaudeCode,
}

impl Harness {
    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::ClaudeCode => "claude-code",
        }
    }
    pub(crate) fn session(self, row: &Value) -> Option<String> {
        let id = match self {
            Self::Codex if row["type"] == "session_meta" => &row["payload"]["id"],
            Self::Codex => return None,
            Self::ClaudeCode => &row["sessionId"],
        };
        id.as_str()
            .filter(|s| !s.is_empty())
            .map(|s| hash(s.as_bytes()))
    }
    pub(crate) fn decode(self, row: &Value, v2: bool) -> Result<Vec<Event>> {
        match self {
            Self::Codex
                if v2
                    && row["type"] == "event_msg"
                    && row["payload"]["type"] == "item_completed" =>
            {
                completion(&row["payload"]["item"])
            }
            Self::Codex => codex(row),
            Self::ClaudeCode => claude(row, v2),
        }
    }
}

#[derive(Default)]
pub(crate) struct Event {
    pub marker: Option<String>,
    pub kind: &'static str,
    pub tool: Option<String>,
    pub status: Option<&'static str>,
    pub link: Option<String>,
    pub model: Option<String>,
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub read: Option<i64>,
    pub write: Option<i64>,
    pub exit: Option<i64>,
}

fn event(kind: &'static str) -> Event {
    Event {
        kind,
        ..Default::default()
    }
}

fn linked(kind: &'static str, id: &Value) -> Result<Event> {
    let key = id
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::invalid("missing event identifier"))?;
    Ok(Event {
        link: Some(hash(key.as_bytes())),
        ..event(kind)
    })
}

fn label(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 192
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        })
        .map(String::from)
}

fn call(id: &Value, name: &Value) -> Result<Event> {
    Ok(Event {
        tool: label(name),
        ..linked("call", id)?
    })
}

fn usage(mut e: Event, u: &Value, cache: &str, write: &str) -> Event {
    let count = |key: &str| u[key].as_i64().filter(|n| *n >= 0);
    e.input = count("input_tokens");
    e.output = count("output_tokens");
    e.read = count(cache);
    e.write = count(write);
    e
}

// Only a direct function call, its matching item and its output can form a
// chain. Nested script commands and custom tools have independent identities.
pub(crate) fn mcp_key(row: &Value, kind: &str, session: &str) -> Option<(String, Option<String>)> {
    let p = &row["payload"];
    let turn = &p["internal_chat_message_metadata_passthrough"]["turn_id"];
    let (turn, signature) = match (kind, p["type"].as_str()?) {
        ("call", "function_call") => {
            let server = p["namespace"].as_str()?.strip_prefix("mcp__")?;
            let args = crate::parse_json(p["arguments"].as_str()?.as_bytes()).ok()?;
            (
                turn,
                Some(signature(&p["call_id"], server, &p["name"], &args)?),
            )
        }
        ("mcp_completion", "item_completed") => {
            if hash(p["thread_id"].as_str()?.as_bytes()) != session {
                return None;
            }
            let i = &p["item"];
            (
                &p["turn_id"],
                Some(signature(
                    &i["id"],
                    i["server"].as_str()?,
                    &i["tool"],
                    &i["arguments"],
                )?),
            )
        }
        ("result", "function_call_output") => (turn, None),
        _ => return None,
    };
    let turn = turn.as_str().filter(|v| !v.is_empty())?;
    Some((hash(turn.as_bytes()), signature))
}

fn signature(id: &Value, server: &str, name: &Value, args: &Value) -> Option<String> {
    let name = name.as_str().filter(|n| !n.is_empty())?;
    if server.is_empty() || !args.is_object() {
        return None;
    }
    Some(hash(&serde_json::to_vec(&(id, server, name, args)).ok()?))
}

/// Print this JSON value as the first stdout line of a nested command.
pub fn child_marker(id: &str) -> Value {
    serde_json::json!({"trace_child_v1":hash(id.as_bytes())})
}

fn marker(output: &Value) -> Option<String> {
    let line = output.as_str()?.split_once('\n')?.0;
    let key = line
        .strip_prefix("{\"trace_child_v1\":\"")?
        .strip_suffix("\"}")?;
    (key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit())).then(|| key.to_owned())
}

fn completion(item: &Value) -> Result<Vec<Event>> {
    let kind = match item["type"].as_str() {
        Some("CommandExecution") => "command_completion",
        Some("McpToolCall") => "mcp_completion",
        Some("FileChange") => "file_completion",
        _ => return Ok(vec![]),
    };
    let mut e = linked(kind, &item["id"])?;
    if kind == "command_completion" {
        e.exit = item["exit_code"].as_i64();
        e.marker = marker(&item["aggregated_output"]).filter(|k| Some(k) == e.link.as_ref());
    }
    e.status = match item["status"].as_str() {
        Some("failed") => Some("error"),
        Some("completed") if e.exit.is_none_or(|code| code == 0) => Some("ok"),
        _ => None,
    };
    Ok(vec![e])
}

pub(crate) fn boundary_turn(row: &Value, e: &Event, session: &str) -> Option<String> {
    let p = &row["payload"];
    let metadata = &p["internal_chat_message_metadata_passthrough"];
    let turn = match (e.kind, p["type"].as_str()?) {
        ("call", "custom_tool_call") if p["name"] == "exec" => &metadata["turn_id"],
        ("command", "custom_tool_call_output") if e.marker.is_some() => &metadata["turn_id"],
        ("command_completion", "item_completed")
            if e.marker.is_some() && hash(p["thread_id"].as_str()?.as_bytes()) == session =>
        {
            &p["turn_id"]
        }
        _ => return None,
    };
    Some(hash(turn.as_str().filter(|v| !v.is_empty())?.as_bytes()))
}

fn codex(row: &Value) -> Result<Vec<Event>> {
    let p = &row["payload"];
    let kind = p["type"].as_str().unwrap_or_default();
    let e = match (row["type"].as_str(), kind) {
        (Some("event_msg"), "task_started") => event("start"),
        (Some("event_msg"), "task_complete") => event("end"),
        (Some("event_msg"), "turn_aborted") => event("interrupt"),
        (Some("event_msg"), "token_count") => {
            let u = &p["info"]["total_token_usage"];
            if !u.is_object() {
                return Ok(vec![]);
            }
            usage(
                event("cumulative_usage"),
                u,
                "cached_input_tokens",
                "cache_write_input_tokens",
            )
        }
        (Some("turn_context"), _) => Event {
            model: label(&p["model"]),
            ..event("context")
        },
        (Some("response_item"), "function_call" | "custom_tool_call") => {
            call(&p["call_id"], &p["name"])?
        }
        (Some("response_item"), "function_call_output" | "custom_tool_call_output") => {
            return codex_output(p);
        }
        _ => return Ok(vec![]),
    };
    Ok(vec![e])
}

fn codex_output(p: &Value) -> Result<Vec<Event>> {
    if p["call_id"].is_null() {
        return Ok(vec![event("unlinked_result")]);
    }
    let mut events = vec![linked("result", &p["call_id"])?];
    for part in p["output"].as_array().into_iter().flatten() {
        if let Some((code, marker)) = receipt(&part["text"]) {
            events.push(Event {
                marker,
                exit: Some(code),
                status: Some(if code == 0 { "ok" } else { "error" }),
                ..linked("command", &p["call_id"])?
            });
        }
    }

    Ok(events)
}
// A command receipt is evidence about that command, not its enclosing script.
fn receipt(text: &Value) -> Option<(i64, Option<String>)> {
    let s = text.as_str()?.trim_start();
    if !s.starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(s).ok()?;
    v["chunk_id"].as_str()?;
    v["wall_time_seconds"].as_f64()?;
    v["output"].as_str()?;
    Some((v["exit_code"].as_i64()?, marker(&v["output"])))
}

fn claude(row: &Value, v2: bool) -> Result<Vec<Event>> {
    let msg = &row["message"];
    let mut out = vec![];
    let assistant = match row["type"].as_str() {
        Some("assistant") => true,
        Some("user") => false,
        _ => return Ok(out),
    };
    let blocks = msg["content"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if assistant && msg["id"].is_string() {
        let mut e = linked("model", &msg["id"])?;
        e.model = label(&msg["model"]);
        out.push(usage(
            e,
            &msg["usage"],
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ));
    } else if !assistant
        && row["isMeta"] != true
        && (msg["content"].is_string()
            || blocks.iter().any(|b| b["type"] == "text")
                && !blocks.iter().any(|b| b["type"] == "tool_result"))
    {
        out.push(event("start"));
    }
    claude_blocks(assistant, blocks, &mut out)?;
    if v2 && !assistant && row["toolUseResult"]["interrupted"] == true {
        mark_interruption(&mut out);
    }
    Ok(out)
}

fn mark_interruption(events: &mut Vec<Event>) {
    events.push(event("tool_interruption"));
    for result in events
        .iter_mut()
        .filter(|e| e.kind == "result" && e.status == Some("ok"))
    {
        result.status = None;
    }
}
fn claude_blocks(assistant: bool, blocks: &[Value], out: &mut Vec<Event>) -> Result<()> {
    for b in blocks {
        match (assistant, b["type"].as_str()) {
            (true, Some("tool_use")) => out.push(call(&b["id"], &b["name"])?),
            (false, Some("tool_result")) => {
                let status = match b.get("is_error") {
                    Some(Value::Bool(true)) => Some("error"),
                    None | Some(Value::Bool(false)) => Some("ok"),
                    _ => None,
                };
                out.push(Event {
                    status,
                    ..linked("result", &b["tool_use_id"])?
                });
            }
            _ => {}
        }
    }

    Ok(())
}
