//! Optional dedicated MEM09 reader for memory-constrained workloads.
//! Load the trusted wide-cosine extension on the returned connection.
//! Smaller caches may increase page misses on repeated scattered lookups.
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

/// Request 512 KiB for the main pager. This is a suggested cache size,
/// not a hard limit on SQLite allocations or process memory.
pub fn open(path: impl AsRef<Path>) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
    )?;
    db.pragma_update(Some(rusqlite::DatabaseName::Main), "cache_size", -512)?;
    Ok(db)
}

const SMALL: i32 = 512;
const MAX_KIB: i32 = 4096;

#[derive(Clone, Copy, Default)]
enum Phase {
    #[default]
    Cold,
    Warm(u32),
    Filling(u32),
    Checking(u32),
    Steady {
        misses: u32,
        changes: u8,
    },
    Cooldown(u8),
}

/// A dedicated read-only connection. Load the extension through connection()
/// before calling run(). Do not independently change its main cache setting.
pub struct Adaptive {
    db: Connection,
    page_bytes: u32,
    scope: Option<(i64, usize)>,
    phase: Phase,
    kib: i32,
    copy: CopyPolicy,
    pub(super) journal: Option<(i64, i64)>,
    pub(super) cached_version: Option<(i64, usize, i64)>,
}

#[derive(PartialEq)]
enum CopyPolicy {
    Disabled,
    Pressure,
    Repeated,
    Automatic,
}

impl Adaptive {
    pub fn open(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        let db = open(path)?;
        let page_bytes = db.query_row("PRAGMA main.page_size", [], |r| r.get(0))?;
        Ok(Self {
            db,
            page_bytes,
            scope: None,
            phase: Phase::Cold,
            kib: SMALL,
            copy: CopyPolicy::Disabled,
            journal: None,
            cached_version: None,
        })
    }

    /// Reserve temp.mem09_vectors on this dedicated connection. Use only
    /// with canonical main tables and do not modify the private temp schema.
    pub fn open_compact(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        Self::with_copy(path, CopyPolicy::Pressure)
    }

    /// Use when the caller expects to reuse a capped small-vector search.
    /// Build on the initial search for caps 128..=512 and queries up to 64
    /// floats. Same private schema rules as open_compact. With CHANGE_LOG,
    /// writers must use trigger-enabled SQL and leave log contents alone.
    /// Without that schema, external commits cause a full refresh.
    pub fn open_repeated(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        Self::with_copy(path, CopyPolicy::Repeated)
    }

    /// Dedicated reader with the same writer and temp schema contract as
    /// open_repeated. Avoid speculative growth on large streams, and avoid
    /// rebuilding private copies for rapidly changing scopes.
    pub fn open_auto(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        Self::with_copy(path, CopyPolicy::Automatic)
    }

    fn with_copy(path: impl AsRef<Path>, copy: CopyPolicy) -> rusqlite::Result<Self> {
        let mut reader = Self::open(path)?;
        reader.db.execute_batch("PRAGMA temp_store=MEMORY")?;
        reader.copy = copy;
        Ok(reader)
    }

    pub fn connection(&self) -> &Connection {
        &self.db
    }

    /// Requested KiB. SQLite can use more or less than this amount.
    pub fn budget_kib(&self) -> i32 {
        self.kib
    }

    fn resize(&mut self, kib: i32) -> rusqlite::Result<()> {
        if self.kib != kib {
            self.db
                .pragma_update(Some(rusqlite::DatabaseName::Main), "cache_size", -kib)?;
            self.kib = kib;
        }
        Ok(())
    }

    fn misses(&self) -> rusqlite::Result<u32> {
        let (mut current, mut unused) = (0, 0);
        // The live connection is borrowed throughout. Do not reset shared counters.
        let rc = unsafe {
            rusqlite::ffi::sqlite3_db_status(
                self.db.handle(),
                rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS,
                &mut current,
                &mut unused,
                0,
            )
        };
        if rc != rusqlite::ffi::SQLITE_OK {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rc),
                None,
            ));
        }
        Ok(current as u32)
    }

    /// Measure one successful retrieval. Only a consecutive capped scope
    /// can grow. Failed searches never supply a cache observation.
    pub fn run<T, E: From<rusqlite::Error>>(
        &mut self,
        entity: i64,
        cap: Option<usize>,
        search: impl FnOnce(&Connection) -> Result<T, E>,
    ) -> Result<T, E> {
        let scope = cap.map(|n| (entity, n));
        if scope != self.scope {
            self.resize(SMALL)?;
            self.phase = Phase::Cold;
            self.scope = scope;
        }
        if scope.is_none() {
            return search(&self.db);
        }
        let before = self.misses()?;
        let result = search(&self.db)?;
        // SQLite reports the low 31 bits of the pager counter.
        let misses = self.misses()?.wrapping_sub(before) & i32::MAX as u32;
        self.observe(misses)?;
        Ok(result)
    }

    fn trial_kib(&self, misses: u32) -> i32 {
        // Allow headroom for index pages and partially resident runs.
        // For streams larger than the ceiling, probe a moderate cache.
        let missed_bytes = u64::from(misses) * u64::from(self.page_bytes);
        if missed_bytes > MAX_KIB as u64 * 1024 {
            2048
        } else {
            let estimate = (missed_bytes * 5 / 4).div_ceil(1024);
            (estimate.div_ceil(256) as i32 * 256).clamp(768, MAX_KIB)
        }
    }

    fn observe(&mut self, misses: u32) -> rusqlite::Result<()> {
        self.phase = match self.phase {
            Phase::Cold => Phase::Warm(misses),
            Phase::Warm(_) if misses < 32 => Phase::Warm(misses),
            Phase::Warm(_) => {
                self.resize(self.trial_kib(misses))?;
                Phase::Filling(misses)
            }
            Phase::Filling(base) => Phase::Checking(base),
            Phase::Checking(base) if misses <= base - base / 8 => {
                Phase::Steady { misses, changes: 0 }
            }
            Phase::Checking(_) => {
                self.resize(SMALL)?;
                Phase::Cooldown(64)
            }
            Phase::Cooldown(0) => Phase::Warm(0),
            Phase::Cooldown(n) => Phase::Cooldown(n - 1),
            Phase::Steady {
                misses: expected,
                changes,
            } => {
                // Continued warming can reduce misses for several more calls.
                // Reprobe only when pressure increases for three calls.
                let changed = misses.saturating_sub(expected) > (expected / 2).max(32);
                if changed && changes >= 2 {
                    self.resize(SMALL)?;
                    Phase::Cold
                } else {
                    Phase::Steady {
                        misses: expected.min(misses),
                        changes: if changed { changes + 1 } else { 0 },
                    }
                }
            }
        };
        Ok(())
    }

    pub(super) fn repeated(&self) -> bool {
        matches!(self.copy, CopyPolicy::Repeated | CopyPolicy::Automatic)
    }

    pub(super) fn stream(&self, bytes: usize, cap: Option<usize>) -> bool {
        self.copy == CopyPolicy::Automatic
            && cap.is_some_and(|n| n.saturating_mul(bytes) >= 2 * 1024 * 1024)
    }

    fn copy_now(&self, entity: i64, limit: usize) -> bool {
        match self.copy {
            CopyPolicy::Repeated => true,
            CopyPolicy::Automatic => match self.scope {
                None => true,
                Some(key) => {
                    key == (entity, limit)
                        && (self.cached_version.is_some() || self.under_pressure())
                }
            },
            _ => false,
        }
    }

    fn under_pressure(&self) -> bool {
        matches!(self.phase, Phase::Warm(m)
            if u64::from(m) * u64::from(self.page_bytes) >= SMALL as u64 * 1024)
    }

    pub(super) fn compact_limit(
        &mut self,
        entity: i64,
        query: &[u8],
        cap: Option<usize>,
    ) -> rusqlite::Result<Option<usize>> {
        if self.copy != CopyPolicy::Disabled && self.db.is_autocommit() {
            if query.len() <= 256
                && let Some(limit) = cap.filter(|n| (128..=512).contains(n))
                && self.copy_now(entity, limit)
            {
                self.resize(SMALL)?;
                self.phase = Phase::Cold;
                self.scope = Some((entity, limit));
                return Ok(Some(limit));
            }
            // Bound the copy to 128 KiB of vector payload. Only promote
            // on a repeat after at least one small cache worth of misses.
            if let Some(limit) = cap.filter(|&n| n <= 512 && query.len() <= 256)
                && self.copy == CopyPolicy::Pressure
                && Some((entity, limit)) == self.scope
                && (self.cached_version.is_some() || self.under_pressure())
            {
                return Ok(Some(limit));
            }
            if self.cached_version.is_some() {
                self.db.execute_batch("DROP TABLE temp.mem09_vectors")?;
                self.cached_version = None;
                self.journal = None;
            }
        }
        Ok(None)
    }
}
