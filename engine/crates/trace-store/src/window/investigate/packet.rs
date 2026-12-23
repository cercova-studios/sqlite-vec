//! Single-shot evidence, self-contained or locally resolved. Count both copies:
//! structured tool output and the binary delivery to the caller.
use super::{
    Connection, Error, Projection, Result, Value, agent, compact::append_digest, failures, finding,
    invalid, json,
};
use crate::failure_index::MAX_ANCHORS;
use crate::window::{KINDS, STATES, index};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use evidence_ledger::Ledger;
use serde::{Deserialize, Serialize};

const SOURCES: &[&str] = &["codex", "claude-code"];
const COVERAGE: &[&str] = &["complete", "budget", "limit", "satisfied"];
type Citation = (i64, String, i64, i64, i64, String);

#[derive(Serialize, Deserialize, PartialEq)]
struct Finding {
    run: i64,
    anchor: i64,
    harness: String,
    kind: String,
    exit_code: Option<i64>,
    parent_status: String,
    tool: Option<String>,
    journal_sha256: String,
    citations: Vec<Citation>,
}

use super::compact::unsigned as put;
const _: () = assert!(KINDS.len() <= 8 && STATES.len() <= 4);

fn string(out: &mut Vec<u8>, s: &str) {
    put(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

impl Finding {
    fn write(&self, out: &mut Vec<u8>, previous: i64) -> Result<()> {
        let groups = self.citations.chunk_by(|a, b| a.2 == b.2);
        let count = groups.clone().count();
        if !(1..=4).contains(&count) {
            return Err(invalid());
        }
        let flags = index(SOURCES, &self.harness)?
            | (usize::from(self.run != previous) << 1)
            | ((count - 1) << 2)
            | (index(STATES, &self.parent_status)? << 4)
            | (usize::from(self.exit_code.is_some()) << 6)
            | (usize::from(self.tool.is_some()) << 7);
        out.push(flags as u8);
        if self.run != previous {
            put(out, self.run as u64);
            append_digest(out, &self.journal_sha256)?;
        }
        if let Some(exit) = self.exit_code {
            put(out, ((exit << 1) ^ (exit >> 63)) as u64);
        }
        if let Some(tool) = &self.tool {
            string(out, tool);
        }
        let (mut last_id, mut last_line, mut end) = (0, 0, 0);
        for group in groups {
            let (_, _, line, offset, size, digest) = &group[0];
            if *line <= last_line || *offset < end || *size <= 0 {
                return Err(invalid());
            }
            put(out, (line - last_line) as u64);
            put(out, (offset - end) as u64);
            put(out, *size as u64);
            last_line = *line;
            end = offset.checked_add(*size).ok_or_else(invalid)?;
            append_digest(out, digest)?;
            for (i, (id, kind, ..)) in group.iter().enumerate() {
                if *id <= last_id || *id > 200_000 {
                    return Err(invalid());
                }
                let tag = index(KINDS, kind)? as u64 * 2 + u64::from(i + 1 == group.len());
                put(out, ((id - last_id) as u64) << 4 | tag);
                last_id = *id;
            }
        }
        Ok(())
    }
}

/// Local indexes use a fixed bound and require a snapshot.
fn packet_plan(
    scope: &str,
    pin: Option<&str>,
    limit: Option<usize>,
    cap: usize,
) -> Result<Vec<u8>> {
    crate::store::check_scope(scope)?;
    if !(1024..=16384).contains(&cap) {
        return Err(invalid());
    }
    let (tag, limit) = match limit {
        Some(n @ 1..=32) => (b"p1", n),
        None if pin.is_some() => (b"i2", MAX_ANCHORS),
        _ => return Err(invalid()),
    };
    let mut plan = tag.to_vec();
    string(&mut plan, scope);
    plan.push(limit as u8);
    plan.extend_from_slice(&(cap as u16).to_be_bytes());
    if let Some(pin) = pin {
        append_digest(&mut plan, pin)?;
    }
    Ok(plan)
}

fn exhausted() -> Error {
    Error::new(
        "budget_exhausted",
        "Increase the budget to fit the complete exchange",
    )
}

/// One client-side exchange. Supply actual framing lengths and a trusted
/// upper bound for a refusal, including any final error delivery.
pub struct PacketRequest<'a> {
    plan: Vec<u8>,
    scope: &'a str,
    pin: Option<&'a str>,
    limit: Option<usize>,
    cap: usize,
    remaining: usize,
}

impl<'a> PacketRequest<'a> {
    /// Reserve an i2 exchange. Resolve the returned bytes against the exact
    /// journal before using any evidence.
    pub fn admit_local(
        scope: &'a str,
        pin: &'a str,
        cap: usize,
        request_bytes: usize,
        error_bound: usize,
    ) -> Result<Self> {
        Self::reserve(scope, Some(pin), None, cap, request_bytes, error_bound)
    }
    /// Call before writing the CLI argv or MCP request. Do not retry on error.
    pub fn admit(
        scope: &'a str,
        pin: Option<&'a str>,
        limit: usize,
        cap: usize,
        request_bytes: usize,
        error_bound: usize,
    ) -> Result<Self> {
        Self::reserve(scope, pin, Some(limit), cap, request_bytes, error_bound)
    }

    fn reserve(
        scope: &'a str,
        pin: Option<&'a str>,
        limit: Option<usize>,
        cap: usize,
        request_bytes: usize,
        error_bound: usize,
    ) -> Result<Self> {
        let plan = packet_plan(scope, pin, limit, cap)?;
        let remaining = cap
            .checked_sub(plan.len())
            .and_then(|n| n.checked_sub(request_bytes))
            .filter(|n| request_bytes > 0 && error_bound > 0 && *n >= error_bound)
            .ok_or_else(exhausted)?;
        Ok(Self {
            plan,
            scope,
            pin,
            limit,
            cap,
            remaining,
        })
    }

    pub fn plan(&self) -> &[u8] {
        &self.plan
    }

    /// Check a successful result before forwarding its binary delivery.
    /// The host must first check the response envelope and correlate its ID.
    pub fn finish(self, result: &Value, response_bytes: usize) -> Result<Vec<u8>> {
        let text = result[if self.limit.is_none() { "i2" } else { "p1" }]
            .as_str()
            .filter(|s| s.len() <= self.remaining)
            .ok_or_else(invalid)?;
        if result.as_object().is_none_or(|o| o.len() != 1) || response_bytes < text.len() + 9 {
            return Err(invalid());
        }
        let bytes = B64.decode(text).map_err(|_| invalid())?;
        let left = self
            .remaining
            .checked_sub(response_bytes)
            .and_then(|n| n.checked_sub(bytes.len()))
            .ok_or_else(exhausted)?;
        let spent = self.cap - left;
        if let Some(limit) = self.limit {
            self.check_findings(&bytes, limit, spent)?;
        } else {
            let page = local_header(&bytes)?;
            if page.scope != self.scope
                || Some(page.pin.as_str()) != self.pin
                || page.spent != spent
            {
                return Err(invalid());
            }
        }
        Ok(bytes)
    }

    fn check_findings(&self, bytes: &[u8], limit: usize, spent: usize) -> Result<()> {
        let page = decode_packet(bytes)?;
        if page["scope"] != self.scope
            || self.pin.is_some_and(|pin| page["source_sha256"] != pin)
            || page["spent"] != spent
            || page["findings"].as_array().is_none_or(|v| v.len() > limit)
        {
            return Err(invalid());
        }
        Ok(())
    }
}

fn width(n: usize) -> usize {
    9 + (n * 8).div_ceil(6) // {"p1":"..."}
}

// Charge the encoded response and the binary delivery. Skips must leave
// the previous run unchanged because the next digest depends on it.
fn append_if_fits(
    bytes: &mut Vec<u8>,
    item: &Finding,
    previous: Option<&Finding>,
    remaining: usize,
) -> Result<bool> {
    let start = bytes.len();
    item.write(bytes, previous.map_or(0, |p| p.run))?;
    if bytes.len() + width(bytes.len()) > remaining {
        bytes.truncate(start);
        return Ok(false);
    }
    let mut check = Reader(&bytes[start..]);
    if check.finding(previous)? != *item || !check.0.is_empty() {
        return Err(invalid());
    }
    Ok(true)
}

pub(super) fn collect(
    db: &Connection,
    ctx: &Value,
    pin: Option<&str>,
    cap: usize,
    limit: usize,
    host: &super::Investigation,
) -> Result<Value> {
    let overhead = host.overhead;
    let adaptive = host.selection == super::Selection::Chains;
    let scope = ctx["scope"].as_str().ok_or_else(invalid)?;
    let snapshot = ctx["source_sha256"].as_str().ok_or_else(invalid)?;
    let plan = packet_plan(scope, pin, Some(limit), cap)?.len();
    let remaining = cap
        .checked_sub(plan)
        .and_then(|b| b.checked_sub(overhead))
        .ok_or_else(exhausted)?;
    let mut bytes = b"p1\0\0\0".to_vec();
    string(&mut bytes, scope);
    append_digest(&mut bytes, snapshot)?;
    let mut stmt = failures(db, host.selection != super::Selection::Oldest)?;
    let mut rows = stmt.query([0, 0, limit as i64 + 1])?;
    let mut previous: Option<Finding> = None;
    let mut count = 0;
    let mut stop = None;
    for examined in 0..=limit {
        let Some(row) = rows.next()? else { break };
        if examined == limit {
            stop.get_or_insert(2);
            break;
        }
        let run = row.get(0)?;
        let value = finding(db, row, run, row.get(1)?, &mut Projection::default())?;
        let item: Finding = serde_json::from_value(value).map_err(|_| invalid())?;
        // The linked-first query groups all linked failures before singletons.
        // Only a verified, delivered chain can satisfy this policy.
        if adaptive
            && item.citations.len() == 1
            && previous.as_ref().is_some_and(|p| p.citations.len() > 1)
        {
            stop.get_or_insert(3);
            break;
        }
        if !append_if_fits(&mut bytes, &item, previous.as_ref(), remaining)? {
            stop = Some(1);
            // Flags, three record varints, a digest and an observation tag.
            let minimum = bytes.len() + 1 + 3 + 32 + 1;
            if adaptive && minimum + width(minimum) <= remaining {
                continue;
            }
            break;
        }
        previous = Some(item);
        count += 1;
    }
    bytes[4] = stop.unwrap_or(0) | (count as u8) << 2;
    finish_packet("p1", bytes, snapshot, cap, plan, overhead)
}

fn finish_packet(
    key: &str,
    mut bytes: Vec<u8>,
    snapshot: &str,
    cap: usize,
    plan: usize,
    overhead: usize,
) -> Result<Value> {
    let delivered = bytes.len();
    let mut ledger =
        Ledger::new(snapshot, &[], false, cap, plan, delivered).map_err(|_| exhausted())?;
    let wire = overhead
        .checked_add(width(delivered))
        .ok_or_else(exhausted)?;
    ledger.admit(wire).map_err(|_| exhausted())?;
    ledger
        .settle(snapshot, wire, &[])
        .map_err(|_| exhausted())?;
    let (spent, _) = ledger.finish(delivered).map_err(|_| exhausted())?;
    bytes[2..4].copy_from_slice(&(spent as u16).to_be_bytes());
    let result = json!({(key):B64.encode(bytes)});
    if result.to_string().len() != width(delivered) {
        return Err(invalid());
    }
    Ok(result)
}

pub(super) fn local(
    db: &Connection,
    ctx: &Value,
    pin: Option<&str>,
    cap: usize,
    overhead: usize,
) -> Result<Value> {
    let pin = pin.ok_or_else(|| Error::invalid("Pin the local index snapshot"))?;
    let scope = ctx["scope"].as_str().ok_or_else(invalid)?;
    let plan = packet_plan(scope, Some(pin), None, cap)?.len();
    let (harness, journal):(String,String) = db.query_row(
        "SELECT harness,source_sha256 FROM sessions WHERE run=1 AND NOT EXISTS(SELECT 1 FROM sessions WHERE run<>1)",
        [], |row| Ok((row.get(0)?,row.get(1)?))
    ).map_err(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => Error::invalid("Use local with one journal"),
        other => other.into(),
    })?;
    let mut bytes = b"i2\0\0\0\0".to_vec();
    string(&mut bytes, scope);
    append_digest(&mut bytes, pin)?;
    bytes.push(index(SOURCES, &harness)? as u8);
    let start = bytes.len();
    append_digest(&mut bytes, &journal)?;
    let mut projection = Projection {
        index: Some(super::compact::Index::default()),
        ..Default::default()
    };
    let mut stmt = failures(db, false)?;
    let mut rows = stmt.query([0, 0, MAX_ANCHORS as i64 + 1])?;
    while let Some(row) = rows.next()? {
        if bytes[5] as usize == MAX_ANCHORS {
            bytes[4] = 2;
            break;
        }
        let item = finding(db, row, 1, row.get(1)?, &mut projection)?;
        let data = B64
            .decode(item["i1"][2].as_str().ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        let n = start + data.len();
        if plan + n + width(n) > cap.saturating_sub(overhead) {
            bytes[4] = 1;
            break;
        }
        bytes.truncate(start);
        bytes.extend(data);
        bytes[5] += 1;
    }
    finish_packet("i2", bytes, pin, cap, plan, overhead)
}

struct LocalHeader<'a> {
    scope: String,
    pin: String,
    spent: usize,
    coverage: &'static str,
    count: usize,
    source: u8,
    data: &'a [u8],
}

fn local_header(raw: &[u8]) -> Result<LocalHeader<'_>> {
    let mut r = Reader(raw.strip_prefix(b"i2").ok_or_else(invalid)?);
    let spent = u16::from_be_bytes(r.take(2)?.try_into().map_err(|_| invalid())?) as usize;
    let coverage = *COVERAGE[..3]
        .get(r.take(1)?[0] as usize)
        .ok_or_else(invalid)?;
    let count = r.take(1)?[0] as usize;
    let scope = r.text()?;
    crate::store::check_scope(&scope)?;
    let pin = r.digest()?;
    let source = r.take(1)?[0];
    if raw.len() > 16384
        || !(raw.len() + width(raw.len())..=16384).contains(&spent)
        || source as usize >= SOURCES.len()
        || count > MAX_ANCHORS
        || (coverage == "limit" && count != MAX_ANCHORS)
        || (count == 0 && r.0.len() != 32)
        || (count > 0 && r.0.len() <= 64)
    {
        return Err(invalid());
    }
    Ok(LocalHeader {
        scope,
        pin,
        spent,
        coverage,
        count,
        source,
        data: r.0,
    })
}

/// Resolve a trusted single-run i2 delivery after PacketRequest::finish.
pub fn resolve_local(raw: &[u8], journal: &[u8]) -> Result<Value> {
    let h = local_header(raw)?;
    let findings = if h.count == 0 {
        if crate::encoding::hash(journal) != Reader(h.data).digest()? {
            return Err(invalid());
        }
        Vec::new()
    } else {
        crate::resolve_index(&json!({"i1":[1,h.source,B64.encode(h.data)]}), journal)?
    };
    if findings.len() != h.count {
        return Err(invalid());
    }
    Ok(
        json!({"version":agent::VERSION,"scope":h.scope,"source_sha256":h.pin,"spent":h.spent,
        "coverage":h.coverage,"next_cursor":null,"recovery":"unknown","findings":findings}),
    )
}

struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let (bytes, tail) = self.0.split_at_checked(n).ok_or_else(invalid)?;
        self.0 = tail;
        Ok(bytes)
    }
    fn number(&mut self) -> Result<u64> {
        let mut n = 0;
        for shift in (0..64).step_by(7) {
            let b = self.take(1)?[0];
            if (shift == 63 && b > 1) || (shift != 0 && b == 0) {
                return Err(invalid());
            }
            n |= u64::from(b & 127) << shift;
            if b < 128 {
                return Ok(n);
            }
        }
        Err(invalid())
    }
    fn integer(&mut self) -> Result<i64> {
        self.number()?.try_into().map_err(|_| invalid())
    }
    fn text(&mut self) -> Result<String> {
        let len = usize::try_from(self.number()?).map_err(|_| invalid())?;
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| invalid())
    }
    fn digest(&mut self) -> Result<String> {
        use std::fmt::Write;
        let mut text = String::with_capacity(64);
        for b in self.take(32)? {
            write!(text, "{b:02x}").map_err(|_| invalid())?;
        }
        Ok(text)
    }
    fn citations(&mut self, count: u8) -> Result<Vec<Citation>> {
        let mut rows = Vec::new();
        let (mut last_id, mut last_line, mut end) = (0i64, 0i64, 0i64);
        for _ in 0..count {
            let line = last_line.checked_add(self.integer()?).ok_or_else(invalid)?;
            let offset = end.checked_add(self.integer()?).ok_or_else(invalid)?;
            let size = self.integer()?;
            if line <= last_line || size == 0 {
                return Err(invalid());
            }
            last_line = line;
            end = offset.checked_add(size).ok_or_else(invalid)?;
            let digest = self.digest()?;
            loop {
                let v = self.integer()?;
                let id = last_id.checked_add(v >> 4).ok_or_else(invalid)?;
                if id <= last_id || id > 200_000 || rows.len() == 4 {
                    return Err(invalid());
                }
                let kind = *KINDS.get(((v >> 1) & 7) as usize).ok_or_else(invalid)?;
                rows.push((id, kind.to_owned(), line, offset, size, digest.clone()));
                last_id = id;
                if v & 1 == 1 {
                    break;
                }
            }
        }
        Ok(rows)
    }
    fn finding(&mut self, prev: Option<&Finding>) -> Result<Finding> {
        let flags = self.take(1)?[0];
        let harness = SOURCES[(flags & 1) as usize];
        let (run, journal_sha256) = if flags & 2 != 0 {
            (self.integer()?, self.digest()?)
        } else {
            let f = prev.filter(|p| p.harness == harness).ok_or_else(invalid)?;
            (f.run, f.journal_sha256.clone())
        };
        let parent_status = STATES
            .get(((flags >> 4) & 3) as usize)
            .ok_or_else(invalid)?;
        let exit_code = if flags & 64 != 0 {
            let n = self.number()?;
            Some((n >> 1) as i64 ^ -((n & 1) as i64))
        } else {
            None
        };
        let tool = if flags & 128 != 0 {
            Some(self.text()?)
        } else {
            None
        };
        let citations = self.citations(1 + ((flags >> 2) & 3))?;
        let kinds = citations.iter().map(|r| r.1.as_str()).collect::<Vec<_>>();
        let at = match (harness, kinds.as_slice(), *parent_status) {
            ("codex", ["command_completion"], "unknown") => 0,
            ("codex", ["call", "command_completion", "result", "command"], "unknown")
            | ("codex", ["call", "mcp_completion", "result"], "error")
            | ("claude-code", ["call", "result"], "error") => 1,
            _ => return Err(invalid()),
        };
        if run < 1 {
            return Err(invalid());
        }
        Ok(Finding {
            run,
            anchor: citations[at].0,
            harness: harness.into(),
            kind: citations[at].1.clone(),
            parent_status: (*parent_status).into(),
            tool,
            journal_sha256,
            exit_code,
            citations,
        })
    }
}

/// Decode the final binary delivery without a store or journal. Check the
/// trusted server, scope, snapshot and actual transfer cost separately.
pub fn decode_packet(raw: &[u8]) -> Result<Value> {
    let mut reader = Reader(raw.strip_prefix(b"p1").ok_or_else(invalid)?);
    let spent = u16::from_be_bytes(reader.take(2)?.try_into().map_err(|_| invalid())?);
    if raw.len() > 16384
        || !(raw.len() + 9 + (raw.len() * 8).div_ceil(6)..=16384).contains(&usize::from(spent))
    {
        return Err(invalid());
    }
    let header = reader.take(1)?[0];
    let coverage = COVERAGE.get((header & 3) as usize).ok_or_else(invalid)?;
    let scope = reader.text()?;
    crate::store::check_scope(&scope)?;
    let pin = reader.digest()?;
    let mut findings = Vec::new();
    while !reader.0.is_empty() {
        if findings.len() == 32 {
            return Err(invalid());
        }
        findings.push(reader.finding(findings.last())?);
    }
    if findings.len() != usize::from(header >> 2)
        || (*coverage == "satisfied"
            && (findings.is_empty() || findings.iter().any(|f| f.citations.len() < 2)))
    {
        return Err(invalid());
    }
    Ok(
        json!({"version":agent::VERSION,"scope":scope,"source_sha256":pin,"recovery":"unknown",
        "coverage":coverage,"next_cursor":null,"findings":findings,"spent":spent}),
    )
}
