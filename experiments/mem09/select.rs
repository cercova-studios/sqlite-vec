//! Exact dense top 50 for Memori's integer IDs, SQLite JSON and wide cosine.
//! The caller maintains v(rowid,entity_id,embedding) in the same transaction
//! as the facts, with matching finite, nonzero float32 vectors. Pass None
//! only for unrestricted entity search. A cap always preserves recency order.
use rusqlite::{Connection, params};

pub const BOUNDED: &str = "
SELECT vec_cosine_topk(id,content_embedding,?2,50)
FROM memori_entity_fact WHERE id IN (
  SELECT id FROM memori_entity_fact WHERE entity_id=?1
  ORDER BY date_last_time DESC,num_times DESC,id DESC LIMIT ?3
)";

// Only pay for the ID snapshot when a compact pool could favor vec0.
// CASE evaluates one scorer. Span influences cost only, never membership.
const ADAPTIVE: &str = "
WITH eligible AS MATERIALIZED (
  SELECT id FROM memori_entity_fact WHERE entity_id=?1
  ORDER BY date_last_time DESC,num_times DESC,id DESC LIMIT ?3
), choice AS (
  SELECT count(*) >= 2048 AND max(id)-min(id) < 2*count(*) AS compact
  FROM eligible
)
SELECT compact, CASE WHEN compact THEN (
  SELECT json_group_array(json_array(rowid,1.0-distance)) FROM (
    SELECT rowid,distance FROM v
    WHERE entity_id=?1 AND embedding MATCH ?2 AND k=50
      AND rowid IN (SELECT id FROM eligible)
    ORDER BY distance
  )
) ELSE (
  SELECT vec_cosine_topk(id,content_embedding,?2,50)
  FROM memori_entity_fact WHERE id IN (SELECT id FROM eligible)
) END FROM choice";

pub type Hits = Vec<(i64, f32)>;

pub fn top50(
    db: &Connection,
    entity: i64,
    query: &[u8],
    cap: Option<usize>,
) -> Result<(&'static str, Hits), Box<dyn std::error::Error>> {
    let Some(limit) = cap else {
        let mut stmt = db.prepare(
            "SELECT rowid,distance FROM v WHERE entity_id=?1
             AND embedding MATCH ?2 AND k=50 ORDER BY distance",
        )?;
        let hits = stmt.query_map(params![entity, query], |r| {
            Ok((r.get(0)?, (1.0 - r.get::<_, f64>(1)?) as f32))
        })?;
        return Ok(("vec0", hits.collect::<rusqlite::Result<_>>()?));
    };
    let args = params![entity, query, limit];
    let (compact, encoded): (bool, String) = if limit < 2048 || query.len() < 384 * 4 {
        (false, db.query_row(BOUNDED, args, |r| r.get(0))?)
    } else {
        db.query_row(ADAPTIVE, args, |r| Ok((r.get(0)?, r.get(1)?)))?
    };
    let hits = serde_json::from_str(&encoded)?;
    Ok((if compact { "vec0" } else { "blob" }, hits))
}
