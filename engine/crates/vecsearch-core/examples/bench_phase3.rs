use serde_json::json;
use std::collections::HashSet;
use std::time::Instant;
use tempfile::tempdir;
use vecsearch_core::Engine;
use vecsearch_dsl::{BulkAction, BulkOp, CreateIndexRequest, SearchRequest};

fn lcg(seed: &mut u64) -> f32 {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    let bits = ((*seed >> 40) as u32) as f32 / (1u32 << 24) as f32;
    bits * 2.0 - 1.0
}

fn percentile_ms(samples: &mut [f64], p: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let idx = ((samples.len() as f64 - 1.0) * p).round() as usize;
    samples[idx.min(samples.len() - 1)]
}

fn main() {
    let mut n_docs: usize = 5_000;
    let mut dims: usize = 64;
    let mut n_queries: usize = 30;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--docs" => n_docs = args.next().unwrap().parse().unwrap(),
            "--dims" => dims = args.next().unwrap().parse().unwrap(),
            "--queries" => n_queries = args.next().unwrap().parse().unwrap(),
            _ => {}
        }
    }

    let dir = tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();

    let hnsw_map = CreateIndexRequest::parse_json(&format!(
        r#"{{
            "mappings": {{
                "properties": {{
                    "title": {{ "type": "text" }},
                    "category": {{ "type": "keyword" }},
                    "price": {{ "type": "double" }},
                    "emb": {{
                        "type": "knn_vector",
                        "dimension": {dims},
                        "space_type": "l2",
                        "index_kind": "hnsw",
                        "index_options": {{ "m": 16, "ef_construction": 64, "ef_search": 64, "cache_mb": 64 }}
                    }}
                }}
            }}
        }}"#
    ))
    .unwrap();
    let flat_map = CreateIndexRequest::parse_json(&format!(
        r#"{{
            "mappings": {{
                "properties": {{
                    "title": {{ "type": "text" }},
                    "category": {{ "type": "keyword" }},
                    "price": {{ "type": "double" }},
                    "emb": {{
                        "type": "knn_vector",
                        "dimension": {dims},
                        "space_type": "l2",
                        "index_kind": "flat"
                    }}
                }}
            }}
        }}"#
    ))
    .unwrap();
    engine.create_index("bench_hnsw", &hnsw_map).unwrap();
    engine.create_index("bench_oracle", &flat_map).unwrap();

    let words = [
        "distributed", "embedded", "database", "vector", "retrieval", "analytics",
        "search", "ranking", "quantized", "columnar", "transactional", "sqlite",
        "storage", "hybrid", "streaming", "faceted", "semantic", "indexing",
    ];
    let cats = ["rare", "electronics", "books", "outdoor", "home", "tools"];

    let mut seed = 42u64;
    let mut ops = Vec::with_capacity(n_docs);
    for i in 0..n_docs {
        // Correlated predicate: "rare" (~1%) lives near a distinct corner of vector space.
        let cat = if i % 100 == 0 {
            "rare"
        } else {
            cats[1 + (i % (cats.len() - 1))]
        };
        let mut vec = vec![0.0f32; dims];
        for v in &mut vec {
            *v = lcg(&mut seed);
        }
        let cluster = i % 8;
        vec[cluster] += 2.0;
        if cat == "rare" {
            vec[dims - 1] += 2.5;
        }
        let title = format!(
            "{} {} {} item {}",
            words[i % words.len()],
            words[(i * 7 + 3) % words.len()],
            words[(i * 13 + 5) % words.len()],
            i
        );
        ops.push(BulkOp {
            action: BulkAction::Index,
            index: None,
            id: format!("doc-{i}"),
            source: Some(json!({
                "title": title,
                "category": cat,
                "price": (10 + (i % 500)) as f64,
                "emb": vec,
            })),
        });
    }

    let t0 = Instant::now();
    for chunk in ops.chunks(500) {
        engine.bulk("bench_hnsw", chunk, None, false).unwrap();
    }
    let ingest_hnsw_ms = t0.elapsed().as_secs_f64() * 1000.0;

    for chunk in ops.chunks(1000) {
        engine.bulk("bench_oracle", chunk, None, false).unwrap();
    }

    // Warm SymSpell lexicon once.
    let warmup = SearchRequest::parse_json(
        r#"{"query":{"match":{"title":{"query":"distribtued","fuzziness":"AUTO"}}},"size":1}"#,
    )
    .unwrap();
    let _ = engine.search("bench_hnsw", &warmup, None).unwrap();

    let mut hybrid_ms = Vec::with_capacity(n_queries);
    let mut rare_ms = Vec::with_capacity(n_queries);
    let mut broad_ms = Vec::with_capacity(n_queries);
    let mut rare_recall = 0.0f64;
    let mut broad_recall = 0.0f64;

    let typos = ["distribtued", "embeded", "databse", "vectro", "retrievl", "qunatized"];

    for q_idx in 0..n_queries {
        let mut qv = vec![0.0f32; dims];
        for v in &mut qv {
            *v = lcg(&mut seed);
        }
        qv[q_idx % 8] += 2.0;

        // 1. Hybrid (SymSpell typo + HNSW) + terms & stats aggs
        let typo = typos[q_idx % typos.len()];
        let h_req = SearchRequest::parse_json(&format!(
            r#"{{
                "query": {{
                    "hybrid": {{
                        "queries": [
                            {{ "match": {{ "title": {{ "query": "{typo}", "fuzziness": "AUTO" }} }} }},
                            {{ "knn": {{ "field": "emb", "vector": {}, "k": 20 }} }}
                        ]
                    }}
                }},
                "aggs": {{
                    "by_cat": {{ "terms": {{ "field": "category", "size": 10 }} }},
                    "prices": {{ "stats": {{ "field": "price" }} }}
                }},
                "size": 10
            }}"#,
            serde_json::to_string(&qv).unwrap()
        ))
        .unwrap();
        let t = Instant::now();
        let h_resp = engine.search("bench_hnsw", &h_req, None).unwrap();
        hybrid_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        assert!(!h_resp.hits.hits.is_empty());

        // 2. Correlated rare (1%) filtered KNN vs exact oracle
        let mut q_rare = qv.clone();
        q_rare[dims - 1] += 2.5;
        let rare_req = SearchRequest::parse_json(&format!(
            r#"{{
                "knn": {{ "field": "emb", "vector": {}, "k": 10, "filter": {{ "term": {{ "category": "rare" }} }} }},
                "size": 10
            }}"#,
            serde_json::to_string(&q_rare).unwrap()
        ))
        .unwrap();
        let t = Instant::now();
        let r_hnsw = engine.search("bench_hnsw", &rare_req, None).unwrap();
        rare_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        let r_oracle = engine.search("bench_oracle", &rare_req, None).unwrap();
        let oracle_set: HashSet<&str> = r_oracle.hits.hits.iter().map(|h| h.id.as_str()).collect();
        let overlap = r_hnsw
            .hits
            .hits
            .iter()
            .filter(|h| oracle_set.contains(h.id.as_str()))
            .count();
        rare_recall += overlap as f64 / oracle_set.len().max(1) as f64;

        // 3. Broad (~20%) filtered KNN vs exact oracle
        let broad_req = SearchRequest::parse_json(&format!(
            r#"{{
                "knn": {{ "field": "emb", "vector": {}, "k": 10, "filter": {{ "term": {{ "category": "electronics" }} }} }},
                "size": 10
            }}"#,
            serde_json::to_string(&qv).unwrap()
        ))
        .unwrap();
        let t = Instant::now();
        let b_hnsw = engine.search("bench_hnsw", &broad_req, None).unwrap();
        broad_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        let b_oracle = engine.search("bench_oracle", &broad_req, None).unwrap();
        let b_set: HashSet<&str> = b_oracle.hits.hits.iter().map(|h| h.id.as_str()).collect();
        let b_overlap = b_hnsw
            .hits
            .hits
            .iter()
            .filter(|h| b_set.contains(h.id.as_str()))
            .count();
        broad_recall += b_overlap as f64 / b_set.len().max(1) as f64;
    }

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "docs": n_docs,
            "dims": dims,
            "queries": n_queries,
            "ingest_hnsw_ms": (ingest_hnsw_ms * 10.0).round() / 10.0,
            "hybrid_fuzzy_faceted_p50_ms": (percentile_ms(&mut hybrid_ms, 0.50) * 100.0).round() / 100.0,
            "hybrid_fuzzy_faceted_p95_ms": (percentile_ms(&mut hybrid_ms, 0.95) * 100.0).round() / 100.0,
            "filtered_rare_1pct_p50_ms": (percentile_ms(&mut rare_ms, 0.50) * 100.0).round() / 100.0,
            "filtered_rare_1pct_p95_ms": (percentile_ms(&mut rare_ms, 0.95) * 100.0).round() / 100.0,
            "filtered_rare_1pct_recall_at_10": ((rare_recall / n_queries as f64) * 1000.0).round() / 1000.0,
            "filtered_broad_20pct_p50_ms": (percentile_ms(&mut broad_ms, 0.50) * 100.0).round() / 100.0,
            "filtered_broad_20pct_p95_ms": (percentile_ms(&mut broad_ms, 0.95) * 100.0).round() / 100.0,
            "filtered_broad_20pct_recall_at_10": ((broad_recall / n_queries as f64) * 1000.0).round() / 1000.0,
        }))
        .unwrap()
    );
}
