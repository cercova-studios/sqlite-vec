//! Direct delivery: the request and final citations cross the client boundary
//! once. The checked window stays in this process.
use crate::{Error, Request, Result, WindowReader};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Investigation {
    snapshot: String,
    scope: String,
    run: i64,
    anchor: i64,
    ids: Vec<i64>,
    budget: usize,
}

#[derive(Serialize)]
struct Delivery<'a> {
    scope: &'a str,
    snapshot: &'a str,
    run: i64,
    citations: Vec<(i64, &'a str, i64, i64, i64, &'a str)>,
}

fn too_large() -> Error {
    Error::new(
        "transfer_too_large",
        "Increase the budget or shorten the request",
    )
}

impl Investigation {
    fn parse(scope: &str, input: &[u8]) -> Result<Self> {
        if input.len() > 16384 {
            return Err(too_large());
        }
        // Decode into a closed struct before any map can collapse duplicate keys.
        let q: Self = serde_json::from_slice(input)
            .map_err(|_| Error::invalid("Expected snapshot, scope, run, anchor, ids and budget"))?;
        if q.scope != scope {
            return Err(Error::new("wrong_scope", "Use the configured scope"));
        }
        if !(1024..=16384).contains(&q.budget) {
            return Err(Error::invalid("Use a budget of 1024–16384 bytes"));
        }
        if q.ids.is_empty() || q.ids.len() > 512 || !q.ids.contains(&q.anchor) {
            return Err(Error::invalid(
                "Include the anchor in the ordered evidence IDs",
            ));
        }
        Ok(q)
    }
}

impl WindowReader {
    /// Return one compact JSON document. Charge the exact input plus any
    /// transport overhead (including output framing) supplied by the host.
    pub fn cite(
        &mut self,
        path: &Path,
        scope: &str,
        input: &[u8],
        overhead: usize,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> Result<Vec<u8>> {
        self.deliver(path, scope, input, overhead, false, cancelled)
    }

    /// Require every observation ID in source order, including siblings.
    /// Only the canonical request and response cross the local boundary.
    pub fn cite_exact(
        &mut self,
        path: &Path,
        scope: &str,
        input: &[u8],
        overhead: usize,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> Result<Vec<u8>> {
        self.deliver(path, scope, input, overhead, true, cancelled)
    }

    fn deliver(
        &mut self,
        path: &Path,
        scope: &str,
        input: &[u8],
        overhead: usize,
        exact: bool,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> Result<Vec<u8>> {
        let q = Investigation::parse(scope, input)?;
        let available = q
            .budget
            .checked_sub(input.len())
            .and_then(|b| b.checked_sub(overhead))
            .ok_or_else(too_large)?;
        let mut packet = self.read(
            path,
            scope,
            Some(&q.snapshot),
            Request::Window {
                run: q.run,
                id: q.anchor,
                // Like trace_cite, the full checked window stays in process.
                budget: if exact { 16384 } else { q.budget },
                compact: false,
            },
            cancelled,
        )?;
        if packet["coverage"] != "complete" {
            return Err(Error::new(
                "incomplete_evidence",
                "Inspect the window for missing or truncated evidence",
            ));
        }
        let members: Vec<crate::window::Record> = serde_json::from_value(packet["members"].take())
            .map_err(|_| Error::new("invalid_evidence", "Invalid window members"))?;
        let mut citations = Vec::new();
        for (line, offset, size, digest, events) in &members {
            for (id, kind, _, _) in events {
                citations.push((*id, kind.as_str(), *line, *offset, *size, digest.as_str()));
            }
        }
        if !citations.iter().map(|c| c.0).eq(q.ids.iter().copied())
            && (exact || packet["linked_ids"] != serde_json::json!(q.ids))
        {
            return Err(Error::new(
                "invalid_evidence",
                "Check the requested IDs and include all observations in source order",
            ));
        }
        let body = serde_json::to_vec(&Delivery {
            scope,
            snapshot: &q.snapshot,
            run: q.run,
            citations,
        })
        .map_err(|_| Error::invalid("Cannot encode citations"))?;
        if body.len() > available {
            return Err(too_large());
        }
        Ok(body)
    }
}
