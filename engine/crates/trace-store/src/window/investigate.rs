//! Discover failures without trusting caller-supplied event IDs. Use the same
//! transaction for selection, link validation and citation projection.
use super::{Chain, direct, invalid, nested, records};
use crate::{Error, Result, agent, encoding::hash};
use rusqlite::Connection;
use serde_json::{Value, json};

// Commands are observations in their own right. A shell receipt is not a
// second failure. Only spans can supply a tool outcome.
const FAILURES: &str = "
WITH failures(run,id,call_id,tool) AS (
 SELECT run,id,NULL,NULL FROM completions WHERE kind='command_completion' AND status='error'
 UNION ALL
 SELECT run,coalesce(completion_id,result_id),id,tool FROM spans WHERE status='error'
)
SELECT f.run,f.id,s.harness,s.lines,s.bytes,s.source_sha256,e.kind,
       EXISTS(SELECT 1 FROM nested_calls n WHERE n.run=f.run AND n.child_id=f.id),
       f.call_id,f.tool
FROM failures f JOIN sessions s USING(run) JOIN events e USING(run,id)
WHERE (f.run,f.id)>(?1,?2) ORDER BY f.run,f.id LIMIT ?3";

fn token(ctx: &Value, run: i64, id: i64) -> String {
    let key = hash(
        json!(["failures-v1", ctx["scope"], ctx["source_sha256"], run, id])
            .to_string()
            .as_bytes(),
    );
    format!("{key}.{run}.{id}")
}

fn evidence(
    db: &Connection,
    run: i64,
    id: i64,
    harness: &str,
    kind: &str,
    marked: bool,
    call: Option<i64>,
) -> Result<Chain> {
    match (harness, kind) {
        ("codex", "command_completion") if marked => nested(db, run, id),
        ("codex", "command_completion") => Ok(Chain {
            ids: vec![id],
            parent: "unknown".into(),
            missing: false,
        }),
        ("claude-code", "result") | ("codex", "mcp_completion") => {
            let linked = direct(db, run, id, harness)?;
            if linked.missing || linked.parent != "error" || linked.ids.first().copied() != call {
                return Err(invalid());
            }
            Ok(linked)
        }
        _ => Err(invalid()),
    }
}

fn finding(
    db: &Connection,
    row: &rusqlite::Row<'_>,
    run: i64,
    id: i64,
    compact: bool,
    previous_run: Option<i64>,
) -> Result<Value> {
    let harness: String = row.get(2)?;
    let kind: String = row.get(6)?;
    let chain = evidence(db, run, id, &harness, &kind, row.get(7)?, row.get(8)?)?;
    let members = records(db, run, &chain, row.get(3)?, row.get(4)?, None)?;
    let mut citations = Vec::new();
    let mut anchor_exit = None;
    for (line, off, size, digest, observations) in members {
        for (event, name, status, exit) in observations {
            if chain.ids.contains(&event) {
                if event == id && name == kind && status == "error" {
                    // A failed completion can lack an exit code.
                    anchor_exit = Some(exit);
                }
                citations.push((event, name, line, off, size, digest.clone()));
            }
        }
    }
    let exit = anchor_exit.ok_or_else(invalid)?;
    let journal: String = row.get(5)?;
    let tool: Option<String> = row.get(9)?;
    if compact {
        let first = (previous_run != Some(run)).then_some(journal.as_str());
        let (records, digests) = compact::records(first, &citations)?;
        let source = super::index(&["codex", "claude-code"], &harness)?;
        let parent = super::index(super::STATES, &chain.parent)?;
        return Ok(json!({"f1":[run,id,source,exit,parent,tool,records,digests]}));
    }
    Ok(
        json!({"run":run,"anchor":id,"harness":harness,"kind":kind,"exit_code":exit,
        "parent_status":chain.parent,"tool":tool,
        "journal_sha256":journal,"citations":citations}),
    )
}

mod compact;
mod groups;
mod page;
pub use page::Investigation;
use page::Page;

impl Investigation {
    pub(crate) fn page(
        self,
        db: &Connection,
        out: Value,
        pin: Option<&str>,
        budget: usize,
        limit: usize,
        cursor: Option<String>,
    ) -> Result<Value> {
        if out["version"] != agent::VERSION || (cursor.is_some() && pin.is_none()) {
            return Err(Error::invalid(
                "Use agent-traces/v4 and pin the snapshot when continuing",
            ));
        }
        if !(1024..=16384).contains(&budget) || !(1..=32).contains(&limit) {
            return Err(Error::invalid(
                "Use a budget of 1024–16384 bytes and a limit of 1–32 findings",
            ));
        }
        if agent::session_pin(db, agent::VERSION)? != out["source_sha256"] {
            return Err(invalid());
        }
        if let Some(path) = &self.journals {
            let mut out = out;
            let (key, groups) = groups::load(db, path, &mut out, self.compact)?;
            let mut page = Page::new(out, budget, limit, &self, Some(key))?;
            let (_, start) = page.position(cursor)?;
            let n = groups.len();
            for (i, item) in groups.into_iter().enumerate().skip(start as usize) {
                if !page.push(item, 1, (i + 1) as i64, i + 1 < n)? {
                    break;
                }
            }
            return page.finish();
        }
        let mut page = Page::new(out, budget, limit, &self, None)?;
        let (run, id) = page.position(cursor)?;
        let mut stmt = db.prepare(FAILURES)?;
        let mut rows = stmt.query([run, id, limit as i64 + 1])?;
        let mut next = rows.next()?;
        // Every page starts independently, even when resuming the same run.
        let mut previous_run = None;
        while let Some(row) = next {
            let run = row.get(0)?;
            let id = row.get(1)?;
            let item = finding(db, row, run, id, self.compact, previous_run)?;
            previous_run = Some(run);
            next = rows.next()?;
            if !page.push(item, run, id, next.is_some())? {
                break;
            }
        }
        page.finish()
    }
}
