use super::*;
use engine_orchestrator::search::{FactCandidate, FactId, search_facts};
use serde_json::json;

#[test]
fn compare_to_stock_ranker() {
    let docs = [
        "the an",
        "red blue",
        "red RED red",
        "Blue!",
        "café 123",
        "",
        "blue red green",
    ];
    for count in [0, 1, 5, 20, 50] {
        let facts: Vec<_> = (0..count)
            .map(|i| FactCandidate {
                id: FactId::Int(i as i64 - 12),
                content: docs[i % docs.len()].into(),
                score: (i % 4) as f32 * 0.25 - 0.5,
                date_created: i.to_string(),
                summaries: vec![],
            })
            .collect();
        for text in [
            "",
            "the an",
            "red",
            "RED red",
            "red blue",
            "blue red",
            "café 123",
            "nope",
            "red green blue",
        ] {
            for k in [0, 1, 5, 50] {
                let stock = search_facts(facts.clone(), k, Some(text));
                let actual = memori::rank(facts.clone(), k, text);
                assert_eq!(actual.len(), stock.len());
                for (a, b) in actual.iter().zip(stock) {
                    assert_eq!(a.id, b.id);
                    assert_eq!(a.similarity, b.similarity);
                    assert!((a.rank_score - b.rank_score).abs() < 1e-6);
                }
            }
        }
    }
}

fn fixture() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    let path =
        std::env::var_os("VEC_EXTENSION").expect("set VEC_EXTENSION to a trusted wide build");
    unsafe {
        let _guard = rusqlite::LoadExtensionGuard::new(&db).unwrap();
        db.load_extension(path, Some("sqlite3_vec_init")).unwrap();
    }
    db.execute_batch("
        CREATE TABLE memori_entity_fact(id INTEGER PRIMARY KEY,entity_id,content,date_created,date_last_time,num_times,content_embedding);
        CREATE TABLE memori_entity_fact_mention(entity_id,fact_id,conversation_id,UNIQUE(entity_id,fact_id,conversation_id));
        CREATE TABLE memori_conversation(id INTEGER PRIMARY KEY,summary,date_created,date_updated);
        INSERT INTO memori_conversation VALUES
          (1,'first','a',NULL),(2,'second','a','b'),(3,NULL,'c',NULL),(4,'','d',NULL),(5,'foreign','e',NULL);
        INSERT INTO memori_entity_fact_mention VALUES
          (1,6,2),(1,6,1),(1,6,3),(1,6,4),(2,6,5);
        WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<7)
        INSERT INTO memori_entity_fact SELECT i,CASE WHEN i=7 THEN 2 ELSE 1 END,
          CASE WHEN i=6 THEN 'target' ELSE 'other' END,'date',i,1,x'0000803f' FROM ids;
    ").unwrap();
    db
}

#[test]
fn hydrate_after_lexical_promotion_and_respect_savepoints() {
    let db = fixture();
    let run = || search_five(&db, 1, &1f32.to_ne_bytes(), Some(50), "target").unwrap();
    let rows = run();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0].id, FactId::Int(6));
    assert_eq!(
        rows[0].summaries,
        vec![
            json!({"content":"first","date_created":"a"}),
            json!({"content":"second","date_created":"b"})
        ]
    );
    assert!(rows[1..].iter().all(|r| r.summaries.is_empty()));
    assert!(db.is_autocommit());
    db.execute_batch("SAVEPOINT edit; UPDATE memori_conversation SET summary='changed' WHERE id=1")
        .unwrap();
    assert_eq!(run()[0].summaries[0]["content"], "changed");
    assert!(!db.is_autocommit());
    db.execute_batch("ROLLBACK TO edit; RELEASE edit").unwrap();
    assert_eq!(run()[0].summaries, rows[0].summaries);
    assert!(memori::candidates(&db, 1, &[(7, 1.0)]).is_err());
    db.execute_batch("DROP TABLE memori_conversation").unwrap();
    assert!(search_five(&db, 1, &1f32.to_ne_bytes(), Some(50), "target").is_err());
    assert!(db.is_autocommit());
}

#[test]
fn private_reader_leaves_other_connections_unchanged() {
    let path = std::env::temp_dir().join(format!("mem09-reader-{}.sqlite", std::process::id()));
    let file = std::fs::File::create_new(&path).unwrap();
    drop(file);
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "PRAGMA cache_size=-1536; CREATE TABLE facts(x); INSERT INTO facts VALUES(1)",
        )
        .unwrap();
    let db = reader::open(&path).unwrap();
    let cache = |c: &Connection| {
        c.query_row("PRAGMA main.cache_size", [], |r| r.get::<_, i32>(0))
            .unwrap()
    };
    assert_eq!(cache(&db), -512);
    assert_eq!(cache(&writer), -1536);
    assert!(db.execute("INSERT INTO facts VALUES(2)", []).is_err());
    writer.execute_batch("INSERT INTO facts VALUES(3)").unwrap();
    assert_eq!(
        db.query_row("SELECT sum(x) FROM facts", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        4
    );
    drop(db);
    drop(writer);
    std::fs::remove_file(path).unwrap();
}
