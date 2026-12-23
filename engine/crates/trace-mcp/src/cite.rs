//! Citation wire. Only the server supplies the frame accounting fields.
//! A successful response always represents complete coverage.
use super::invalid;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use rmcp::{ErrorData, model::JsonObject};
use serde_json::{Value, json};
use trace_store::{KINDS, LINKED, STATES};
// Bits 6 and 7 carry the exit flag and record end, so codes must fit in six bits.
const _: () = assert!(LINKED * 2 <= 64);

fn malformed() -> ErrorData {
    invalid("Use a canonical citation request for the configured scope")
}

// Positive run and anchor fit signed SQLite integers. Reject overlong forms.
fn number(input: &mut &[u8]) -> Result<u64, ErrorData> {
    let mut n = 0;
    for shift in (0..63).step_by(7) {
        let (&byte, rest) = input.split_first().ok_or_else(malformed)?;
        *input = rest;
        n |= u64::from(byte & 127) << shift;
        if byte < 128 {
            if byte == 0 && shift != 0 {
                return Err(malformed());
            }
            return Ok(n);
        }
    }
    Err(malformed())
}

pub(super) struct Request {
    pub bytes: usize,
    /// Includes both client boundaries and the entire framed exchange.
    pub cap: usize,
    packed: Option<Packed>,
}

struct Packed {
    version: &'static str,
    request_len: usize,
    ids: Vec<u8>,
}

impl Packed {
    fn client_bytes(&self, records: usize) -> usize {
        // Delivery embeds the two-byte request length, request and records.
        let delivery = 2 + self.request_len + records;
        let width = |n: usize| match self.version {
            "v3" => 9 + (n * 8).div_ceil(6), // {"v3":"<unpadded base64url>"}
            _ => 2 + n,                      // v2 binary length prefix
        };
        width(self.request_len) + width(delivery)
    }
}

/// The largest window budget. The checked window stays in this process, so
/// its verbose JSON size must not consume the client's transfer cap.
const WINDOW_BUDGET: usize = 16384;

pub(super) fn unpack(args: &mut JsonObject, scope: &str) -> Result<Request, ErrorData> {
    let bytes = args
        .get("_frame")
        .and_then(Value::as_u64)
        .ok_or_else(malformed)?;
    let version = ["v1", "v2", "v3"]
        .into_iter()
        .find(|key| args.contains_key(*key))
        .ok_or_else(malformed)?;
    let text = args
        .get(version)
        .and_then(Value::as_str)
        .filter(|t| t.len() <= if version == "v1" { 1024 } else { 8192 })
        .ok_or_else(malformed)?;
    let raw = B64.decode(text).map_err(|_| malformed())?;
    let (pin, mut input) = raw.split_at_checked(32).ok_or_else(malformed)?;
    let run = number(&mut input)?;
    let anchor = number(&mut input)?;
    let extra = number(&mut input)?;
    let packed = if version != "v1" {
        let (length, rest) = input.split_first_chunk::<2>().ok_or_else(malformed)?;
        let (name, ids) = rest
            .split_at_checked(u16::from_be_bytes(*length) as usize)
            .ok_or_else(malformed)?;
        input = name;
        if ids.is_empty() || ids.len() > 512 * 9 {
            return Err(malformed());
        }
        Some(Packed {
            version,
            request_len: raw.len(),
            ids: ids.to_vec(),
        })
    } else {
        None
    };
    if input != scope.as_bytes() || run == 0 || anchor == 0 || extra > 15360 {
        return Err(malformed());
    }
    use std::fmt::Write;
    let mut snapshot = String::with_capacity(64);
    for b in pin {
        write!(snapshot, "{b:02x}").map_err(|_| malformed())?;
    }
    args.clear();
    args.insert("snapshot".into(), json!(snapshot));
    args.insert("run".into(), json!(run));
    args.insert("id".into(), json!(anchor));
    args.insert("budget".into(), json!(WINDOW_BUDGET));
    Ok(Request {
        bytes: bytes as usize,
        cap: 1024 + extra as usize,
        packed,
    })
}

fn write(out: &mut Vec<u8>, mut n: u64) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

fn digest(out: &mut Vec<u8>, text: &str) -> Result<(), ErrorData> {
    if text.len() != 64 || !text.is_ascii() {
        return Err(malformed());
    }
    for i in (0..64).step_by(2) {
        out.push(u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| malformed())?);
    }
    Ok(())
}

fn code(value: &str, values: &[&str]) -> Result<u8, ErrorData> {
    values
        .iter()
        .position(|s| *s == value)
        .map(|i| i as u8)
        .ok_or_else(malformed)
}

type Record = (
    u64,
    u64,
    u64,
    String,
    Vec<(u64, String, String, Option<i64>)>,
);

// A record starts with explicit coordinates unless it follows its predecessor
// in all three dimensions. A tag terminates each group, including singletons.
pub(super) fn pack(mut p: Value, request: Request) -> Result<(Value, usize), ErrorData> {
    if p["coverage"] != "complete" {
        return Err(invalid("Incomplete evidence. Inspect trace_window"));
    }
    let parent = code(p["parent_status"].as_str().ok_or_else(malformed)?, STATES)?;
    let harness = code(
        p["harness"].as_str().ok_or_else(malformed)?,
        &["codex", "claude-code"],
    )?;
    let records: Vec<Record> =
        serde_json::from_value(p["members"].take()).map_err(|_| malformed())?;
    if !(1..=4).contains(&records.len()) {
        return Err(malformed());
    }
    let linked = p["linked_ids"].as_array().ok_or_else(malformed)?;
    let mut out = vec![parent | harness << 2];
    let mut rows = Vec::new();
    let mut ids = Vec::new();
    let mut encoded_ids = Vec::new();
    let mut next = None;
    for (index, (line, offset, size, hash, events)) in records.iter().enumerate() {
        let first = events.first().ok_or_else(malformed)?.0;
        if next != Some((*line, *offset, first)) {
            out[0] |= 8 << index;
            for n in [*line, *offset, first] {
                write(&mut out, n);
            }
        }
        next = Some((line + 1, offset + size, first + events.len() as u64));
        write(&mut out, *size);
        digest(&mut out, hash)?;
        for (i, (id, kind, state, exit)) in events.iter().enumerate() {
            if request.packed.is_some() {
                write(&mut encoded_ids, *id);
            } else {
                ids.push(*id);
                rows.push((id, kind, line, offset, size, hash));
            }
            let mut tag = code(kind, KINDS)? * 3 + code(state, STATES)?;
            if linked.iter().any(|x| x == id) {
                tag += LINKED as u8;
            }
            if i + 1 == events.len() {
                tag |= 128;
            }
            if let Some(n) = exit {
                out.push(tag | 64);
                write(&mut out, ((n << 1) ^ (n >> 63)) as u64);
            } else {
                out.push(tag);
            }
        }
    }
    if let Some(packed) = request.packed {
        if encoded_ids != packed.ids {
            return Err(malformed());
        }
        let client = packed.client_bytes(out.len());
        return Ok((json!({(packed.version):B64.encode(out)}), client));
    }
    let outer = json!({"snapshot":p["source_sha256"],"scope":p["scope"],"run":p["run"],"ids":ids,"anchor":p["anchor"],"budget":request.cap});
    let delivery =
        json!({"scope":p["scope"],"snapshot":p["source_sha256"],"run":p["run"],"citations":rows});
    Ok((
        json!({"v1":B64.encode(out)}),
        outer.to_string().len() + delivery.to_string().len(),
    ))
}
