//! Snapshot-local evidence. Reapply the ingest predicates to the indexed
//! observations before packing. A citation is not a fresh read of the journal.
use crate::{Error, Result, agent};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

pub(crate) mod investigate;

fn invalid() -> Error {
    Error::new(
        "invalid_evidence",
        "Evidence is inconsistent or ambiguous. Check the original journal",
    )
}

struct Chain {
    ids: Vec<i64>,
    parent: String,
    missing: bool,
}

fn nested(db: &Connection, run: i64, id: i64) -> Result<Chain> {
    // Require the materialized edge and its independent marker/receipt witnesses.
    let sql=concat!("WITH verified(run,p,c,r,q) AS (",include_str!("link_nested.sql"),
        ") SELECT p,c,r,q FROM verified v JOIN nested_calls n USING(run)
        WHERE c=?2 AND n.child_id=c AND n.parent_id=p AND n.result_id=r AND n.receipt_id=q AND r<q
        AND EXISTS (SELECT 1 FROM events WHERE run=v.run AND id=q AND kind='command'
                    AND status=CASE WHEN exit_code=0 THEN 'ok' ELSE 'error' END)
        AND NOT EXISTS (SELECT 1 FROM events WHERE run=v.run AND id IN (p,r) AND status IS NOT NULL)
        AND NOT EXISTS (SELECT 1 FROM events e JOIN events a ON a.run=e.run AND a.link=e.link
          WHERE a.run=v.run AND a.id=p AND e.kind IN ('mcp_completion','command_completion','file_completion'))");
    let ids = db
        .prepare_cached(sql)?
        .query_row([run, id], |r| {
            Ok(vec![r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?])
        })
        .optional()?
        .ok_or_else(invalid)?;
    Ok(Chain {
        ids,
        parent: "unknown".into(),
        missing: false,
    })
}

fn direct(db: &Connection, run: i64, id: i64, harness: &str) -> Result<Chain> {
    // Sort the matching links, not the session. Unary + prevents SQLite
    // choosing a run-wide primary key scan to satisfy the ORDER BY.
    let mut stmt = db.prepare_cached(
        "SELECT id,kind,status FROM events
        WHERE run=?1 AND link=(SELECT link FROM events WHERE run=?1 AND id=?2)
        AND kind IN ('call','result','mcp_completion','file_completion','command_completion')
        ORDER BY +id LIMIT 4",
    )?;
    let mut rows = stmt.query([run, id])?;
    let mut ids = Vec::new();
    let mut kinds = Vec::new();
    let mut parent = None;
    while let Some(row) = rows.next()? {
        ids.push(row.get(0)?);
        let kind: String = row.get(1)?;
        // File changes have no independent completion witness (unlike MCP's
        // signature and turn keys), so a well-formed chain is unsupported.
        if kind == "file_completion" {
            return Err(Error::new(
                "unsupported_evidence",
                "No verified link policy covers file changes. Use fetch or query",
            ));
        }
        if let Some(status) = row.get::<_, Option<String>>(2)?
            && (!matches!(
                (harness, kind.as_str()),
                ("claude-code", "result") | ("codex", "mcp_completion")
            ) || parent.replace(status).is_some())
        {
            return Err(invalid());
        }
        kinds.push(kind);
    }
    let kinds = kinds.iter().map(String::as_str).collect::<Vec<_>>();
    let missing = match kinds.as_slice() {
        ["call"] => true,
        ["call", "result"] => false,
        ["call", "mcp_completion", "result"] if harness == "codex" => {
            let valid: bool = db
                .prepare_cached(concat!(
                    "WITH verified(run,link,c,m,r) AS (",
                    include_str!("link_mcp.sql"),
                    ") SELECT EXISTS(SELECT 1 FROM verified JOIN mcp_links USING(run,link)
                 WHERE c=?3 AND c=call_id AND m=completion_id AND r=result_id)"
                ))?
                .query_row([run, 0, ids[0]], |r| r.get(0))?;
            if !valid {
                return Err(invalid());
            }
            false
        }
        _ => return Err(invalid()),
    };
    Ok(Chain {
        ids,
        parent: parent.unwrap_or_else(|| "unknown".into()),
        missing,
    })
}

type Observation = (i64, String, String, Option<i64>);
pub(super) type Record = (i64, i64, i64, String, Vec<Observation>);

fn validate_record(
    line: i64,
    off: i64,
    size: i64,
    hash: &str,
    obs: &Observation,
    lines: i64,
    bytes: i64,
) -> Result<()> {
    if obs.0 <= 0 || !KINDS.contains(&obs.1.as_str()) || !STATES.contains(&obs.2.as_str()) {
        return Err(invalid());
    }
    if !(1..=lines).contains(&line)
        || off < 0
        || size <= 0
        || off.checked_add(size).is_none_or(|end| end > bytes)
        || hash.len() != 64
        || !hash
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Err(invalid());
    }

    Ok(())
}

fn records(
    db: &Connection,
    run: i64,
    chain: &Chain,
    lines: i64,
    bytes: i64,
    index: Option<&mut crate::record_index::RecordIndex>,
) -> Result<Vec<Record>> {
    let boundaries = match index {
        Some(index) => index.get(db, run)?,
        None => None,
    };
    if let Some(bits) = boundaries {
        let mut stmt = db.prepare_cached(
            "WITH ranges(lo,hi) AS (VALUES (?2,?3),(?4,?5),(?6,?7),(?8,?9))
            SELECT line,offset,size,digest,id,kind,coalesce(status,'unknown'),exit_code
            FROM ranges CROSS JOIN events WHERE run=?1 AND id BETWEEN lo AND hi
            ORDER BY +id LIMIT 513",
        )?;
        return collect_records(
            stmt.query(bits.ranges(run, &chain.ids)?)?,
            chain,
            lines,
            bytes,
        );
    }
    // At most four selected records. Bound allocation even for a very wide
    // message. Array position is the observation ordinal within the record.
    let mut stmt = db.prepare_cached(
        "SELECT line,offset,size,digest,id,kind,coalesce(status,'unknown'),exit_code
        FROM events WHERE run=?1 AND line IN
        (SELECT line FROM events WHERE run=?1 AND id IN (?2,?3,?4,?5)) ORDER BY +id LIMIT 513",
    )?;
    let mut args = [run, 0, 0, 0, 0];
    args[1..=chain.ids.len()].copy_from_slice(&chain.ids);
    collect_records(stmt.query(args)?, chain, lines, bytes)
}
fn collect_records(
    mut rows: rusqlite::Rows<'_>,
    chain: &Chain,
    lines: i64,
    bytes: i64,
) -> Result<Vec<Record>> {
    let mut groups: Vec<Record> = Vec::new();
    let mut remaining = chain.ids.as_slice();
    let mut count = 0;
    while let Some(r) = rows.next()? {
        count += 1;
        if count > 512 {
            return Err(Error::new(
                "result_too_large",
                "Selected records exceed 512 observations",
            ));
        }
        let line = r.get(0)?;
        let off = r.get::<_, i64>(1)?;
        let size = r.get(2)?;
        let hash: String = r.get(3)?;
        let obs: Observation = (r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?);
        if remaining.first() == Some(&obs.0) {
            remaining = &remaining[1..]
        }
        validate_record(line, off, size, &hash, &obs, lines, bytes)?;
        if let Some(prev) = groups.last_mut() {
            if line == prev.0 {
                if (off, size, &hash) != (prev.1, prev.2, &prev.3)
                    || prev.4.last().unwrap().0.checked_add(1) != Some(obs.0)
                {
                    return Err(invalid());
                }
                prev.4.push(obs);
                continue;
            }
            if line < prev.0 || off < prev.1 + prev.2 {
                return Err(invalid());
            }
        }
        groups.push((line, off, size, hash, vec![obs]));
    }
    if !remaining.is_empty() {
        return Err(invalid());
    }
    Ok(groups)
}

/// Compact observation codes: `3 * kind + state`, plus `LINKED` for chain
/// members. Shared by every compact encoder so the tables cannot drift.
pub const KINDS: &[&str] = &[
    "call",
    "result",
    "command",
    "command_completion",
    "mcp_completion",
    "model",
    "start",
    "tool_interruption",
];
pub const STATES: &[&str] = &["unknown", "ok", "error"];
pub const LINKED: usize = 32;
// Codes stay unique only while every unlinked code is below LINKED.
const _: () = assert!(KINDS.len() * STATES.len() <= LINKED);

fn index(values: &[&str], value: &str) -> Result<usize> {
    values.iter().position(|&v| v == value).ok_or_else(invalid)
}

fn field_index(packet: &Value, key: &str, values: &[&str]) -> Result<usize> {
    index(values, packet[key].as_str().ok_or_else(invalid)?)
}

// Only project checked packets. records() proves that IDs within a record
// are consecutive, so a first ID and ordinal recover each original ID.
fn compact_packet(packet: &Value, members: &[Record]) -> Result<Value> {
    let mut ranges = Vec::new();
    for (line, offset, size, digest, obs) in members {
        let mut codes = Vec::new();
        for (id, kind, status, exit) in obs {
            let linked = packet["linked_ids"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == id);
            let tag =
                3 * index(KINDS, kind)? + index(STATES, status)? + if linked { LINKED } else { 0 };
            codes.push(match exit {
                Some(code) => json!([tag, code]),
                None => json!(tag),
            });
        }
        ranges.push(json!([line, offset, size, digest, obs[0].0, codes]));
    }
    Ok(
        json!({"v1":[packet["scope"],packet["source_sha256"],packet["run"],packet["anchor"],
        packet["budget"],field_index(packet,"harness",&["codex","claude-code"])?,packet["journal_sha256"],packet["journal_bytes"],
        field_index(packet,"coverage",&["complete","missing","truncated"])?,field_index(packet,"parent_status",STATES)?,ranges,packet["omitted"]]}),
    )
}

pub(super) fn checked(
    db: &Connection,
    mut packet: Value,
    run: i64,
    id: i64,
    budget: usize,
    compact: bool,
    index: Option<&mut crate::record_index::RecordIndex>,
) -> Result<Value> {
    if run <= 0 || id <= 0 || !(1024..=16384).contains(&budget) {
        return Err(Error::invalid(
            "Use positive run and id and a budget of 1024 to 16384 bytes",
        ));
    }
    if agent::session_pin(db, agent::VERSION)? != packet["source_sha256"] {
        return Err(invalid());
    }
    let (harness, lines, bytes, hash, kind) = db
        .prepare_cached(
            "SELECT harness,lines,bytes,source_sha256,kind
        FROM sessions JOIN events USING(run) WHERE run=? AND id=?",
        )?
        .query_row([run, id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .optional()?
        .ok_or_else(|| Error::invalid("Use an event in this snapshot"))?;
    let chain = match kind.as_str() {
        "command_completion" if harness == "codex" => nested(db, run, id)?,
        "call" | "result" | "mcp_completion" => direct(db, run, id, &harness)?,
        _ => {
            return Err(Error::invalid(
                "Use a call, result, linked MCP completion or marked child completion",
            ));
        }
    };
    if !chain.ids.contains(&id) {
        return Err(invalid());
    }
    let members = records(db, run, &chain, lines, bytes, index)?;
    packet["journal_sha256"] = json!(hash);
    packet["journal_bytes"] = json!(bytes);
    packet["harness"] = json!(harness);
    packet["run"] = json!(run);
    packet["policy"] = json!("linked-records-v1");
    packet["budget"] = json!(budget);
    packet["anchor"] = json!(id);
    packet["recovery"] = json!("unknown");
    pack(packet, chain, members, id, budget, compact)
}

fn pack(
    mut packet: Value,
    chain: Chain,
    mut members: Vec<Record>,
    id: i64,
    budget: usize,
    compact: bool,
) -> Result<Value> {
    let mut omitted = Vec::new();
    loop {
        let truncated = !omitted.is_empty();
        packet["members"] = json!(members);
        packet["omitted"] = json!(omitted);
        packet["source_bytes"] = json!(members.iter().map(|m| m.2).sum::<i64>());
        packet["coverage"] = json!(if truncated {
            "truncated"
        } else if chain.missing {
            "missing"
        } else {
            "complete"
        });
        packet["parent_status"] = json!(if truncated { "unknown" } else { &chain.parent });
        packet["linked_ids"] = if truncated {
            json!([])
        } else {
            json!(chain.ids)
        };
        if packet.to_string().len() <= budget {
            return if compact {
                compact_packet(&packet, &members)
            } else {
                Ok(packet)
            };
        }
        // Never evict the anchor's own record: a window without it is empty.
        let index = members
            .iter()
            .rposition(|m| !m.4.iter().any(|o| o.0 == id))
            .ok_or_else(|| Error::new("result_too_large", "Increase the window budget"))?;
        let (line, off, size, _, _) = members.remove(index);
        omitted.push((line, off, size, "budget"));
        omitted.sort_unstable();
    }
}
