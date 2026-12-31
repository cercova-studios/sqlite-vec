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
