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

fn patch(db: &Connection, entity: i64, limit: usize, from: i64) -> Result<()> {
    // Always re-evaluate membership. REPLACE may implicitly evict a row
    // without firing its delete trigger. Only fetch new or changed BLOBs.
    let ids: String = db
        .prepare_cached(
            "SELECT json_group_array(id) FROM
        (SELECT id FROM main.memori_entity_fact WHERE entity_id=?1
         ORDER BY date_last_time DESC,num_times DESC,id DESC LIMIT ?2)",
        )?
        .query_row(params![entity, limit], |r| r.get(0))?;
    db.prepare_cached(
        "DELETE FROM temp.mem09_vectors WHERE id NOT IN
        (SELECT value FROM json_each(?1)) OR id IN
        (SELECT fact FROM main.mem09_changes WHERE seq>?2)",
    )?
    .execute(params![ids, from])?;
    db.prepare_cached(
        "INSERT INTO temp.mem09_vectors
        SELECT f.id,f.content_embedding FROM json_each(?1) j
        CROSS JOIN main.memori_entity_fact f ON f.id=j.value
        WHERE j.value NOT IN (SELECT id FROM temp.mem09_vectors)",
    )?
    .execute([ids])?;
    Ok(())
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
        && (0..=1024).contains(&(end - start))
    {
        if end == start {
            return Ok("unchanged");
        }
        patch(db, entity, limit, start)?;
        return Ok("patch");
    }
    if old.is_none() {
        let sql = if after.is_some() {
            "CREATE TEMP TABLE mem09_vectors(id INTEGER PRIMARY KEY, embedding BLOB CHECK(length(embedding)<=256))"
        } else {
            "CREATE TEMP TABLE mem09_vectors(id INTEGER, embedding BLOB CHECK(length(embedding)<=256))"
        };
        db.execute_batch(sql)?;
    } else {
        db.execute("DELETE FROM temp.mem09_vectors", [])?;
    }
    db.execute(
        "INSERT INTO temp.mem09_vectors
        SELECT f.id,f.content_embedding
        FROM (SELECT id FROM main.memori_entity_fact WHERE entity_id=?1
              ORDER BY date_last_time DESC,num_times DESC,id DESC LIMIT ?2) AS recent
        CROSS JOIN main.memori_entity_fact AS f ON f.id=recent.id",
        params![entity, limit],
    )?;
    Ok("fill")
}
