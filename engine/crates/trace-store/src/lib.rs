//! Local journal and agent trace stores. The writer owns ingestion; read requests cannot change stores.
mod adapter;
mod agent;
#[cfg(test)]
mod agent_tests;
pub use adapter::Harness;
pub use adapter::child_marker;
pub use agent::{ingest_agent, poll_agent};
mod encoding;
mod ingest;
#[cfg(test)]
mod native;
mod query;
mod query_report;
pub use query_report::query_report;
pub mod checkpoint;
mod citations;
pub mod diagnostics;
mod failure_index;
pub use failure_index::resolve_index;
mod focus;
pub use focus::focus_local;
pub use window::investigate::{
    Investigation, PacketRequest, Selection, decode_packet, resolve_local,
};
mod record_index;
mod report;
mod store;
mod window;
pub use window::{KINDS, LINKED, STATES};
mod window_reader;
pub mod window_receipt;
pub use window_reader::WindowReader;

pub use encoding::parse_json;
pub use ingest::ingest;
pub use report::{analyze, render, verify};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::Path,
    time::{Duration, Instant},
};
pub use store::{Error, MAX_OUTPUT, MAX_ROWS, MAX_SQL, Result, VERSION};
use store::{check_scope, open};

#[derive(Clone, Deserialize)]
#[serde(
    tag = "name",
    content = "args",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Request {
    Describe {},
    #[serde(skip)]
    Delivery {
        host: Investigation,
        budget: usize,
        limit: Option<usize>,
        cursor: Option<String>,
    },
    Investigate {
        budget: usize,
        limit: Option<usize>,
        cursor: Option<String>,
    },
    Window {
        run: i64,
        id: i64,
        budget: usize,
        #[serde(default)]
        compact: bool,
    },
    Query {
        sql: String,
        params: Option<Value>,
        limit: Option<usize>,
        cursor: Option<String>,
    },
    Fetch {
        run: i64,
        id: i64,
    },
    Report {
        #[serde(default)]
        html: bool,
    },
}

fn snapshot(
    db: &rusqlite::Connection,
    scope: &str,
    pin: Option<&str>,
) -> Result<(&'static str, String, u64)> {
    let (version, hash, events) = match agent::manifest(db, scope)? {
        Some(state) => state,
        None => {
            let state = ingest::checkpoint(db, scope)?;
            (VERSION, state.hash, state.events)
        }
    };
    if pin.is_some_and(|s| s != hash) {
        return Err(Error::new(
            "stale_snapshot",
            "Source advanced. Describe the current snapshot and retry",
        ));
    }

    Ok((version, hash, events))
}
/// Read the checkpoint and data in one transaction. Cancellation is scoped to
/// this call's connection, including when the caller drops an MCP request.
pub fn read(
    db_path: &Path,
    scope: &str,
    pin: Option<&str>,
    request: Request,
    cancelled: impl Fn() -> bool + Send + 'static,
) -> Result<Value> {
    check_scope(scope)?;
    let db = reader(db_path)?;
    execute(&db, scope, pin, request, cancelled, None)
}

fn reader(path: &Path) -> Result<rusqlite::Connection> {
    let db = open(path, false)?;
    db.execute_batch("PRAGMA query_only=ON")?;
    Ok(db)
}

// Only a successful window can return an idle connection to the cache.
// Errors drop the connection together with the transaction and callback.
fn execute(
    db: &rusqlite::Connection,
    scope: &str,
    pin: Option<&str>,
    request: Request,
    cancelled: impl Fn() -> bool + Send + 'static,
    index: Option<&mut record_index::RecordIndex>,
) -> Result<Value> {
    db.execute_batch("BEGIN")?;
    let (version, hash, events) = snapshot(db, scope, pin)?;
    let until = Instant::now() + Duration::from_secs(5);
    db.progress_handler(1000, Some(move || cancelled() || Instant::now() >= until))?;
    let context = json!({"version":version,"scope":scope,"source_sha256":hash});
    let reporting = matches!(request, Request::Report { .. });
    let mut result = match request {
        Request::Investigate {
            budget,
            limit,
            cursor,
        } => {
            return Investigation::default().page(
                db,
                context,
                pin,
                budget,
                limit.unwrap_or(32),
                cursor,
            );
        }
        Request::Delivery {
            host,
            budget,
            limit,
            cursor,
        } => {
            if matches!(host.selection, Selection::Index | Selection::Local) && limit.is_some() {
                return Err(Error::invalid("Omit limit for the failure index"));
            }
            return host.page(db, context, pin, budget, limit.unwrap_or(32), cursor);
        }
        Request::Window {
            run,
            id,
            budget,
            compact,
        } => {
            if pin.is_none() || version != agent::VERSION {
                return Err(Error::invalid("Use a pinned agent-traces/v4 snapshot"));
            }
            return window::checked(db, context, run, id, budget, compact, index);
        }
        Request::Describe {} => query::describe(db, events, version)?,
        Request::Fetch { run, id } => query::fetch(db, run, id)?,
        Request::Query {
            sql,
            params,
            limit,
            cursor,
        } => query::select_page(
            db,
            &context,
            &sql,
            params.unwrap_or_else(|| json!([])),
            limit.unwrap_or(50),
            cursor,
        )?,
        Request::Report { html } => {
            let report = if version != VERSION {
                report::agent_summary(db, scope, &hash, events, version)?
            } else {
                report::summary(db, scope, &hash, events)?
            };
            if html {
                json!({"scope":scope,"source_sha256":hash,"html":render(&report)})
            } else {
                report
            }
        }
    };
    if !reporting {
        result
            .as_object_mut()
            .unwrap()
            .extend(context.as_object().unwrap().clone());
    }
    if encoding::compact(&result).len() >= MAX_OUTPUT {
        return Err(Error::new("result_too_large", "Reduce the output size"));
    }
    Ok(result)
}
