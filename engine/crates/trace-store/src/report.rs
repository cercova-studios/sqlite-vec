use crate::{
    encoding::parse_json,
    ingest,
    store::{Error, MAX_OUTPUT, Result},
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{fmt::Write, fs::File, io::Read, path::Path};

const OUTCOMES: [&str; 5] = [
    "recovered",
    "unresolved",
    "abandoned",
    "interrupted",
    "unknown",
];

pub fn analyze(path: &Path, scope: &str) -> Result<Value> {
    let mut db = Connection::open_in_memory()?;
    let (state, _) = ingest::import(&mut db, path, scope)?;
    summary(&db, scope, &state.hash, state.events)
}

pub fn verify(report: &Value, path: &Path) -> Result<Value> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_OUTPUT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_OUTPUT || parse_json(&bytes)? != *report {
        return Err(Error::invalid(
            "report mismatch, check scope and source snapshot",
        ));
    }
    Ok(json!({"verified":true,"source_sha256":report["source_sha256"]}))
}

fn cite(db: &Connection, run: i64, seq: i64) -> Result<Value> {
    Ok(db.query_row("SELECT id,offset,size,digest FROM events WHERE run=? AND seq=?",[run,seq],|r|{
        Ok(json!({"id":r.get::<_,i64>(0)?,"offset":r.get::<_,i64>(1)?,"bytes":r.get::<_,i64>(2)?,"sha256":r.get::<_,String>(3)?}))
    })?)
}

pub(crate) fn summary(db: &Connection, scope: &str, digest: &str, events: u64) -> Result<Value> {
    let mut totals = json!({});
    for label in OUTCOMES {
        totals[label] = json!(0);
    }
    let mut examples = json!({});
    let (mut failures, mut repeated, mut covered, mut tokens) = (0u64, 0u64, 0u64, 0i64);
    let mut stmt =
        db.prepare("SELECT run,seq,retry,win,outcome,cost FROM outcomes ORDER BY run,seq")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let run = row.get(0)?;
        let retry: Option<i64> = row.get(2)?;
        let outcome: String = row.get(4)?;
        let count = totals[&outcome]
            .as_u64()
            .ok_or_else(|| Error::invalid("unknown retry outcome"))?;
        totals[&outcome] = json!(count + 1);
        failures += 1;
        repeated += u64::from(retry.is_some());
        if let Some(cost) = row.get::<_, Option<i64>>(5)? {
            covered += 1;
            tokens += cost;
        }
        if count == 0 {
            let mut refs = json!({"run":run,"failure":cite(db,run,row.get(1)?)?});
            if let Some(seq) = retry {
                refs["first_retry"] = cite(db, run, seq)?;
            }
            if let Some(seq) = row.get(3)? {
                refs["recovery"] = cite(db, run, seq)?;
            }
            examples[&outcome] = refs;
        }
    }
    let runs: i64 = db.query_row("SELECT count(DISTINCT run) FROM events", [], |r| r.get(0))?;
    Ok(
        json!({"schema":"trace-retries/v1","scope":scope,"source_sha256":digest,"runs":runs,"events":events,
        "failures":failures,"repeated":repeated,"outcomes":totals,"complete_recoveries":covered,
        "recovery_tokens":tokens,"examples":examples}),
    )
}

pub(crate) fn agent_summary(
    db: &Connection,
    scope: &str,
    pin: &str,
    events: u64,
    version: &str,
) -> Result<Value> {
    let mut report = crate::agent::coverage(db, version)?;
    report["version"] = json!(version);
    let extra = json!({"schema":"agent-report/v1","scope":scope,"source_sha256":pin,
        "events":events,"failures":report["call_errors"],"outcomes":{"unknown":report["call_errors"]},
        "repeated":null,"recovery_tokens":null});
    report
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    Ok(report)
}

pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}
fn grouped(n: u64) -> String {
    let mut s = n.to_string();
    for i in (1..s.len()).rev().skip(2).step_by(3) {
        s.insert(i, ',');
    }
    s
}

pub fn render(data: &Value) -> String {
    let n = |key: &str| data[key].as_u64().unwrap_or_default();
    if data["schema"] == "agent-report/v1" {
        return format!(
            r#"<!doctype html><html lang="en"><meta charset="utf-8"><title>Agent traces</title>
            <main><h1>Agent traces</h1><p>{} sessions · {} observed turns · {} tool calls</p>
            <p>{} confirmed tool failures. {} calls have unknown status. Retry links and recovery costs are unavailable.</p>
            <p>Command receipts are counted separately from tool calls.</p><pre>{}</pre></main></html>"#,
            n("runs"),
            n("turns"),
            n("calls"),
            n("failures"),
            n("unknown_results"),
            escape(&format!("{data:#}"))
        );
    }
    let total = n("failures");
    let repeated = n("repeated");
    let covered = n("complete_recoveries");
    let tokens = n("recovery_tokens");
    let recovered = data["outcomes"]["recovered"].as_u64().unwrap_or_default();
    let rate = if repeated == 0 {
        "N/A".into()
    } else {
        format!("{:.1}%", recovered as f64 / repeated as f64 * 100.)
    };
    let mean = if covered == 0 {
        "N/A".into()
    } else {
        let s = format!("{:.1}", tokens as f64 / covered as f64);
        let (integer, fraction) = s.split_once('.').unwrap();
        format!("{}.{fraction}", grouped(integer.parse().unwrap()))
    };
    let mut rows = String::new();
    let mut evidence = String::new();
    for label in OUTCOMES {
        let count = data["outcomes"][label].as_u64().unwrap_or_default();
        let mut title = label.to_owned();
        title[..1].make_ascii_uppercase();
        write!(rows,r#"<tr><th>{title}</th><td>{}</td><td><meter max="{}" value="{count}"></meter></td></tr>"#,grouped(count),total.max(1)).unwrap();
        if let Some(example) = data["examples"].get(label) {
            let refs = escape(&format!("{example:#}"));
            write!(
                evidence,
                "<details><summary>{title} · Run {}</summary><pre>{refs}</pre></details>",
                example["run"]
            )
            .unwrap();
        }
    }
    format!(
        include_str!("report.html"),
        scope = escape(data["scope"].as_str().unwrap_or_default()),
        runs = grouped(n("runs")),
        events = grouped(n("events")),
        failures = grouped(total),
        repeated = grouped(repeated),
        recovered = grouped(recovered),
        rate = rate,
        mean = mean,
        tokens = grouped(tokens),
        covered = grouped(covered),
        missing = grouped(recovered.saturating_sub(covered)),
        rows = rows,
        evidence = evidence,
        digest = data["source_sha256"].as_str().unwrap_or_default()
    )
}
