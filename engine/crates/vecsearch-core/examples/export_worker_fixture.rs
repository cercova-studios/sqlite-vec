//! Generates a native-oracle parity fixture (`fixture.vsnap` + `cases.json`)
//! and a 2,500-passage synthetic `rsnair.tech` snapshot (`site2500.vsnap`) for
//! real JS Worker verification via `verify-worker-parity.mjs`.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use vecsearch_core::{Engine, PublicSnapshotOptions, SnapshotReader};
use vecsearch_dsl::{CreateIndexRequest, Fuzziness, SearchRequest, parse_bulk_ndjson};
use vecsearch_query::PaletteQuery;

fn main() {
    let out_dir = PathBuf::from(
        std::env::args()
            .nth(1)
            .expect("usage: export_worker_fixture <out-dir>"),
    );
    std::fs::create_dir_all(&out_dir).expect("create out dir");

    let db_dir = out_dir.join("_native_db");
    let _ = std::fs::remove_dir_all(&db_dir);
    let engine = Engine::open(&db_dir).expect("open engine");

    // 1. Versioned index with private fields, write history, deleted docs, ties, and `runing` fixture.
    let mapping = CreateIndexRequest::parse_json(
        r#"{
            "settings": { "versioned": true },
            "mappings": {
                "properties": {
                    "kind": { "type": "keyword" },
                    "title": { "type": "text" },
                    "url": { "type": "keyword" },
                    "passage": { "type": "text" },
                    "private_notes": { "type": "text" },
                    "emb": { "type": "knn_vector", "dimension": 4, "space_type": "cosine", "index_kind": "flat" }
                }
            }
        }"#,
    )
    .unwrap();
    engine.create_index("site", &mapping).unwrap();

    // Insert ties in reverse doc_id order (`tie-b` before `tie-a`) to prove canonical doc_id ASC tie-breaking.
    let ndjson = concat!(
        "{\"index\":{\"_id\":\"p-running\"}}\n",
        "{\"kind\":\"essays\",\"title\":\"Running SQLite in Workers\",\"url\":\"/essays/running-sqlite\",\"passage\":\"running distributed database queries locally in the browser\",\"private_notes\":\"TOP_SECRET_NOTE_ALPHA\",\"emb\":[1.0,0.0,0.0,0.0]}\n",
        "{\"index\":{\"_id\":\"p-ruining\"}}\n",
        "{\"kind\":\"bookmarks\",\"title\":\"Ruining Latency Budgets\",\"url\":\"/bookmarks/ruining-latency\",\"passage\":\"ruining cold start budgets with giant bundles\",\"private_notes\":\"TOP_SECRET_NOTE_BETA\",\"emb\":[0.2,0.98,0.0,0.0]}\n",
        "{\"index\":{\"_id\":\"p-vector-only\"}}\n",
        "{\"kind\":\"books\",\"title\":\"Designing Data Systems\",\"url\":\"/books/ddia\",\"passage\":\"storage engines transactions replication and consensus\",\"private_notes\":\"PRIVATE_BOOK_HIGHLIGHT\",\"emb\":[0.9,0.43589,0.0,0.0]}\n",
        "{\"index\":{\"_id\":\"p-far\"}}\n",
        "{\"kind\":\"bookmarks\",\"title\":\"Watercolor Pigments\",\"url\":\"/bookmarks/watercolor\",\"passage\":\"ultramarine blue and burnt sienna mixing guide\",\"private_notes\":\"PRIVATE_ART_NOTE\",\"emb\":[0.0,0.0,1.0,0.0]}\n",
        "{\"index\":{\"_id\":\"tie-b\"}}\n",
        "{\"kind\":\"essays\",\"title\":\"Canonical Tie Passage\",\"url\":\"/essays/tie-b\",\"passage\":\"identical cosine tie vector passage\",\"private_notes\":\"SECRET_TIE_B\",\"emb\":[0.0,0.0,0.0,1.0]}\n",
        "{\"index\":{\"_id\":\"tie-a\"}}\n",
        "{\"kind\":\"essays\",\"title\":\"Canonical Tie Passage\",\"url\":\"/essays/tie-a\",\"passage\":\"identical cosine tie vector passage\",\"private_notes\":\"SECRET_TIE_A\",\"emb\":[0.0,0.0,0.0,1.0]}\n",
        "{\"index\":{\"_id\":\"p-deleted\"}}\n",
        "{\"kind\":\"essays\",\"title\":\"Deleted Draft Running\",\"url\":\"/essays/deleted\",\"passage\":\"DELETED_DRAFT_CONTENT running\",\"private_notes\":\"DELETED_SECRET\",\"emb\":[1.0,0.0,0.0,0.0]}\n"
    );
    let ops = parse_bulk_ndjson(ndjson, Some("site")).unwrap();
    engine.bulk("site", &ops, Some("req-history-secret-001"), false).unwrap();

    // Delete `p-deleted` in a second versioned request so write history exists in `_requests`/`_changes`.
    let del_ops = parse_bulk_ndjson("{\"delete\":{\"_id\":\"p-deleted\"}}\n", Some("site")).unwrap();
    engine.bulk("site", &del_ops, Some("req-history-delete-002"), false).unwrap();

    let opts = PublicSnapshotOptions {
        public_fields: vec![
            "kind".into(),
            "title".into(),
            "url".into(),
            "passage".into(),
        ],
        vector_field: Some("emb".into()),
        include_vectors: true,
    };
    let snap = engine.export_public_snapshot("site", &opts).unwrap();
    let snap_bytes = snap.to_bytes().unwrap();
    std::fs::write(out_dir.join("fixture.vsnap"), &snap_bytes).unwrap();

    let mut native_reader = SnapshotReader::from_bytes(&snap_bytes).unwrap();

    let mut cases: Vec<Value> = Vec::new();

    // Case 1: Fuzzy-only `runing` (palette) + verify native LocalShard agrees on hit list!
    let dsl_runing = SearchRequest::parse_json(
        r#"{"size":5,"query":{"match":{"passage":{"query":"runing","fuzziness":"AUTO"}}}}"#,
    )
    .unwrap();
    let native_shard_runing = engine.search("site", &dsl_runing, None).unwrap();
    let pal_runing = PaletteQuery {
        query_text: Some("runing".into()),
        text_fields: Some(vec!["passage".into()]),
        fuzziness: Some(Fuzziness::Auto("AUTO".into())),
        size: 5,
        ..Default::default()
    };
    let native_pal_runing = native_reader.search_palette(&pal_runing).unwrap();
    let shard_runing_ids: Vec<String> = native_shard_runing.hits.hits.iter().map(|h| h.id.clone()).collect();
    let pal_runing_ids: Vec<String> = native_pal_runing.hits.iter().map(|h| h.id.clone()).collect();
    assert_eq!(shard_runing_ids, pal_runing_ids, "runing fuzzy mismatch between LocalShard and SnapshotReader");
    cases.push(json!({
        "name": "fuzzy_only_runing_palette",
        "kind": "palette",
        "query": pal_runing,
        "expected_ids": pal_runing_ids,
    }));

    // Case 2: Transposition `distribtued` + edit-2 `databse` (DSL replay).
    let dsl_trans = SearchRequest::parse_json(
        r#"{"size":5,"query":{"match":{"passage":{"query":"distribtued databse","fuzziness":"AUTO"}}}}"#,
    )
    .unwrap();
    let shard_trans = engine.search("site", &dsl_trans, None).unwrap();
    let snap_trans = native_reader.search_dsl(&dsl_trans).unwrap();
    let trans_ids: Vec<String> = shard_trans.hits.hits.iter().map(|h| h.id.clone()).collect();
    assert_eq!(trans_ids, snap_trans.hits.hits.iter().map(|h| h.id.clone()).collect::<Vec<_>>());
    cases.push(json!({
        "name": "fuzzy_transposition_and_edit2_dsl",
        "kind": "dsl",
        "query": dsl_trans,
        "expected_ids": trans_ids,
    }));

    // Case 3: Vector-only cosine with `min_similarity: 0.85` cutoff (exact score parity with LocalShard!).
    let dsl_vec = SearchRequest::parse_json(
        r#"{"size":5,"query":{"knn":{"field":"emb","vector":[1.0,0.0,0.0,0.0],"k":5,"min_similarity":0.85}}}"#,
    )
    .unwrap();
    let shard_vec = engine.search("site", &dsl_vec, None).unwrap();
    let snap_vec = native_reader.search_dsl(&dsl_vec).unwrap();
    let vec_ids: Vec<String> = shard_vec.hits.hits.iter().map(|h| h.id.clone()).collect();
    let vec_scores: Vec<f64> = shard_vec.hits.hits.iter().map(|h| h.score.unwrap()).collect();
    assert_eq!(vec_ids, vec!["p-running", "p-vector-only"]);
    assert_eq!(vec_ids, snap_vec.hits.hits.iter().map(|h| h.id.clone()).collect::<Vec<_>>());
    for (a, b) in vec_scores.iter().zip(snap_vec.hits.hits.iter().map(|h| h.score.unwrap())) {
        assert!((a - b).abs() <= 1e-5, "vector cosine score mismatch: {a} vs {b}");
    }
    cases.push(json!({
        "name": "vector_only_cosine_cutoff_dsl",
        "kind": "dsl",
        "query": dsl_vec,
        "expected_ids": vec_ids,
        "expected_scores": vec_scores,
    }));

    // Case 4: Hybrid (fuzzy text `runing` + cosine vector near `p-running` & `p-vector-only`, RRF fusion).
    let dsl_hybrid = SearchRequest::parse_json(
        r#"{
            "size": 5,
            "query": {
                "hybrid": {
                    "queries": [
                        { "match": { "passage": { "query": "runing", "fuzziness": "AUTO" } } },
                        { "knn": { "field": "emb", "vector": [0.95, 0.31225, 0.0, 0.0], "k": 5, "min_similarity": 0.5 } }
                    ],
                    "rrf_k": 60.0
                }
            }
        }"#,
    )
    .unwrap();
    let shard_hyb = engine.search("site", &dsl_hybrid, None).unwrap();
    let snap_hyb = native_reader.search_dsl(&dsl_hybrid).unwrap();
    let hyb_ids: Vec<String> = shard_hyb.hits.hits.iter().map(|h| h.id.clone()).collect();
    let hyb_scores: Vec<f64> = shard_hyb.hits.hits.iter().map(|h| h.score.unwrap()).collect();
    assert_eq!(hyb_ids, snap_hyb.hits.hits.iter().map(|h| h.id.clone()).collect::<Vec<_>>());
    cases.push(json!({
        "name": "hybrid_fuzzy_plus_cosine_rrf_dsl",
        "kind": "dsl",
        "query": dsl_hybrid,
        "expected_ids": hyb_ids,
        "expected_scores": hyb_scores,
    }));

    // Case 5: Exact tie (`tie-a` vs `tie-b` inserted in reverse rowid order -> must return `tie-a` then `tie-b`).
    let dsl_tie = SearchRequest::parse_json(
        r#"{"size":5,"query":{"knn":{"field":"emb","vector":[0.0,0.0,0.0,1.0],"k":2,"min_similarity":0.99}}}"#,
    )
    .unwrap();
    let shard_tie = engine.search("site", &dsl_tie, None).unwrap();
    let tie_ids: Vec<String> = shard_tie.hits.hits.iter().map(|h| h.id.clone()).collect();
    assert_eq!(tie_ids, vec!["tie-a", "tie-b"]);
    cases.push(json!({
        "name": "exact_vector_tie_doc_id_order",
        "kind": "dsl",
        "query": dsl_tie,
        "expected_ids": tie_ids,
    }));

    // Case 6: Filtered palette query (`kind: ["books"]`).
    let mut filter_terms = BTreeMap::new();
    filter_terms.insert("kind".to_string(), vec!["books".to_string()]);
    let pal_filtered = PaletteQuery {
        query_vector: Some(vec![1.0, 0.0, 0.0, 0.0]),
        filter_terms,
        min_similarity: Some(0.5),
        size: 5,
        ..Default::default()
    };
    let native_filt = native_reader.search_palette(&pal_filtered).unwrap();
    cases.push(json!({
        "name": "filtered_palette_books_only",
        "kind": "palette",
        "query": pal_filtered,
        "expected_ids": native_filt.hits.iter().map(|h| h.id.clone()).collect::<Vec<_>>(),
    }));

    // Case 7 & 8: Empty / miss results (unknown term + impossible cutoff + blank query).
    let pal_miss = PaletteQuery {
        query_text: Some("zzzznonexistent".into()),
        fuzziness: Some(Fuzziness::Auto("AUTO".into())),
        size: 5,
        ..Default::default()
    };
    assert!(native_reader.search_palette(&pal_miss).unwrap().hits.is_empty());
    cases.push(json!({
        "name": "empty_miss_fuzzy",
        "kind": "palette",
        "query": pal_miss,
        "expected_ids": [],
    }));

    let pal_blank = PaletteQuery::default();
    assert!(native_reader.search_palette(&pal_blank).unwrap().hits.is_empty());
    cases.push(json!({
        "name": "empty_blank_query",
        "kind": "palette",
        "query": pal_blank,
        "expected_ids": [],
    }));

    let manifest = json!({
        "forbidden_strings": [
            "TOP_SECRET_NOTE_ALPHA",
            "TOP_SECRET_NOTE_BETA",
            "PRIVATE_BOOK_HIGHLIGHT",
            "PRIVATE_ART_NOTE",
            "SECRET_TIE_A",
            "SECRET_TIE_B",
            "DELETED_DRAFT_CONTENT",
            "DELETED_SECRET",
            "req-history-secret-001",
            "req-history-delete-002",
            "private_notes"
        ],
        "cases": cases,
    });
    std::fs::write(
        out_dir.join("cases.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    // 2. Build a 2,500-passage synthetic `rsnair.tech` snapshot for cold lexicon build vs warm timing.
    let site_mapping = CreateIndexRequest::parse_json(
        r#"{
            "mappings": {
                "properties": {
                    "kind": { "type": "keyword" },
                    "title": { "type": "text" },
                    "url": { "type": "keyword" },
                    "passage": { "type": "text" },
                    "emb": { "type": "knn_vector", "dimension": 64, "space_type": "cosine", "index_kind": "flat" }
                }
            }
        }"#,
    )
    .unwrap();
    engine.create_index("site2500", &site_mapping).unwrap();

    let kinds = ["bookmarks", "books", "essays"];
    let topics = [
        "running", "distributed", "sqlite", "database", "vector", "hybrid", "ranking",
        "compiler", "systems", "memory", "storage", "wasm", "browser", "worker",
        "search", "symspell", "fuzzy", "cosine", "retrieval", "transaction",
    ];
    let mut bulk = String::new();
    for i in 0..2500usize {
        let kind = kinds[i % kinds.len()];
        let t1 = topics[i % topics.len()];
        let t2 = topics[(i * 7 + 3) % topics.len()];
        let mut vec = vec![0.0f32; 64];
        vec[i % 64] = 1.0;
        vec[(i * 5 + 1) % 64] = 0.35;
        bulk.push_str(&format!("{{\"index\":{{\"_id\":\"doc-{i:04}\"}}}}\n"));
        bulk.push_str(&format!(
            "{{\"kind\":\"{kind}\",\"title\":\"{t1} {t2} note {i}\",\"url\":\"/{kind}/doc-{i:04}\",\"passage\":\"passage {i} exploring {t1} and {t2} term{i} architecture\",\"emb\":{}}}\n",
            serde_json::to_string(&vec).unwrap()
        ));
    }
    let ops2 = parse_bulk_ndjson(&bulk, Some("site2500")).unwrap();
    engine.bulk("site2500", &ops2, None, false).unwrap();

    let snap2500 = engine
        .export_public_snapshot(
            "site2500",
            &PublicSnapshotOptions {
                public_fields: vec!["kind".into(), "title".into(), "url".into(), "passage".into()],
                vector_field: Some("emb".into()),
                include_vectors: true,
            },
        )
        .unwrap();
    std::fs::write(out_dir.join("site2500.vsnap"), snap2500.to_bytes().unwrap()).unwrap();
    let (split_text, split_int8) = snap2500
        .to_split_bytes(vecsearch_core::VectorQuantization::Int8)
        .unwrap();
    std::fs::write(out_dir.join("site2500-text.vsnap"), &split_text).unwrap();
    std::fs::write(out_dir.join("site2500-vec-int8.vvec"), &split_int8).unwrap();

    let _ = std::fs::remove_dir_all(&db_dir);
    println!("Exported worker fixtures to {}", out_dir.display());
}
