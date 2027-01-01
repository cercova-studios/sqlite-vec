// Run with VEC_EXTENSION pointing to a trusted wide-cosine build.
use mem09_selector::top50;
use rusqlite::{Connection, params};

fn fixture(dim: usize, stride: i64) -> (Connection, Vec<u8>) {
    let db = Connection::open_in_memory().unwrap();
    let path = std::env::var_os("VEC_EXTENSION").expect("set VEC_EXTENSION");
    unsafe {
        let _guard = rusqlite::LoadExtensionGuard::new(&db).unwrap();
        db.load_extension(path, Some("sqlite3_vec_init")).unwrap();
    }
    db.execute_batch(&format!(
        "CREATE TABLE memori_entity_fact(
             id INTEGER PRIMARY KEY, entity_id INTEGER, date_last_time INTEGER,
             num_times INTEGER, content_embedding BLOB);
         CREATE VIRTUAL TABLE v USING vec0(
             entity_id integer partition key, embedding float[{dim}] distance_metric=cosine);
         BEGIN"
    ))
    .unwrap();
    let mut q = 1.0_f32.to_ne_bytes().to_vec();
    q.resize(dim * 4, 0);
    let mut other = q.clone();
    other.rotate_left(4);
    {
        let mut insert = db
            .prepare("INSERT INTO memori_entity_fact VALUES (?,1,?,1,?)")
            .unwrap();
        for i in 0..2049 {
            insert
                .execute(params![
                    stride * (i - 1024),
                    i,
                    if i == 0 { &q } else { &other }
                ])
                .unwrap();
        }
    }
    db.execute(
        "INSERT INTO memori_entity_fact VALUES (-1,2,3000,1,?)",
        [&q],
    )
    .unwrap();
    db.execute_batch(
        "INSERT INTO v(rowid,entity_id,embedding)
        SELECT id,entity_id,content_embedding FROM memori_entity_fact;
        COMMIT",
    )
    .unwrap();
    (db, q)
}

#[test]
fn cutoff_ties_and_foreign_rows() {
    for (dim, stride) in [(383, 2), (384, 2), (384, 3)] {
        let (db, q) = fixture(dim, stride);
        for limit in [2047, 2048] {
            let (actual, hits) = top50(&db, 1, &q, Some(limit)).unwrap();
            assert_eq!(actual, "blob");
            let first = 1025 - limit as i64;
            let gold: Vec<_> = (first..first + 50).map(|i| (stride * i, 0.0)).collect();
            assert_eq!(hits, gold);
        }
        let (path, hits) = top50(&db, 1, &q, None).unwrap();
        assert_eq!(path, "vec0");
        assert_eq!(hits[0], (-1024 * stride, 1.0));
        assert!(top50(&db, 1, &q, Some(0)).unwrap().1.is_empty());
        assert!(top50(&db, 3, &q, Some(4097)).unwrap().1.is_empty());
        assert_eq!(top50(&db, 2, &q, Some(4097)).unwrap().1, vec![(-1, 1.0)]);
    }
}

#[test]
fn own_writes_rollback_and_lazy_branches() {
    let (db, q) = fixture(384, 2);
    let run = || top50(&db, 1, &q, Some(2048)).unwrap();
    let before = run();
    db.execute_batch(
        "SAVEPOINT modify;
        UPDATE memori_entity_fact SET date_last_time=3000 WHERE id=-2048",
    )
    .unwrap();
    assert_eq!(run().1[0], (-2048, 1.0));
    db.execute_batch("ROLLBACK TO modify; RELEASE modify")
        .unwrap();
    assert_eq!(run(), before);

    // Deliberately invalidate one source at a time to detect eager scoring.
    db.execute_batch("SAVEPOINT fault; UPDATE memori_entity_fact SET content_embedding=x'00'")
        .unwrap();
    assert_eq!(top50(&db, 1, &q, None).unwrap().1[0].0, -2048);
    assert!(top50(&db, 1, &q, Some(2048)).is_err());
    assert!(top50(&db, 1, &q, Some(2047)).is_err());
    db.execute_batch("ROLLBACK TO fault; RELEASE fault; SAVEPOINT missing; DELETE FROM v")
        .unwrap();
    assert!(top50(&db, 1, &q, None).unwrap().1.is_empty());
    assert_eq!(run(), before);
    assert_eq!(top50(&db, 1, &q, Some(2047)).unwrap().1.len(), 50);
    db.execute_batch("ROLLBACK TO missing; RELEASE missing")
        .unwrap();
    assert_eq!(run(), before);
}

#[test]
fn capped_search_needs_no_vector_table_or_id_sort_with_recency_index() {
    let (db, q) = fixture(384, 2);
    db.execute_batch("DROP TABLE v;
        CREATE INDEX recent ON memori_entity_fact(entity_id,date_last_time DESC,num_times DESC,id DESC)").unwrap();
    let hits = top50(&db, 1, &q, Some(2048)).unwrap().1;
    assert_eq!(hits.len(), 50);
    let mut stmt = db
        .prepare(&format!("EXPLAIN {}", mem09_selector::BOUNDED))
        .unwrap();
    let mut rows = stmt.query(params![1, q, 2048]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let opcode: String = row.get(1).unwrap();
        assert!(
            !matches!(opcode.as_str(), "OpenEphemeral" | "SorterOpen"),
            "{opcode}"
        );
    }
}

#[test]
fn near_tie_at_fiftieth_place() {
    let (db, q) = fixture(384, 2);
    // Both similarities round to 1 in f32. Only the higher rowid belongs.
    db.execute_batch("BEGIN").unwrap();
    db.execute_batch(
        "DELETE FROM memori_entity_fact WHERE id=-2048;
                      DELETE FROM v WHERE rowid=-2048",
    )
    .unwrap();
    for id in 1..=51 {
        let mut vector = q.clone();
        let offset: f32 = match id {
            50 => 0.0002,
            51 => 0.0001,
            _ => 0.0,
        };
        vector[4..8].copy_from_slice(&offset.to_ne_bytes());
        db.execute(
            "UPDATE memori_entity_fact SET content_embedding=? WHERE id=?",
            params![vector, id * 2],
        )
        .unwrap();
        db.execute(
            "UPDATE v SET embedding=? WHERE rowid=?",
            params![vector, id * 2],
        )
        .unwrap();
    }
    for limit in [Some(2047), Some(2048), None] {
        let (_, hits) = top50(&db, 1, &q, limit).unwrap();
        let ids: Vec<_> = hits.iter().map(|hit| hit.0).collect();
        let gold: Vec<_> = (1..=49).map(|i| i * 2).chain([102]).collect();
        assert_eq!(ids, gold);
    }
    db.execute_batch("ROLLBACK").unwrap();
    assert_eq!(top50(&db, 1, &q, None).unwrap().1[0].0, -2048);
}
