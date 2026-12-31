//! Host adapter for Memori's Rust engine-orchestrator (574b1ea3).
//! Import alongside select.rs in the host. Keep dense selection, ranking
//! and summary reads in one SQLite transaction. Only integer IDs are supported.
use engine_orchestrator::search::{
    FactCandidate, FactId, FactSearchResult,
    lexical::{dense_lexical_weights, tokenize},
    search_facts,
};
use rusqlite::{Connection, params};
use serde_json::json;

pub fn candidates(
    db: &Connection,
    entity: i64,
    hits: &[(i64, f32)],
) -> rusqlite::Result<Vec<FactCandidate>> {
    let mut stmt = db.prepare_cached(
        "SELECT content, date_created FROM memori_entity_fact WHERE id=? AND entity_id=?",
    )?;
    hits.iter()
        .map(|&(id, score)| {
            stmt.query_row(params![id, entity], |row| {
                Ok(FactCandidate {
                    id: FactId::Int(id),
                    content: row.get(0)?,
                    date_created: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    score,
                    summaries: Vec::new(),
                })
            })
        })
        .collect()
}

// BM25 needs document length and frequencies of query terms only.
// Preserve the original token count for weight selection, including repeats.
pub fn rank(facts: Vec<FactCandidate>, limit: usize, query: &str) -> Vec<FactSearchResult> {
    if facts.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut terms = tokenize(query);
    if terms.len() > 2 {
        return search_facts(facts, limit, Some(query));
    }
    let (dense, lexical) = dense_lexical_weights(terms.len());
    terms.dedup();
    let mut df = [0usize; 2];
    let mut total = 0;
    let mut stats = Vec::with_capacity(facts.len());
    for fact in &facts {
        let words = tokenize(&fact.content);
        total += words.len();
        let mut tf = [0usize; 2];
        for (i, term) in terms.iter().enumerate() {
            tf[i] = words.iter().filter(|word| *word == term).count();
            df[i] += usize::from(tf[i] != 0);
        }
        stats.push((words.len(), tf));
    }
    let n = facts.len() as f32;
    let avg = total as f32 / n;
    let idf = df.map(|count| {
        let d = count as f32;
        (1.0 + (n - d + 0.5) / (d + 0.5)).ln()
    });
    let mut peak = 0.0_f32;
    let mut ranked: Vec<_> = facts
        .into_iter()
        .zip(stats)
        .map(|(fact, (len, tf))| {
            let norm = if avg > 0.0 {
                0.25 + 0.75 * (len as f32 / avg)
            } else {
                1.0
            };
            let mut score = 0.0;
            for i in 0..terms.len() {
                let f = tf[i] as f32;
                score += idf[i] * ((f * 2.2) / (f + 1.2 * norm));
            }
            peak = peak.max(score);
            FactSearchResult {
                id: fact.id,
                content: fact.content,
                date_created: fact.date_created,
                summaries: fact.summaries,
                similarity: fact.score,
                rank_score: score,
            }
        })
        .collect();
    for fact in &mut ranked {
        let normalized = if peak > 0.0 {
            fact.rank_score / peak
        } else {
            0.0
        };
        fact.rank_score = dense * fact.similarity + lexical * normalized;
    }
    let by_score =
        |a: &FactSearchResult, b: &FactSearchResult| b.rank_score.total_cmp(&a.rank_score);
    if ranked.len() > limit {
        ranked.select_nth_unstable_by(limit, by_score);
        ranked.truncate(limit);
    }
    ranked.sort_unstable_by(by_score);
    ranked
}

pub fn hydrate(
    db: &Connection,
    entity: i64,
    winners: &mut [FactSearchResult],
) -> rusqlite::Result<()> {
    let mut stmt = db.prepare_cached(
        "SELECT c.summary, COALESCE(c.date_updated,c.date_created)
         FROM memori_entity_fact_mention m JOIN memori_conversation c ON c.id=m.conversation_id
         WHERE m.entity_id=? AND m.fact_id=? AND c.summary IS NOT NULL AND c.summary<>''
         ORDER BY m.conversation_id",
    )?;
    for winner in winners {
        let FactId::Int(id) = winner.id else {
            return Err(rusqlite::Error::InvalidQuery);
        };
        winner.summaries = stmt
            .query_map(params![entity, id], |row| {
                let content: String = row.get(0)?;
                let date = row.get::<_, Option<String>>(1)?.unwrap_or_default();
                Ok(json!({"content":content,"date_created":date}))
            })?
            .collect::<rusqlite::Result<_>>()?;
    }
    Ok(())
}
