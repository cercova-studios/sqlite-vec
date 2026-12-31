//! Transactional hints for a trusted Memori schema. Only the private
//! cache changes during a read. All writers must leave triggers enabled.
use rusqlite::{Connection, Result, params};

/// Optional setup for a new database, inside the owner's transaction.
/// Reserve these names and never edit the log directly. All writers must
/// use SQL with triggers enabled. Incremental BLOB writes bypass triggers.
/// The last 1024 mutations are retained. Omit this schema for full refresh.
pub const CHANGE_LOG: &str = include_str!("changes.sql");

pub fn cursor(db: &Connection) -> Result<Option<(i64, i64)>> {
    let mut stmt = db.prepare_cached(
        "SELECT sql FROM main.sqlite_schema WHERE name IN
        ('mem09_changes','mem09_ai','mem09_au','mem09_ad')",
    )?;
    let mut rows = stmt.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let sql: String = row.get(0)?;
        if !CHANGE_LOG
            .split(";\n\n")
            .any(|def| def.trim_end_matches([';', '\n']) == sql)
        {
            return Ok(None);
        }
        count += 1;
    }
    if count != 4 {
        return Ok(None);
    }
    let schema = db.query_row("PRAGMA main.schema_version", [], |r| r.get(0))?;
    let seq = db
        .prepare_cached("SELECT coalesce(max(seq),0) FROM main.mem09_changes")?
        .query_row([], |r| r.get(0))?;
    Ok(Some((schema, seq)))
}

// Recompute membership even on REPLACE. An implicit deletion may not
// fire a trigger. No vector leaves SQLite. Only integer IDs are compared.
fn patch(db: &Connection, entity: i64, limit: usize, from: i64) -> Result<()> {
    use std::collections::HashSet;
    let mut recent = db.prepare_cached(
        "SELECT id FROM main.memori_entity_fact WHERE entity_id=?1
        ORDER BY date_last_time DESC,num_times DESC,id DESC LIMIT ?2",
    )?;
    let mut needed = recent
        .query_map(params![entity, limit], |r| r.get::<_, i64>(0))?
        .collect::<Result<HashSet<_>>>()?;
    let mut changed = db.prepare_cached("SELECT fact FROM main.mem09_changes WHERE seq>?1")?;
    let dirty = changed
        .query_map([from], |r| r.get::<_, i64>(0))?
        .collect::<Result<HashSet<_>>>()?;
    let remove = reconcile(db, &mut needed, &dirty)?;
    let mut delete = db.prepare_cached("DELETE FROM temp.mem09_vectors WHERE id=?1")?;
    for id in remove {
        delete.execute([id])?;
    }
    let mut insert = db.prepare_cached(
        "INSERT INTO temp.mem09_vectors
        SELECT id,content_embedding FROM main.memori_entity_fact WHERE id=?1",
    )?;
    for id in needed {
        insert.execute([id])?;
    }
    Ok(())
}

// Leave only new and modified IDs in needed. Finish the scan before
// deleting anything so a mutation cannot affect the iteration.
fn reconcile(
    db: &Connection,
    needed: &mut std::collections::HashSet<i64>,
    dirty: &std::collections::HashSet<i64>,
) -> Result<Vec<i64>> {
    let mut remove = Vec::new();
    let mut cached = db.prepare_cached("SELECT id FROM temp.mem09_vectors")?;
    let mut ids = cached.query([])?;
    while let Some(row) = ids.next()? {
        let id: i64 = row.get(0)?;
        if dirty.contains(&id) || !needed.remove(&id) {
            remove.push(id);
        }
    }
    Ok(remove)
}

type Key = (i64, usize, i64);
type Cursor = Option<(i64, i64)>;

pub fn sync(
    db: &Connection,
    (entity, limit, _): Key,
    old: Option<Key>,
    before: Cursor,
    after: Cursor,
) -> Result<&'static str> {
    if let (Some((id, n, _)), Some((schema, start)), Some((now, end))) = (old, before, after)
        && (id, n, schema) == (entity, limit, now)
        // Bound individual row edits. Larger bursts use a bulk reload.
        // The copy is at most 512 rows, well inside the 1024-event log.
        && (0..=limit as i64 / 4).contains(&(end - start))
    {
        if end == start {
            return Ok("unchanged");
        }
        patch(db, entity, limit, start)?;
        return Ok("patch");
    }
    let add_index = old.is_some() && before.is_none() && after.is_some();
    if add_index {
        db.execute_batch("DROP TABLE temp.mem09_vectors")?;
    }
    if old.is_none() || add_index {
        let sql = if after.is_some() {
            "CREATE TEMP TABLE mem09_vectors(id INTEGER PRIMARY KEY, embedding BLOB CHECK(length(embedding)<=256))"
        } else {
            "CREATE TEMP TABLE mem09_vectors(id INTEGER, embedding BLOB CHECK(length(embedding)<=256))"
        };
        db.execute_batch(sql)?;
    } else {
        db.execute("DELETE FROM temp.mem09_vectors", [])?;
    }
    // Read scattered rows in rowid order to reuse each leaf page.
    db.prepare_cached(
        "INSERT INTO temp.mem09_vectors
        SELECT id,content_embedding FROM main.memori_entity_fact WHERE id IN
        (SELECT id FROM main.memori_entity_fact WHERE entity_id=?1
         ORDER BY date_last_time DESC,num_times DESC,id DESC LIMIT ?2)",
    )?
    .execute(params![entity, limit])?;
    Ok("fill")
}
