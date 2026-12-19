//! One read-only connection dedicated to windows. Never cache results,
//! transactions or connections used for caller-supplied SQL.
use crate::record_index::RecordIndex;
use crate::{Error, Request, Result, check_scope, execute, reader};
use std::path::Path;

#[cfg(unix)]
struct Idle {
    key: (u64, u64, i64, i64),
    db: rusqlite::Connection,
    index: RecordIndex,
}

#[cfg(unix)]
fn identity(path: &Path) -> Result<(u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let m = path.metadata()?;
    Ok((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

#[derive(Default)]
pub struct WindowReader {
    #[cfg(unix)]
    idle: Option<Idle>,
}

impl WindowReader {
    pub fn read(
        &mut self,
        path: &Path,
        scope: &str,
        pin: Option<&str>,
        request: Request,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> Result<serde_json::Value> {
        check_scope(scope)?;
        if !matches!(request, Request::Window { .. }) {
            return Err(Error::invalid("Expected a window request"));
        }
        #[cfg(unix)]
        let key = identity(path)?;
        #[cfg(unix)]
        let (db, mut index) = match self.idle.take() {
            Some(idle) if idle.key == key => (idle.db, idle.index),
            _ => {
                let db = reader(path)?;
                // Bound the idle reader's page cache separately from ad hoc SQL.
                db.execute_batch("PRAGMA cache_size=-256")?;
                (db, RecordIndex::default())
            }
        };
        #[cfg(not(unix))]
        let (db, mut index) = (reader(path)?, RecordIndex::default());
        let result = execute(&db, scope, pin, request, cancelled, Some(&mut index))?;
        db.progress_handler(0, None::<fn() -> bool>)?;
        db.execute_batch("ROLLBACK")?;
        #[cfg(unix)]
        {
            if identity(path)? != key {
                return Err(Error::new(
                    "stale_snapshot",
                    "Store changed. Describe it again",
                ));
            }
            self.idle = Some(Idle { key, db, index });
        }
        Ok(result)
    }
}
