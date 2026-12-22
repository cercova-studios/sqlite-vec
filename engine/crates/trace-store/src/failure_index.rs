//! Expand a trusted server's i1 run from the exact local journal prefix.
use crate::{Error, Harness, Result, encoding::hash};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub(crate) const MAX_ANCHORS: usize = 128;

fn invalid() -> Error {
    Error::new(
        "invalid_evidence",
        "Check the failure index and exact journal prefix",
    )
}

fn unsigned(bytes: &mut &[u8]) -> Result<i64> {
    let mut n = 0;
    for shift in [0, 7, 14] {
        let (b, tail) = bytes.split_first().ok_or_else(invalid)?;
        *bytes = tail;
        n |= i64::from(b & 127) << shift;
        if b & 128 == 0 && (shift == 0 || *b != 0) {
            return Ok(n);
        }
    }
    Err(invalid())
}

fn chains(mut bytes: &[u8]) -> Result<Vec<(i64, Vec<i64>)>> {
    let mut entries = Vec::new();
    let mut anchor = 0;
    while !bytes.is_empty() {
        let tag = unsigned(&mut bytes)?;
        if tag < 4 || entries.len() == MAX_ANCHORS {
            return Err(invalid());
        }
        anchor += tag >> 2;
        let mut ids = vec![anchor];
        for _ in 0..(tag & 3) {
            let d = unsigned(&mut bytes)?;
            ids.push(anchor + ((d >> 1) ^ -(d & 1)));
        }
        if ids[1..].windows(2).any(|w| w[0] >= w[1]) || ids[1..].contains(&anchor) {
            return Err(invalid());
        }
        ids.sort_unstable();
        entries.push((anchor, ids));
    }
    Ok(entries)
}

fn unpack(item: &Value) -> Result<(i64, Harness, Vec<u8>)> {
    let [run, code, data] = item["i1"].as_array().ok_or_else(invalid)?.as_slice() else {
        return Err(invalid());
    };
    let run = run.as_i64().filter(|n| *n > 0).ok_or_else(invalid)?;
    let harness = match code.as_u64() {
        Some(0) => Harness::Codex,
        Some(1) => Harness::ClaudeCode,
        _ => return Err(invalid()),
    };
    let text = data
        .as_str()
        .filter(|s| s.len() <= 16384)
        .ok_or_else(invalid)?;
    let buf = URL_SAFE_NO_PAD.decode(text).map_err(|_| invalid())?;
    if buf.len() <= 64 || item.as_object().is_none_or(|v| v.len() != 1) {
        return Err(invalid());
    }
    Ok((run, harness, buf))
}

/// Restore one i1 item to named findings. The caller checks the page scope,
/// snapshot and coverage separately. A digest verifies equality, not authorship.
pub fn resolve_index(item: &Value, journal: &[u8]) -> Result<Vec<Value>> {
    let (run, harness, buf) = unpack(item)?;
    let journal_hash = Sha256::digest(journal);
    if journal_hash[..] != buf[..32] {
        return Err(invalid());
    }
    let entries = chains(&buf[64..])?;
    let pin = format!("{journal_hash:x}");
    let mut wanted: BTreeMap<_, _> = entries
        .iter()
        .flat_map(|(_, ids)| ids.iter().map(|&id| (id, None)))
        .collect();
    let mut id = 0;
    let mut offset = 0;
    let last = *wanted.keys().next_back().ok_or_else(invalid)?;
    for (i, line) in journal.split_inclusive(|&b| b == b'\n').enumerate() {
        if id >= last {
            break;
        }
        let row = serde_json::from_slice(line).map_err(|_| invalid())?;
        for event in harness.decode(&row, true)? {
            id += 1;
            if let Some(slot) = wanted.get_mut(&id) {
                let citation = json!([id, event.kind, i + 1, offset, line.len(), hash(line)]);
                *slot = Some((event, citation));
            }
        }
        offset += line.len();
    }
    let get = |id: &i64| wanted.get(id).and_then(Option::as_ref).ok_or_else(invalid);
    let mut digest = Sha256::new();
    let mut findings = Vec::new();
    for (anchor, ids) in entries {
        let event = &get(&anchor)?.0;
        if event.status != Some("error") {
            return Err(invalid());
        }
        let command = event.kind == "command_completion";
        let tool = if command {
            None
        } else {
            get(&ids[0])?.0.tool.as_ref()
        };
        let citations = ids
            .iter()
            .map(|id| get(id).map(|e| &e.1))
            .collect::<Result<Vec<_>>>()?;
        let f = json!({"run":run,"anchor":anchor,"harness":harness.name(),"kind":event.kind,"exit_code":event.exit,
            "parent_status":if command {"unknown"} else {"error"},"tool":tool,"journal_sha256":pin,"citations":citations});
        digest.update(f.to_string());
        findings.push(f);
    }
    if digest.finalize()[..] != buf[32..64] {
        return Err(invalid());
    }
    Ok(findings)
}
