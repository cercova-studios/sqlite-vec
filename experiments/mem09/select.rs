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
