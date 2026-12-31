use mem09_selector::reader::Adaptive;
use rusqlite::{Connection, Result};
use std::fs;

fn read_pages(db: &Connection, pages: i64) -> Result<i64> {
    db.query_row(
        "SELECT sum(value) FROM pages WHERE rowid <= ?",
        [pages],
        |r| r.get(0),
    )
}

#[test]
fn private_cache_tracks_reuse_and_recovers_after_changes() -> Result<()> {
    let path = std::env::temp_dir().join(format!("mem09-cache-{}.db", std::process::id()));
    fs::File::create_new(&path).unwrap();
    let writer = Connection::open(&path)?;
    writer.execute_batch(
        "PRAGMA page_size=4096; PRAGMA journal_mode=WAL;
        PRAGMA cache_size=-64;
        CREATE TABLE pages(value INTEGER, padding BLOB);
        WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<1200)
        INSERT INTO pages SELECT 1,zeroblob(3000) FROM ids;",
    )?;
    let mut reader = Adaptive::open(&path)?;
    assert!(
        reader
            .connection()
            .execute("DELETE FROM pages", [])
            .is_err()
    );
    for entity in [1, 2, 1, 2] {
        assert_eq!(
            reader.run(entity, Some(200), |db| read_pages(db, 200))?,
            200
        );
        assert_eq!(reader.budget_kib(), 512);
    }
    let failed: Result<()> = reader.run(2, Some(200), |db| {
        read_pages(db, 200)?;
        Err(rusqlite::Error::InvalidQuery)
    });
    assert!(matches!(failed, Err(rusqlite::Error::InvalidQuery)));
    assert_eq!(reader.budget_kib(), 512);
    for _ in 0..6 {
        assert_eq!(reader.run(2, Some(200), |db| read_pages(db, 200))?, 200);
        assert!((768..=4096).contains(&reader.budget_kib()));
    }
    writer.execute("UPDATE pages SET value=2 WHERE rowid=1", [])?;
    assert_eq!(reader.run(2, Some(200), |db| read_pages(db, 200))?, 201);
    assert_eq!(
        writer.query_row("PRAGMA cache_size", [], |r| r.get::<_, i32>(0))?,
        -64
    );
    // A larger working set under the same key invalidates the old estimate.
    for _ in 0..3 {
        reader.run(2, Some(200), |db| read_pages(db, 1200))?;
    }
    assert_eq!(reader.budget_kib(), 512);
    for step in 1..=10 {
        reader.run(2, Some(1200), |db| read_pages(db, 1200))?;
        assert_eq!(
            reader.budget_kib(),
            if matches!(step, 2 | 3) { 2048 } else { 512 }
        );
    }
    for _ in 0..2 {
        reader.run(2, Some(200), |db| read_pages(db, 200))?;
    }
    assert!(reader.budget_kib() > 512);
    for _ in 0..4 {
        reader.run(2, None, |db| read_pages(db, 1200))?;
        assert_eq!(reader.budget_kib(), 512);
    }
    // With a larger writer cache, 200 pages can stay resident on this
    // SQLite build. Check both a small hot set and a larger pressured set.
    writer.execute_batch("PRAGMA cache_size=-1024")?;
    for _ in 0..5 {
        assert_eq!(reader.run(1, Some(16), |db| read_pages(db, 16))?, 17);
        assert_eq!(reader.budget_kib(), 512);
    }
    for _ in 0..8 {
        assert_eq!(reader.run(1, Some(512), |db| read_pages(db, 512))?, 513);
    }
    assert!(reader.budget_kib() > 512);
    assert_eq!(
        writer.query_row("PRAGMA cache_size", [], |r| r.get::<_, i32>(0))?,
        -1024
    );
    drop(reader);
    drop(writer);
    fs::remove_file(path).unwrap();
    Ok(())
}
