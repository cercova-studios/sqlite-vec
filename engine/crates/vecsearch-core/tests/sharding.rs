use tempfile::tempdir;
use vecsearch_core::Engine;
use vecsearch_dsl::{CreateIndexRequest, SearchRequest, parse_bulk_ndjson};

#[test]
fn known_sparse_fallback_counts_queries_once_across_shards_and_segments() {
    use serde_json::json;
    use vecsearch_core::engine::ColdSearchCounters;

    let dir = tempdir().unwrap();
    let mut engine = Engine::open(dir.path()).unwrap();
    let map = CreateIndexRequest::parse_json(r#"{
        "settings":{"storage":"tiered","routing":"tenant","routing_field":"tenant"},
        "mappings":{"properties":{"tenant":{"type":"keyword"},"v":{"type":"knn_vector","dimension":1}}}
    }"#).unwrap();
    engine.create_index("docs", &map).unwrap();
    for batch in 0..2 {
        let mut data = String::new();
        for tenant in ["a", "b"] {
            for i in 0..64 {
                let mut doc = json!({"tenant": tenant});
                if i != 0 || (tenant == "b" && batch == 1) {
                    doc["v"] = json!([i]);
                }
                data.push_str(&format!(
                    "{{\"index\":{{\"_id\":\"{batch}-{tenant}-{i}\"}}}}\n{doc}\n"
                ));
            }
        }
        let ops = parse_bulk_ndjson(&data, Some("docs")).unwrap();
        assert!(!engine.bulk("docs", &ops, None, false).unwrap().errors);
        assert_eq!(engine.optimize("docs", false).unwrap().new_segments, 2);
    }
    let small = SearchRequest::parse_json(r#"{"knn":{"field":"v","vector":[0],"k":1}}"#).unwrap();
    let expected = engine.search("docs", &small, None).unwrap().hits;
    assert_eq!(engine.cold_search_counters(), None);
    drop(engine);
    engine = Engine::open(dir.path()).unwrap();
    engine.enable_cold_search_counters();
    let first = engine.search("docs", &small, None).unwrap();
    assert_eq!(first.hits, expected);
    assert_eq!(
        engine.cold_search_counters().unwrap(),
        ColdSearchCounters {
            queries: 1,
            cold_rows_scanned: 256,
            ..Default::default()
        }
    );
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| assert_eq!(engine.search("docs", &small, None).unwrap().hits, expected));
        }
    });
    for body in [
        r#"{"knn":{"field":"v","vector":[0],"k":3}}"#,
        r#"{"knn":{"field":"v","vector":[0],"k":1,"filter":{"term":{"tenant":"a"}}}}"#,
        r#"{"query":{"match_all":{}}}"#,
    ] {
        engine
            .search("docs", &SearchRequest::parse_json(body).unwrap(), None)
            .unwrap();
    }
    assert!(engine.search("missing", &small, None).is_err());
    assert_eq!(
        engine.cold_search_counters().unwrap(),
        ColdSearchCounters {
            queries: 8,
            known_sparse_queries: 4,
            cold_rows_scanned: 6 * 256 + 128,
            known_sparse_rows_scanned: 4 * 192,
        }
    );
}

#[test]
fn hash_sharding_matches_single_shard_oracle_on_hits_pagination_sort_and_aggs() {
    let dir = tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();

    let single_map = CreateIndexRequest::parse_json(
        r#"{
            "settings": { "number_of_shards": 1, "routing": "hash" },
            "mappings": {
                "properties": {
                    "title": { "type": "text" },
                    "cat": { "type": "keyword" },
                    "price": { "type": "double" },
                    "emb": { "type": "knn_vector", "dimension": 8, "index_kind": "flat" }
                }
            }
        }"#,
    )
    .unwrap();
    let mut sharded_map = single_map.clone();
    sharded_map.settings.number_of_shards = 4;

    engine.create_index("oracle1", &single_map).unwrap();
    engine.create_index("sharded4", &sharded_map).unwrap();
    assert_eq!(engine.shard_keys("sharded4").unwrap().len(), 4);

    let cats = ["alpha", "beta", "gamma", "delta"];
    let mut ndjson = String::new();
    for i in 0..80usize {
        let mut vec = vec![-0.2f32; 8];
        vec[i % 8] = 1.0 + (i as f32) * 0.01;
        ndjson.push_str(&format!("{{\"index\":{{\"_id\":\"doc-{i:03}\"}}}}\n"));
        ndjson.push_str(&format!(
            "{{\"title\":\"distributed search doc {i}\",\"cat\":\"{}\",\"price\":{}.0,\"emb\":{}}}\n",
            cats[i % cats.len()],
            10 + (i * 3) % 90,
            serde_json::to_string(&vec).unwrap()
        ));
    }

    let ops1 = parse_bulk_ndjson(&ndjson, Some("oracle1")).unwrap();
    let ops4 = parse_bulk_ndjson(&ndjson, Some("sharded4")).unwrap();
    engine.bulk("oracle1", &ops1, None, false).unwrap();
    engine.bulk("sharded4", &ops4, None, false).unwrap();

    // 1. Exact KNN + pagination (from=2, size=5) + global terms/range/stats aggs parity.
    let req = SearchRequest::parse_json(
        r#"{
            "knn": { "field": "emb", "vector": [-0.2, -0.2, 1.12, -0.2, -0.2, -0.2, -0.2, -0.2], "k": 10 },
            "from": 2,
            "size": 5,
            "aggs": {
                "cats": { "terms": { "field": "cat", "size": 10 } },
                "prices": { "stats": { "field": "price" } }
            }
        }"#,
    )
    .unwrap();
    let r1 = engine.search("oracle1", &req, None).unwrap();
    let r4 = engine.search("sharded4", &req, None).unwrap();
    assert_eq!(r4.shards.total, 4);
    assert_eq!(r4.shards.successful, 4);
    assert_eq!(r4.shards.skipped, 0);
    let ids1: Vec<&str> = r1.hits.hits.iter().map(|h| h.id.as_str()).collect();
    let ids4: Vec<&str> = r4.hits.hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(ids4, ids1);

    // 2. Global sort + full-corpus aggs parity against single-shard oracle.
    let agg_req = SearchRequest::parse_json(
        r#"{
            "query": { "range": { "price": { "gte": 20, "lte": 70 } } },
            "sort": [{ "price": "desc" }],
            "from": 1,
            "size": 6,
            "aggs": {
                "cats": { "terms": { "field": "cat", "size": 10 } },
                "bands": { "range": { "field": "price", "ranges": [ { "to": 40 }, { "from": 40 } ] } },
                "prices": { "stats": { "field": "price" } }
            }
        }"#,
    )
    .unwrap();
    let a1 = engine.search("oracle1", &agg_req, None).unwrap();
    let a4 = engine.search("sharded4", &agg_req, None).unwrap();
    assert_eq!(a4.hits.total.value, a1.hits.total.value);
    assert_eq!(a4.aggregations, a1.aggregations);
    let p1: Vec<f64> = a1
        .hits
        .hits
        .iter()
        .map(|h| h.source.as_ref().unwrap()["price"].as_f64().unwrap())
        .collect();
    let p4: Vec<f64> = a4
        .hits
        .hits
        .iter()
        .map(|h| h.source.as_ref().unwrap()["price"].as_f64().unwrap())
        .collect();
    assert_eq!(p4, p1);
}

#[test]
fn tenant_and_time_sharding_prune_ineligible_shards_and_reopen() {
    let dir = tempdir().unwrap();
    {
        let engine = Engine::open(dir.path()).unwrap();

        // Tenant-routed index
        let tenant_map = CreateIndexRequest::parse_json(
            r#"{
                "settings": { "routing": "tenant", "routing_field": "org", "versioned": true },
                "mappings": {
                    "properties": {
                        "org": { "type": "keyword" },
                        "title": { "type": "text" },
                        "emb": { "type": "knn_vector", "dimension": 2 }
                    }
                }
            }"#,
        )
        .unwrap();
        engine.create_index("saas", &tenant_map).unwrap();
        let ops = parse_bulk_ndjson(
            concat!(
                "{\"index\":{\"_id\":\"t1\"}}\n",
                "{\"org\":\"acme\",\"title\":\"acme roadmap\",\"emb\":[1,0]}\n",
                "{\"index\":{\"_id\":\"t2\"}}\n",
                "{\"org\":\"beta\",\"title\":\"beta billing\",\"emb\":[0,1]}\n",
                "{\"index\":{\"_id\":\"t3\"}}\n",
                "{\"org\":\"gamma\",\"title\":\"gamma roadmap\",\"emb\":[0.9,0.1]}\n"
            ),
            Some("saas"),
        )
        .unwrap();
        engine.bulk("saas", &ops, Some("req-t1"), false).unwrap();
        assert_eq!(engine.shard_keys("saas").unwrap().len(), 3);

        // Term filter on routing_field ("org": "acme") prunes 2 of 3 shards!
        let q = SearchRequest::parse_json(
            r#"{"query":{"bool":{"must":[{"match":{"title":"roadmap"}}],"filter":[{"term":{"org":"acme"}}]}}}"#,
        )
        .unwrap();
        let resp = engine.search("saas", &q, None).unwrap();
        assert_eq!(resp.shards.total, 3);
        assert_eq!(resp.shards.successful, 1);
        assert_eq!(resp.shards.skipped, 2);
        assert_eq!(resp.hits.hits.len(), 1);
        assert_eq!(resp.hits.hits[0].id, "t1");

        // Time-routed index (1-day buckets)
        let time_map = CreateIndexRequest::parse_json(
            r#"{
                "settings": { "routing": "time", "routing_field": "ts", "time_bucket_secs": 86400 },
                "mappings": {
                    "properties": {
                        "ts": { "type": "date" },
                        "msg": { "type": "text" }
                    }
                }
            }"#,
        )
        .unwrap();
        engine.create_index("logs", &time_map).unwrap();
        let log_ops = parse_bulk_ndjson(
            concat!(
                "{\"index\":{\"_id\":\"e1\"}}\n",
                "{\"ts\":86400,\"msg\":\"day 1 boot\"}\n",
                "{\"index\":{\"_id\":\"e2\"}}\n",
                "{\"ts\":172800,\"msg\":\"day 2 error\"}\n",
                "{\"index\":{\"_id\":\"e3\"}}\n",
                "{\"ts\":259200,\"msg\":\"day 3 error\"}\n"
            ),
            Some("logs"),
        )
        .unwrap();
        engine.bulk("logs", &log_ops, None, false).unwrap();
        assert_eq!(engine.shard_keys("logs").unwrap().len(), 3);

        // Range query covering only day 2 prunes day 1 and day 3 buckets!
        let day2 = SearchRequest::parse_json(
            r#"{"query":{"range":{"ts":{"gte":172800,"lt":259200}}},"aggs":{"per_day":{"date_histogram":{"field":"ts","fixed_interval":"1d"}}}}"#,
        )
        .unwrap();
        let lr = engine.search("logs", &day2, None).unwrap();
        assert_eq!(lr.shards.total, 3);
        assert_eq!(lr.shards.successful, 1);
        assert_eq!(lr.shards.skipped, 2);
        assert_eq!(lr.hits.hits[0].id, "e2");

        // Multi-shard Session undo reverts across all 3 tenant shards cleanly.
        engine.undo("saas", "req-t1", false).unwrap();
        assert_eq!(
            engine
                .list_indices()
                .unwrap()
                .into_iter()
                .find(|i| i.index == "saas")
                .unwrap()
                .docs_count,
            0
        );
    }

    // Verify sharded directories reopen cleanly from disk.
    let reopened = Engine::open(dir.path()).unwrap();
    assert_eq!(reopened.shard_keys("logs").unwrap().len(), 3);
    let all_logs = reopened
        .search("logs", &SearchRequest::default(), None)
        .unwrap();
    assert_eq!(all_logs.hits.total.value, 3);
}
