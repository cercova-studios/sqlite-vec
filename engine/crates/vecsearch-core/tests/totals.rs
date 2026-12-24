use serde_json::json;
use tempfile::tempdir;
use vecsearch_core::Engine;
use vecsearch_dsl::{CreateIndexRequest, SearchRequest};

#[test]
fn compound_totals_say_when_text_matches_were_capped() {
    let dir = tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    let mapping = CreateIndexRequest::parse_json(
        r#"{"mappings":{"properties":{"body":{"type":"text"},"kind":{"type":"keyword"}}}}"#,
    )
    .unwrap();
    engine.create_index("docs", &mapping).unwrap();
    let docs = (0..130)
        .map(|i| {
            let kind = if i < 100 { "a" } else { "b" };
            (format!("{i:03}"), json!({"body":"needle","kind":kind}))
        })
        .collect();
    engine.replace_documents("docs", &mapping, &docs).unwrap();
    let total = |query: serde_json::Value, size: usize| {
        let raw = json!({"query":query,"size":size}).to_string();
        let req = SearchRequest::parse_json(&raw).unwrap();
        let hits = engine.search("docs", &req, None).unwrap().hits;
        assert_eq!(hits.hits.len(), size.min(hits.total.value as usize));
        (hits.total.value, hits.total.relation)
    };
    let text = json!({"match":{"body":"needle"}});
    let only = |kind: &str| json!({"term":{"kind":kind}});
    let gte = |n| (n, "gte".to_string());
    let eq = |n| (n, "eq".to_string());

    assert_eq!(total(text.clone(), 100), gte(101));
    assert_eq!(total(json!({"bool":{"must":[text]}}), 100), gte(100));
    assert_eq!(total(json!({"bool":{"should":[text]}}), 100), gte(100));
    assert_eq!(total(json!({"bool":{"must":[text]}}), 130), eq(130));
    // Exactly the cap is still exact.
    assert_eq!(
        total(json!({"bool":{"must":[text],"filter":[only("a")]}}), 100),
        eq(100)
    );
    // Optional clauses only change scores, so capping them keeps the total.
    let optional = json!({"bool":{"must":[{"match_all":{}}],"should":[text]}});
    assert_eq!(total(optional, 100), eq(130));
}
