use mem09_selector::{reader::Adaptive, top50};
use rusqlite::Connection;
use std::fs;

type Error = Box<dyn std::error::Error>;

fn check(
    reader: &mut Adaptive,
    entity: i64,
    query: &[u8],
    cap: usize,
    expected: &str,
) -> Result<i64, Error> {
    reader.with_top50(entity, query, Some(cap), |db, route, hits| {
        assert_eq!(route, expected);
        assert_eq!(hits, top50(db, entity, query, Some(cap))?.1);
        Ok(hits[0].0)
    })
}

#[test]
fn compact_copy_follows_commits_and_respects_snapshots() -> Result<(), Error> {
    let path = std::env::temp_dir().join(format!("mem09-compact-{}.db", std::process::id()));
    fs::File::create_new(&path)?;
    let writer = Connection::open(&path)?;
    writer.execute_batch("PRAGMA page_size=4096; PRAGMA journal_mode=WAL; PRAGMA cache_size=-64;
        CREATE TABLE memori_entity_fact(id INTEGER PRIMARY KEY,entity_id,date_last_time,num_times,content_embedding,padding);
        CREATE INDEX recent ON memori_entity_fact(entity_id,date_last_time DESC,num_times DESC,id DESC)")?;
    let mut q = vec![0u8; 256];
    q[..4].copy_from_slice(&1f32.to_le_bytes());
    let mut other = q.clone();
    other.rotate_right(4);
    writer.execute(
        "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<514)
          INSERT INTO memori_entity_fact SELECT i,1,i,1,?,zeroblob(2600) FROM ids",
        [&other],
    )?;
    writer.execute(
        "UPDATE memori_entity_fact SET content_embedding=? WHERE id=514",
        [&q],
    )?;
    writer.execute(
        "INSERT INTO memori_entity_fact VALUES(-1,2,1,1,?,NULL)",
        [&q],
    )?;
    let mut reader = Adaptive::open_compact(&path)?;
    unsafe {
        let c = reader.connection();
        let _guard = rusqlite::LoadExtensionGuard::new(c)?;
        c.load_extension(
            std::env::var_os("VEC_EXTENSION").unwrap(),
            Some("sqlite3_vec_init"),
        )?;
    }
    assert_eq!(check(&mut reader, 1, &q, 512, "blob")?, 514);
    let failed: Result<(), Error> = reader.with_top50(1, &q, Some(512), |_, route, _| {
        assert_eq!(route, "fill");
        Err("tail failed".into())
    });
    assert_eq!(failed.unwrap_err().to_string(), "tail failed");
    assert_eq!(check(&mut reader, 1, &q, 512, "fill")?, 514);
    reader.with_top50(1, &q, Some(512), |db, route, hits| {
        assert_eq!(route, "compact");
        writer.execute("DELETE FROM memori_entity_fact WHERE id=514", [])?;
        assert_eq!(hits, top50(db, 1, &q, Some(512))?.1);
        Ok(())
    })?;
    assert_eq!(check(&mut reader, 1, &q, 512, "fill")?, 2);
    writer.execute_batch("BEGIN; DELETE FROM memori_entity_fact; ROLLBACK")?;
    assert_eq!(check(&mut reader, 1, &q, 512, "compact")?, 2);
    writer.execute(
        "UPDATE memori_entity_fact SET content_embedding=? WHERE id=513",
        [&q],
    )?;
    assert_eq!(check(&mut reader, 1, &q, 512, "fill")?, 513);
    writer.execute(
        "UPDATE memori_entity_fact SET date_last_time=0 WHERE id=513",
        [],
    )?;
    assert_eq!(check(&mut reader, 1, &q, 512, "fill")?, 1);
    assert_eq!(reader.budget_kib(), 512);
    reader.connection().execute_batch("BEGIN")?;
    assert_eq!(check(&mut reader, 1, &q, 512, "blob")?, 1);
    reader.connection().execute_batch("ROLLBACK")?;
    assert_eq!(check(&mut reader, 2, &q, 512, "blob")?, -1);
    assert!(
        !reader
            .connection()
            .prepare("SELECT 1 FROM temp.sqlite_schema WHERE name='mem09_vectors'")?
            .exists([])?
    );
    // Widening the cap restores the demoted exact match.
    assert_eq!(check(&mut reader, 1, &q, 513, "blob")?, 513);
    assert_eq!(check(&mut reader, 1, &q, 513, "blob")?, 513);
    drop(reader);
    check_refresh(&path, &writer, &q)?;
    check_auto(&path, &writer, &q)?;
    drop(writer);
    fs::remove_file(path)?;
    Ok(())
}

fn check_auto(path: &std::path::Path, writer: &Connection, q: &[u8]) -> Result<(), Error> {
    let mut reader = Adaptive::open_auto(path)?;
    unsafe {
        let db = reader.connection();
        let _guard = rusqlite::LoadExtensionGuard::new(db)?;
        db.load_extension(
            std::env::var_os("VEC_EXTENSION").unwrap(),
            Some("sqlite3_vec_init"),
        )?;
    }
    // Restore the trusted log on this disposable fixture.
    writer
        .execute_batch("DROP TRIGGER mem09_ai; DROP TRIGGER mem09_ad; DROP TABLE mem09_changes")?;
    writer.execute_batch(mem09_selector::CHANGE_LOG)?;
    check(&mut reader, 1, q, 512, "fill")?;
    check(&mut reader, 1, q, 512, "compact")?;
    writer.execute_batch("UPDATE memori_entity_fact SET num_times=4 WHERE id BETWEEN 1 AND 128")?;
    check(&mut reader, 1, q, 512, "patch")?;
    writer.execute_batch("UPDATE memori_entity_fact SET num_times=5 WHERE id BETWEEN 1 AND 129")?;
    check(&mut reader, 1, q, 512, "fill")?;
    for entity in [2, 1, 2, 1] {
        check(&mut reader, entity, q, 512, "blob")?;
    }
    check(&mut reader, 1, q, 512, "fill")?;
    check(&mut reader, 1, q, 127, "blob")?;
    // Large requested limits keep the exact SQL cap even though the pager
    // receives no feedback. The fixture contains only 512 rows.
    for _ in 0..5 {
        check(&mut reader, 1, q, 8192, "blob")?;
        assert_eq!(reader.budget_kib(), 512);
    }
    Ok(())
}

fn check_refresh(path: &std::path::Path, writer: &Connection, q: &[u8]) -> Result<(), Error> {
    let mut reader = Adaptive::open_repeated(path)?;
    unsafe {
        let db = reader.connection();
        let _guard = rusqlite::LoadExtensionGuard::new(db)?;
        db.load_extension(
            std::env::var_os("VEC_EXTENSION").unwrap(),
            Some("sqlite3_vec_init"),
        )?;
    }
    assert_eq!(check(&mut reader, 1, q, 512, "fill")?, 1);
    assert_eq!(check(&mut reader, 1, q, 512, "compact")?, 1);
    writer.execute_batch(mem09_selector::CHANGE_LOG)?;
    check(&mut reader, 1, q, 512, "fill")?;
    writer
        .execute_batch("SAVEPOINT s; DELETE FROM memori_entity_fact; ROLLBACK TO s; RELEASE s")?;
    assert_eq!(
        writer.query_row("SELECT count(*) FROM mem09_changes", [], |r| r
            .get::<_, usize>(0))?,
        0
    );
    writer.execute(
        "UPDATE memori_entity_fact SET date_last_time=900 WHERE id=513",
        [],
    )?;
    let failed: Result<(), Error> = reader.with_top50(1, q, Some(512), |_, route, _| {
        assert_eq!(route, "patch");
        Err("failed patch".into())
    });
    assert_eq!(failed.unwrap_err().to_string(), "failed patch");
    assert_eq!(check(&mut reader, 1, q, 512, "patch")?, 513);
    reader.with_top50(1, q, Some(512), |db, route, hits| {
        assert_eq!(route, "compact");
        writer.execute("DELETE FROM memori_entity_fact WHERE id=513", [])?;
        assert_eq!(hits, top50(db, 1, q, Some(512))?.1);
        Ok(())
    })?;
    assert_eq!(check(&mut reader, 1, q, 512, "patch")?, 1);
    writer.execute(
        "INSERT INTO memori_entity_fact VALUES(700,1,900,1,?,NULL)",
        [q],
    )?;
    assert_eq!(check(&mut reader, 1, q, 512, "patch")?, 700);
    writer.execute("UPDATE memori_entity_fact SET entity_id=2 WHERE id=700", [])?;
    assert_eq!(check(&mut reader, 1, q, 512, "patch")?, 1);
    check(&mut reader, 2, q, 512, "fill")?;
    check(&mut reader, 1, q, 512, "fill")?;
    writer.execute_batch(
        "BEGIN; UPDATE memori_entity_fact SET num_times=2;
        UPDATE memori_entity_fact SET num_times=3; COMMIT",
    )?;
    assert_eq!(
        writer.query_row("SELECT count(*) FROM mem09_changes", [], |r| r
            .get::<_, usize>(0))?,
        1024
    );
    check(&mut reader, 1, q, 512, "fill")?;
    writer.execute_batch("DROP TRIGGER mem09_au")?;
    writer.execute(
        "UPDATE memori_entity_fact SET content_embedding=? WHERE id=21",
        [q],
    )?;
    assert_eq!(check(&mut reader, 1, q, 512, "fill")?, 21);
    Ok(())
}
