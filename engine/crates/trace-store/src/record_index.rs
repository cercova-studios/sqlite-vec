//! Connection-local record boundaries for v4 stores created without event_line.
//! Only cache positions. Read the actual evidence again in every transaction.
use crate::{Error, Result};
use rusqlite::Connection;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct RecordIndex {
    generation: Option<i64>,
    indexed: bool,
    runs: VecDeque<(i64, Boundaries)>,
}

impl RecordIndex {
    // Call after the manifest read has established this transaction's snapshot.
    pub(super) fn get(&mut self, db: &Connection, run: i64) -> Result<Option<&Boundaries>> {
        let current = db
            .prepare_cached("PRAGMA main.data_version")?
            .query_row([], |r| r.get(0))?;
        if self.generation != Some(current) {
            self.runs.clear();
            self.indexed = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_master
                 WHERE type='index' AND tbl_name='events' AND name='event_line')",
                [],
                |r| r.get(0),
            )?;
            self.generation = Some(current);
        }
        if self.indexed {
            return Ok(None);
        }
        let boundaries = match self.runs.iter().position(|(key, _)| *key == run) {
            Some(i) => self.runs.remove(i).unwrap().1,
            None => Boundaries::scan(db, run)?,
        };
        self.runs.push_front((run, boundaries));
        // Retain up to 200 KiB of position bits. Limit entry overhead too.
        let mut words = 0;
        let keep = self
            .runs
            .iter()
            .take(64)
            .take_while(|(_, bits)| {
                words += bits.0.capacity();
                words <= 200 * 1024 / size_of::<u64>()
            })
            .count();
        self.runs.truncate(keep);
        Ok(Some(&self.runs[0].1))
    }
}

pub(super) struct Boundaries(Vec<u64>);

fn inconsistent() -> Error {
    Error::new(
        "invalid_evidence",
        "Event positions disagree with source order",
    )
}

impl Boundaries {
    fn scan(db: &Connection, run: i64) -> Result<Self> {
        let mut stmt = db.prepare_cached("SELECT id,line FROM events WHERE run=? ORDER BY id")?;
        let mut rows = stmt.query([run])?;
        let mut bits = Self(Vec::new());
        let mut previous = 0;
        let mut next = 1;
        while let Some(row) = rows.next()? {
            let id: usize = row.get(0)?;
            let line: i64 = row.get(1)?;
            // A distant duplicate of a source line must fail even when it
            // lies outside the ranges requested by this investigation.
            if id != next || id > 200_000 || line < 1 || line < previous {
                return Err(inconsistent());
            }
            if line != previous {
                bits.mark(id);
            }
            previous = line;
            next += 1;
        }
        bits.mark(next);
        bits.0.shrink_to_fit();
        Ok(bits)
    }
    fn mark(&mut self, id: usize) {
        self.0.resize(id / 64 + 1, 0);
        self.0[id / 64] |= 1 << (id % 64);
    }
    fn starts(&self, id: usize) -> Result<bool> {
        let word = self.0.get(id / 64).ok_or_else(inconsistent)?;
        Ok(word & (1 << (id % 64)) != 0)
    }
    // IDs are in source order. Coalesce repeated selections of the same
    // record and leave unused ranges empty (event IDs are positive).
    pub(super) fn ranges(&self, run: i64, ids: &[i64]) -> Result<[i64; 9]> {
        let mut args = [0; 9];
        args[0] = run;
        let mut last = 0;
        let mut next = 1;
        for &id in ids {
            if id <= last {
                continue;
            }
            let mut start = usize::try_from(id).map_err(|_| inconsistent())?;
            let mut end = start + 1;
            while !self.starts(start)? {
                start = start.checked_sub(1).ok_or_else(inconsistent)?;
            }
            while !self.starts(end)? {
                end += 1;
            }
            last = end as i64 - 1;
            args[next] = start as i64;
            args[next + 1] = last;
            next += 2;
        }
        Ok(args)
    }
}
