use serde_json::json;
use std::collections::BTreeMap;
use std::time::Instant;
use tempfile::tempdir;
use vecsearch_core::{BinaryDocOp, Engine};
use vecsearch_dsl::{BulkAction, BulkOp, CreateIndexRequest, SearchRequest};

fn main() {
    let n_docs: usize = 4_000;
    let dims: usize = 384;

    let mut json_ops = Vec::with_capacity(n_docs);
    let mut bin_ops = Vec::with_capacity(n_docs);
    for i in 0..n_docs {
        let mut vec = vec![0.0f32; dims];
        vec[i % dims] = 1.0 + (i as f32) * 1e-4;
        vec[(i * 7 + 3) % dims] = -0.5;
        let packed: Vec<u8> = vec.iter().flat_map(|x| x.to_le_bytes()).collect();
        let id = format!("doc-{i:05}");
        let cat = format!("cat-{}", i % 8);
        json_ops.push(BulkOp {
            action: BulkAction::Index,
            index: None,
            id: id.clone(),
            source: Some(json!({ "title": format!("item {i}"), "cat": cat, "price": (i % 100) as f64, "emb": vec })),
        });
        bin_ops.push(BinaryDocOp {
            action: BulkAction::Index,
            id,
            source: Some(json!({ "title": format!("item {i}"), "cat": cat, "price": (i % 100) as f64 })),
            vectors: BTreeMap::from([("emb".to_string(), packed)]),
        });
    }

    let dir = tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    let make_map = |shards: u32| {
        CreateIndexRequest::parse_json(&format!(
            r#"{{
                "settings": {{ "number_of_shards": {shards}, "routing": "hash" }},
                "mappings": {{
                    "properties": {{
                        "title": {{ "type": "text" }},
                        "cat": {{ "type": "keyword" }},
                        "price": {{ "type": "double" }},
                        "emb": {{ "type": "knn_vector", "dimension": {dims}, "index_kind": "flat" }}
                    }}
                }}
            }}"#
        ))
        .unwrap()
    };

    engine.create_index("s1_json", &make_map(1)).unwrap();
    engine.create_index("s4_json", &make_map(4)).unwrap();
    engine.create_index("s4_bin", &make_map(4)).unwrap();

    let t1 = Instant::now();
    for chunk in json_ops.chunks(500) {
        engine.bulk("s1_json", chunk, None, false).unwrap();
    }
    let ms_s1_json = t1.elapsed().as_secs_f64() * 1000.0;

    let t2 = Instant::now();
    for chunk in json_ops.chunks(500) {
        engine.bulk("s4_json", chunk, None, false).unwrap();
    }
    let ms_s4_json = t2.elapsed().as_secs_f64() * 1000.0;

    let t3 = Instant::now();
    for chunk in bin_ops.chunks(500) {
        engine.bulk_binary("s4_bin", chunk, None, false).unwrap();
    }
    let ms_s4_bin = t3.elapsed().as_secs_f64() * 1000.0;

    let mut qv = vec![0.0f32; dims];
    qv[11] = 1.0;
    let q = SearchRequest::parse_json(&format!(
        r#"{{"knn":{{"field":"emb","vector":{},"k":10}},"aggs":{{"cats":{{"terms":{{"field":"cat","size":10}}}}}}}}"#,
        serde_json::to_string(&qv).unwrap()
    ))
    .unwrap();
    let r1 = engine.search("s1_json", &q, None).unwrap();
    let r4 = engine.search("s4_bin", &q, None).unwrap();
    assert_eq!(r1.hits.hits[0].id, r4.hits.hits[0].id);

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "docs": n_docs,
            "dims": dims,
            "ingest_1shard_json_ms": (ms_s1_json * 10.0).round() / 10.0,
            "ingest_4shard_json_ms": (ms_s4_json * 10.0).round() / 10.0,
            "ingest_4shard_binary_ms": (ms_s4_bin * 10.0).round() / 10.0,
            "speedup_4shard_binary_vs_1shard_json": ((ms_s1_json / ms_s4_bin) * 100.0).round() / 100.0,
            "oracle_top1_match": r1.hits.hits[0].id == r4.hits.hits[0].id,
        }))
        .unwrap()
    );
}
