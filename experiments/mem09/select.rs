//! Exact dense top 50 for Memori integer IDs and nonzero finite float32
//! vectors. Requires wide cosine. Only unrestricted searches (None) need
//! a vec0 table synchronized with the canonical facts in the same transaction.
use rusqlite::{Connection, params};

#[path = "reader.rs"]
pub mod reader;

// Keep the limited ID stream on the outside of the join. A matching
// recency index can feed it directly. Otherwise SQLite sorts only keys
// and IDs before we fetch the selected embeddings by primary key.
pub const BOUNDED: &str = "
SELECT vec_cosine_topk(f.id, f.content_embedding, ?2, 50)
FROM (SELECT id FROM memori_entity_fact WHERE entity_id=?1
      ORDER BY date_last_time DESC,num_times DESC,id DESC LIMIT ?3) AS recent
CROSS JOIN memori_entity_fact AS f ON f.id=recent.id";

pub type Hits = Vec<(i64, f32)>;

pub fn top50(
    db: &Connection,
    entity: i64,
    query: &[u8],
    cap: Option<usize>,
) -> Result<(&'static str, Hits), Box<dyn std::error::Error>> {
    if let Some(limit) = cap {
        let encoded: String = db
            .prepare_cached(BOUNDED)?
            .query_row(params![entity, query, limit], |r| r.get(0))?;
        return Ok(("blob", serde_json::from_str(&encoded)?));
    }

    let mut stmt = db.prepare_cached(
        "SELECT rowid,distance FROM v WHERE entity_id=?1
         AND embedding MATCH ?2 AND k=50 ORDER BY distance",
    )?;
    let hits = stmt.query_map(params![entity, query], |r| {
        Ok((r.get(0)?, (1.0 - r.get::<_, f64>(1)?) as f32))
    })?;
    Ok(("vec0", hits.collect::<rusqlite::Result<_>>()?))
}

type Error = Box<dyn std::error::Error>;
impl reader::Adaptive {
    /// Run a read-only ranking tail inside the same snapshot as dense selection.
    /// Keep transaction control and the temp table private to this reader.
    pub fn with_top50<T>(
        &mut self,
        entity: i64,
        query: &[u8],
        cap: Option<usize>,
        finish: impl FnOnce(&Connection, &'static str, Hits) -> Result<T, Error>,
    ) -> Result<T, Error> {
        if let Some(limit) = self.compact_limit(entity, query, cap)? {
            return self.small(entity, query, limit, finish);
        }
        self.run(entity, cap, |db| {
            let tx = db
                .is_autocommit()
                .then(|| db.unchecked_transaction())
                .transpose()?;
            let (route, hits) = top50(db, entity, query, cap)?;
            let out = finish(db, route, hits)?;
            if let Some(tx) = tx {
                tx.commit()?;
            }
            Ok(out)
        })
    }

    fn small<T>(
        &mut self,
        entity: i64,
        query: &[u8],
        limit: usize,
        finish: impl FnOnce(&Connection, &'static str, Hits) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let tx = self.connection().unchecked_transaction()?;
        // Pin main before reading its connection-local change counter.
        tx.prepare_cached("SELECT rootpage FROM main.sqlite_schema LIMIT 1")?
            .exists([])?;
        let version: i64 = tx
            .prepare_cached("PRAGMA main.data_version")?
            .query_row([], |r| r.get(0))?;
        let key = (entity, limit, version);
        let rebuild = self.cached_version != Some(key);
        if rebuild {
            if self.cached_version.is_none() {
                tx.execute_batch("CREATE TEMP TABLE mem09_vectors(id INTEGER, embedding BLOB CHECK(length(embedding)<=256))")?;
            } else {
                tx.execute("DELETE FROM temp.mem09_vectors", [])?;
            }
            tx.execute(
                "INSERT INTO temp.mem09_vectors
                SELECT f.id,f.content_embedding
                FROM (SELECT id FROM main.memori_entity_fact WHERE entity_id=?1
                      ORDER BY date_last_time DESC,num_times DESC,id DESC LIMIT ?2) AS recent
                CROSS JOIN main.memori_entity_fact AS f ON f.id=recent.id",
                rusqlite::params![entity, limit],
            )?;
        }
        let encoded: String = tx
            .prepare_cached("SELECT vec_cosine_topk(id,embedding,?1,50) FROM temp.mem09_vectors")?
            .query_row([query], |r| r.get(0))?;
        let out = finish(
            &tx,
            if rebuild { "fill" } else { "compact" },
            serde_json::from_str(&encoded)?,
        )?;
        tx.commit()?;
        self.cached_version = Some(key);
        Ok(out)
    }
}
