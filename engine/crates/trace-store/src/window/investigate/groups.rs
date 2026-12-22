//! Paths come only from the trusted host. The database chooses the exact
//! prefix and digest. No path or raw command enters a finding.
use crate::{
    Error, Harness, Result,
    diagnostics::{self, Citation, Report},
    parse_json,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

type Location = (usize, Option<usize>);
fn at(c: &Citation) -> Location {
    (c.line, c.block)
}

fn location(c: &Citation) -> Value {
    match c.block {
        None => json!(c.line),
        Some(block) => json!([c.line, block]),
    }
}

fn project(run: i64, report: Report, compact: bool) -> Result<Vec<(usize, Value)>> {
    let reads: HashMap<_, _> = report.reads.iter().map(|r| (at(&r.result), r)).collect();
    let failed: HashMap<_, _> = report
        .failures
        .iter()
        .map(|f| (at(&f.request), f))
        .collect();
    // An edge is an observed next identical request. Two concurrent
    // failures can share a successor, so do not merge unrelated branches.
    let mut incoming = HashMap::new();
    for f in &report.failures {
        if let Some(next) = &f.next_request {
            *incoming.entry(at(next)).or_insert(0usize) += 1;
        }
    }
    let mut result = Vec::new();
    for root in &report.failures {
        if root.next_request.is_none() || incoming.get(&at(&root.request)) == Some(&1) {
            continue;
        }
        let mut steps = Vec::new();
        let mut f = root;
        loop {
            let mut evidence = Vec::new();
            for citation in &f.related_reads {
                let read = reads.get(&at(citation)).ok_or_else(super::invalid)?;
                let prior = read.prior.as_ref().map(at);
                evidence.push(if compact {
                    json!([
                        location(&read.request),
                        location(&read.result),
                        read.comparison,
                        read.prior.as_ref().map(location),
                        read.target_source
                    ])
                } else {
                    json!({"request":at(&read.request),"result":at(&read.result),
                    "comparison":read.comparison,"prior":prior,"target":read.target_source})
                });
            }
            let next = f.next_request.as_ref().map(at);
            steps.push(if compact {
                json!([
                    location(&f.request),
                    location(&f.result),
                    f.next_request.as_ref().map(location),
                    f.status,
                    f.target_source,
                    evidence
                ])
            } else {
                json!({"request":at(&f.request),"failure":at(&f.result),"next":next,
                "status":f.status,"target":f.target_source,"reads":evidence})
            });
            let Some(k) = next else { break };
            if incoming[&k] != 1 {
                break;
            }
            let Some(next_failure) = failed.get(&k) else {
                break;
            };
            f = next_failure;
        }
        result.push((
            steps.len(),
            if compact {
                json!({"g":[run,report.harness,report.journal_sha256,steps]})
            } else {
                json!({"run":run,"harness":report.harness,"journal_sha256":report.journal_sha256,
            "failures":steps.len(),"attempts":steps})
            },
        ));
    }
    Ok(result)
}

fn prefix(path: &Path, n: u64) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::invalid("Use a regular journal file"));
    }
    let mut bytes = Vec::new();
    file.take(n).read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn load(
    db: &Connection,
    manifest: &Path,
    out: &mut Value,
    compact: bool,
) -> Result<(String, Vec<Value>)> {
    let raw = prefix(manifest, 65537)?;
    if raw.len() > 65536 {
        return Err(Error::invalid("Limit the journal manifest to 64 KiB"));
    }
    let sources: Vec<(i64, PathBuf)> = serde_json::from_value(parse_json(&raw)?)
        .map_err(|_| Error::invalid("Supply an array of [run, absolute journal path] pairs"))?;
    let count = sources.len();
    let paths: BTreeMap<_, _> = sources.into_iter().collect();
    if !(1..=256).contains(&count)
        || paths.len() != count
        || paths.values().any(|p| !p.is_absolute())
    {
        return Err(Error::invalid(
            "Supply 1–256 distinct runs with absolute journal paths",
        ));
    }
    let selection = crate::encoding::hash(
        json!(paths.keys().collect::<Vec<_>>())
            .to_string()
            .as_bytes(),
    );
    let mut stmt = db.prepare("SELECT harness,bytes,source_sha256 FROM sessions WHERE run=?1")?;
    let mut groups = Vec::new();
    let mut failures = 0;
    let mut unresolved = 0;
    let mut remaining = 64_u64 << 20;
    for (run, path) in paths {
        let (name, n, pin): (String, u64, String) =
            stmt.query_row([run], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        remaining = remaining
            .checked_sub(n)
            .ok_or_else(|| Error::invalid("Limit selected journal prefixes to 64 MiB"))?;
        let harness = match name.as_str() {
            "codex" => Harness::Codex,
            "claude-code" => Harness::ClaudeCode,
            _ => return Err(super::invalid()),
        };
        let bytes = prefix(&path, n)?;
        if bytes.len() as u64 != n {
            return Err(Error::new("stale_snapshot", "Journal prefix unavailable"));
        }
        let report = diagnostics::inspect(harness, &bytes, &pin)?;
        failures += report.failures.len();
        unresolved += report
            .failures
            .iter()
            .filter(|f| f.next_request.is_none())
            .count();
        groups.extend(project(run, report, compact)?);
    }
    if compact {
        out["g1"] = json!([count, failures, unresolved, groups.len()]);
    } else {
        out["observed"] = json!({"sessions":count,"failures":failures,"without_verified_repeat":unresolved,"groups":groups.len()});
    }
    groups.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
    Ok((selection, groups.into_iter().map(|(_, g)| g).collect()))
}
