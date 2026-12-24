//! Host-only continuity. A reference is a one-use capability retained by
//! the host. It is never decoded from a client-provided stamp or cursor.
use super::runtime::Meter;
use serde::{Deserialize, Serialize};
use vecsearch_dsl::DslError;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    Complete,
    Partial,
    #[default]
    Unknown,
}

/// Compare in the same read transaction that would serve the continuation.
/// Only the host can attest to restore identity independently of the database.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Stamp {
    pub scope: String,
    pub schema: i64,
    pub generation: i64,
    pub restore: Option<String>,
    /// Host's canonical query identity including the last page key for a cursor
    /// or the exact selected records and proposition for a source reference.
    pub query: String,
    pub order: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Cursor,
    Source,
}

#[derive(Debug, Eq, PartialEq)]
pub enum RefError {
    Denied,
    Expired,
    Replay,
    Unavailable,
    Invalid,
    Limit,
    Cancelled,
}

#[derive(Debug, Eq, PartialEq)]
#[must_use]
pub enum Use<T> {
    Current(T),
    /// The accumulated state was discarded. Rerun only the root query
    /// under the remaining allowance.
    Restart,
}

/// Keep the prior pages or pending fetch batch inside the host reference.
/// Only a current, authorized read can take ownership of those records.
pub struct Reference<T> {
    stamp: Stamp,
    kind: Kind,
    expires: u64,
    pending: Option<T>,
}

impl<T> Reference<T> {
    pub fn new(stamp: Stamp, kind: Kind, expires: u64, pending: T) -> Self {
        Self {
            stamp,
            kind,
            expires,
            pending: Some(pending),
        }
    }

    pub fn check(
        &mut self,
        current: &Stamp,
        kind: Kind,
        now: u64,
        allowed: bool,
        meter: &Meter,
    ) -> Result<Use<T>, RefError> {
        meter.charge(1).map_err(|e| match e {
            DslError::Cancelled => RefError::Cancelled,
            _ => RefError::Limit,
        })?;
        if !allowed || self.stamp.scope != current.scope {
            return Err(RefError::Denied);
        }
        if now >= self.expires {
            return Err(RefError::Expired);
        }
        if self.pending.is_none() {
            return Err(RefError::Replay);
        }
        if self.kind != kind
            || self.stamp.scope.trim().is_empty()
            || self.stamp.query.trim().is_empty()
            || self.stamp.order.trim().is_empty()
            || self.stamp.query != current.query
            || self.stamp.order != current.order
        {
            return Err(RefError::Invalid);
        }
        let pending = self.pending.take().ok_or(RefError::Replay)?;
        if [current, &self.stamp]
            .iter()
            .any(|s| s.restore.as_deref().is_none_or(|id| id.trim().is_empty()))
        {
            return Err(RefError::Unavailable);
        }
        if self.stamp == *current {
            return Ok(Use::Current(pending));
        }
        if meter
            .restarted
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return Err(RefError::Unavailable);
        }
        Ok(Use::Restart)
    }
}
