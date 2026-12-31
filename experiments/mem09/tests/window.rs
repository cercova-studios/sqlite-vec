// Keep this test in its own executable. SQLite allocator high water is global.
use rusqlite::{Connection, ffi, params};

fn largest_request() -> i64 {
    let (mut current, mut high) = (0, 0);
    // Both output pointers are live for the duration of the SQLite call.
    let rc = unsafe {
        ffi::sqlite3_status64(ffi::SQLITE_STATUS_MALLOC_SIZE, &mut current, &mut high, 1)
    };
    assert_eq!(rc, ffi::SQLITE_OK);
    high
}

#[test]
fn wide_cosine_bounds_the_vector_buffer() {
    let db = Connection::open_in_memory().unwrap();
    let path =
        std::env::var_os("VEC_EXTENSION").expect("set VEC_EXTENSION to a trusted wide build");
    unsafe {
        let _guard = rusqlite::LoadExtensionGuard::new(&db).unwrap();
        db.load_extension(path, Some("sqlite3_vec_init")).unwrap();
    }
    db.execute_batch(
        "CREATE VIRTUAL TABLE v USING vec0(x float[384] distance_metric=cosine, chunk_size=1024)",
    )
    .unwrap();
    let q = 1f32.to_ne_bytes().repeat(384);
    db.execute(
        "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<1024)
                INSERT INTO v(rowid,x) SELECT 1025-i,? FROM ids",
        [&q],
    )
    .unwrap();
    largest_request();
    let mut query = db
        .prepare("SELECT rowid FROM v WHERE x MATCH ? AND k=3 ORDER BY distance")
        .unwrap();
    let ids = query
        .query_map(params![q], |r| r.get::<_, i64>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(ids, [1, 2, 3]);
    let bytes = largest_request();
    assert!(
        bytes > 0 && bytes <= 256 * 1024,
        "largest allocation {bytes}"
    );
}
