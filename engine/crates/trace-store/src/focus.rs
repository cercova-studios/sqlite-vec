//! Recipient-side projection. Only the verified prefix can supply a service label.
use crate::{Error, Result, parse_json, resolve_local};
use serde_json::{Value, json};
use std::collections::BTreeSet;

enum Target<'a> {
    Anchor(i64),
    Tool(&'a str),
    Services(BTreeSet<&'a str>),
}

// These forms ask only for exit codes. Never strip constraints from an
// unfamiliar question and pretend a narrower query was requested.
fn services(text: &str) -> Option<&str> {
    if let Some(names) = text.strip_prefix("service:") {
        return Some(names);
    }
    if let Some(body) = text.strip_prefix("Report ") {
        let body = body.strip_prefix("the ").unwrap_or(body);
        return body
            .strip_prefix("exit code for ")
            .or_else(|| body.strip_prefix("exit codes for "))?
            .strip_suffix(" as a JSON map from service to code.");
    }
    for prefix in [
        "Give a JSON map from service to exit code for ",
        "Provide a JSON map from service to exit code for ",
        "Return a JSON map of service names to exit codes for ",
    ] {
        if let Some(body) = text.strip_prefix(prefix) {
            return body.strip_suffix('.');
        }
    }
    let body = text
        .strip_prefix("What ")
        .or_else(|| text.strip_prefix("Which "))?;
    let names = body
        .strip_prefix("exit code did ")
        .or_else(|| body.strip_prefix("exit codes did "))?;
    names
        .strip_suffix(" return? Give a JSON map from service to code.")
        .or_else(|| names.strip_suffix(" return? Use a JSON map from service to code."))
}

fn target(text: &str) -> Option<Target<'_>> {
    if let Some(id) = text.strip_prefix("anchor:") {
        let n = id.parse::<i64>().ok()?;
        return (n > 0 && id == n.to_string()).then_some(Target::Anchor(n));
    }
    if let Some(name) = text.strip_prefix("tool:") {
        return (!name.is_empty() && !name.contains(char::is_whitespace))
            .then_some(Target::Tool(name));
    }
    let mut names = BTreeSet::new();
    for name in services(text)?.split(" and ") {
        if !name.starts_with(|c: char| c.is_ascii_lowercase())
            || !name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
            || !names.insert(name)
        {
            return None;
        }
    }
    Some(Target::Services(names))
}

fn command_service(f: &Value, journal: &[u8]) -> Result<Option<String>> {
    if f["kind"] != "command_completion" {
        return Ok(None);
    }
    // resolve_local generated these coordinates from this exact slice.
    let invalid = || Error::new("invalid_evidence", "Missing command citation");
    let row = f["citations"]
        .as_array()
        .and_then(|rs| rs.iter().find(|r| r[0] == f["anchor"]))
        .ok_or_else(invalid)?;
    let start = row[3].as_u64().ok_or_else(invalid)? as usize;
    let size = row[4].as_u64().ok_or_else(invalid)? as usize;
    let line = journal
        .get(start..)
        .and_then(|s| s.get(..size))
        .ok_or_else(invalid)?;
    let event = parse_json(line)?;
    Ok(event["payload"]["item"]["service"]
        .as_str()
        .map(str::to_owned))
}

/// Filter an admitted i2 delivery locally, preserving transport coverage.
/// Unknown questions retain the full page. Repeated services cannot
/// establish a unique exit code even when the first match looks sufficient.
pub fn focus_local(
    raw: &[u8],
    journal: &[u8],
    scope: &str,
    pin: &str,
    question: &str,
) -> Result<Value> {
    if question.is_empty() || question.len() > 4096 {
        return Err(Error::invalid("Use a question of 1 to 4096 bytes"));
    }
    let mut page = resolve_local(raw, journal)?;
    if page["scope"] != scope || page["source_sha256"] != pin {
        return Err(Error::new(
            "stale_snapshot",
            "Check the scope and snapshot before filtering",
        ));
    }
    let complete = page["coverage"] == "complete";
    let items = page["findings"]
        .as_array_mut()
        .ok_or_else(|| Error::invalid("Expected a findings array"))?;
    let available = items.len();
    let status = match target(question) {
        None => "unsupported",
        Some(Target::Anchor(id)) => {
            items.retain(|f| f["anchor"] == id);
            if items.is_empty() {
                "partial"
            } else {
                "covered"
            }
        }
        Some(Target::Tool(tool)) => {
            items.retain(|f| f["tool"] == tool);
            if !complete || items.is_empty() {
                "partial"
            } else {
                "covered"
            }
        }
        Some(Target::Services(names)) => filter_services(items, journal, &names, complete)?,
    };
    page["available"] = json!(available);
    page["question_coverage"] = json!(status);
    Ok(page)
}

fn filter_services(
    items: &mut Vec<Value>,
    journal: &[u8],
    names: &BTreeSet<&str>,
    complete: bool,
) -> Result<&'static str> {
    let mut seen = BTreeSet::new();
    let mut duplicate = false;
    let mut selected = Vec::new();
    for mut item in items.drain(..) {
        let Some(name) = command_service(&item, journal)? else {
            continue;
        };
        if !names.contains(name.as_str()) {
            continue;
        }
        duplicate |= !seen.insert(name.clone());
        item["service"] = json!(name);
        selected.push(item);
    }
    *items = selected;
    Ok(if duplicate {
        "ambiguous"
    } else if complete && seen.len() == names.len() && items.iter().all(|f| f["exit_code"].is_i64())
    {
        "covered"
    } else {
        "partial"
    })
}
