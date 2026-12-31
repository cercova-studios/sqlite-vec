//! Import this module in a Memori 574b1ea3 host with rusqlite 0.32,
//! serde_json 1 and engine-orchestrator. The standalone selector crate
//! remains independent of Memori. Use the wide cosine extension.
#[path = "memori.rs"]
mod memori;
#[path = "select.rs"]
mod select;
pub use select::reader;

use engine_orchestrator::search::FactSearchResult;
use rusqlite::Connection;

/// Rank the dense top 50 for a resolved integer entity, returning five or
/// fewer facts. None searches the synchronized vec0 partition without a cap.
/// Join the caller's snapshot if one is already open.
pub fn search_five(
    db: &Connection,
    entity: i64,
    embedding: &[u8],
    cap: Option<usize>,
    text: &str,
) -> Result<Vec<FactSearchResult>, Box<dyn std::error::Error>> {
    let snapshot = if db.is_autocommit() {
        Some(db.unchecked_transaction()?)
    } else {
        None
    };
    let (_, hits) = select::top50(db, entity, embedding, cap)?;
    let winners = rank_five(db, entity, &hits, text)?;
    if let Some(tx) = snapshot {
        tx.commit()?;
    }
    Ok(winners)
}

fn rank_five(
    db: &Connection,
    entity: i64,
    hits: &select::Hits,
    text: &str,
) -> Result<Vec<FactSearchResult>, Box<dyn std::error::Error>> {
    let facts = memori::candidates(db, entity, hits)?;
    let mut winners = memori::rank(facts, 5, text);
    memori::hydrate(db, entity, &mut winners)?;
    Ok(winners)
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;

impl reader::Adaptive {
    /// Search with feedback from this reader's own SQLite pager.
    pub fn search_five(
        &mut self,
        entity: i64,
        embedding: &[u8],
        cap: Option<usize>,
        text: &str,
    ) -> Result<Vec<FactSearchResult>, Box<dyn std::error::Error>> {
        self.with_top50(entity, embedding, cap, |db, _, hits| {
            rank_five(db, entity, &hits, text)
        })
    }
}
