use super::*;
use tempfile::tempdir;
use vecsearch_dsl::parse_bulk_ndjson;

const INDEX: &str = "archive";
const SLOTS: usize = 8;

fn create(path: &Path) -> LocalShard {
    let mapping = CreateIndexRequest::parse_json(
        r#"{
            "settings": {"storage": "tiered", "versioned": true},
            "mappings": {"properties": {
                "emb": {"type": "knn_vector", "dimension": 2, "index_kind": "flat", "space_type": "l2"}
            }}
        }"#,
    )
    .unwrap();
    LocalShard::create(INDEX, path, &mapping, Arc::new(ModelRegistry::new())).unwrap()
}

fn reopen(path: &Path) -> LocalShard {
    LocalShard::open(INDEX, path, Arc::new(ModelRegistry::new())).unwrap()
}

fn write(shard: &LocalShard, slot: usize, value: Option<u32>, request: &str) {
    let ndjson = match value {
        Some(x) => format!("{{\"index\":{{\"_id\":\"d{slot}\"}}}}\n{{\"emb\":[{x},0]}}\n"),
        None => format!("{{\"delete\":{{\"_id\":\"d{slot}\"}}}}\n"),
    };
    let ops = parse_bulk_ndjson(&ndjson, Some(INDEX)).unwrap();
    let receipt = shard.bulk(&ops, Some(request), false).unwrap();
    assert!(!receipt.errors, "{receipt:?}");
    assert_eq!(receipt.request_id.as_deref(), Some(request));
}

fn check_model(shard: &LocalShard, rows: &[Option<u32>; SLOTS], context: &str) {
    let mut expected: Vec<_> = rows
        .iter()
        .enumerate()
        .filter_map(|(slot, &value)| value.map(|x| (x, format!("d{slot}"))))
        .collect();
    expected.sort_unstable();

    let all = SearchRequest::parse_json(r#"{"size": 8, "query": {"match_all": {}}}"#).unwrap();
    let actual = shard.search(&all, None).unwrap();
    assert_eq!(
        actual.hits.total.value as usize,
        expected.len(),
        "{context}"
    );
    let mut actual: Vec<_> = actual
        .hits
        .hits
        .into_iter()
        .map(|hit| {
            (
                hit.source.unwrap()["emb"][0].as_u64().unwrap() as u32,
                hit.id,
            )
        })
        .collect();
    actual.sort_unstable();
    assert_eq!(actual, expected, "{context}");

    let knn = SearchRequest::parse_json(
        r#"{"size": 8, "query": {"knn": {"field": "emb", "vector": [0, 0], "k": 8}}}"#,
    )
    .unwrap();
    let actual = shard.search(&knn, None).unwrap();
    let actual_ids: Vec<_> = actual.hits.hits.iter().map(|hit| hit.id.as_str()).collect();
    let expected_ids: Vec<_> = expected.iter().map(|(_, id)| id.as_str()).collect();
    assert_eq!(actual_ids, expected_ids, "{context}");
    // Each vector is [positive unique x, 0], so its L2 distance is exactly x.
    for (hit, (distance, id)) in actual.hits.hits.iter().zip(expected) {
        let score = 1.0 / (1.0 + f64::from(distance));
        assert!((hit.score.unwrap() - score).abs() < 1e-7, "{context}: {id}");
    }
}

#[test]
fn seeded_tiered_lifecycle_matches_reference_model() {
    for seed in [5_u32, 42, 0x5eed] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("archive.db");
        let mut shard = create(&path);
        let mut rows = [None; SLOTS];
        let mut state = seed;
        for round in 0..24 {
            // Use upper bits of an LCG to select slots reproducibly.
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let slot = (state >> 16) as usize % SLOTS;
            let previous = rows[slot];
            let value = if round % 3 == 1 && previous.is_some() {
                None
            } else {
                Some(round + 1)
            };
            let request = format!("request-{round}");
            let context = format!("seed {seed}, round {round}, slot {slot}");
            write(&shard, slot, value, &request);
            rows[slot] = value;
            check_model(&shard, &rows, &format!("{context}: after write"));

            if round % 4 == 0 {
                assert!(shard.optimize(false).unwrap().sealed_docs > 0, "{context}");
                drop(shard);
                shard = reopen(&path);
                check_model(&shard, &rows, &format!("{context}: after seal and reopen"));
            }
            if round % 4 == 1 {
                let preview = shard.undo(&request, true).unwrap();
                assert_eq!(preview.affected_ids, [format!("d{slot}")]);
                check_model(&shard, &rows, &format!("{context}: after undo preview"));
                shard.undo(&request, false).unwrap();
                rows[slot] = previous;
                check_model(&shard, &rows, &format!("{context}: after undo"));
            }
        }
        drop(shard);
        check_model(&reopen(&path), &rows, "final reopen");
    }
}

#[test]
fn incremental_sealing_preserves_search_across_batches_and_reopen() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let mut mapping = CreateIndexRequest::parse_json(
        r#"{
            "settings": {"storage": "tiered", "versioned": true, "seal_batch_docs": 2},
            "mappings": {"properties": {
                "emb": {"type": "knn_vector", "dimension": 2, "index_kind": "flat", "space_type": "l2"}
            }}
        }"#,
    )
    .unwrap();
    let shard = LocalShard::create(INDEX, &path, &mapping, Arc::new(ModelRegistry::new())).unwrap();
    let mut rows = [None; SLOTS];
    for (slot, row) in rows.iter_mut().enumerate().take(5) {
        *row = Some(slot as u32 + 1);
        write(&shard, slot, *row, &format!("initial-{slot}"));
    }
    let plan = shard.optimize(true).unwrap();
    assert_eq!((plan.sealed_docs, plan.remaining_hot_docs), (2, 5));
    let first = shard.optimize(false).unwrap();
    assert_eq!((first.sealed_docs, first.remaining_hot_docs), (2, 3));
    check_model(&shard, &rows, "after first batch");
    drop(shard);

    let shard = reopen(&path);
    rows[0] = Some(10);
    write(&shard, 0, rows[0], "update-sealed");
    rows[1] = None;
    write(&shard, 1, None, "delete-sealed");
    let second = shard.optimize(false).unwrap();
    assert_eq!((second.sealed_docs, second.remaining_hot_docs), (2, 2));
    check_model(&shard, &rows, "after foreground changes and second batch");
    let third = shard.optimize(false).unwrap();
    assert_eq!((third.sealed_docs, third.remaining_hot_docs), (2, 0));
    assert_eq!((third.total_cold_segments, third.total_cold_docs), (3, 4));
    assert_eq!(shard.optimize(false).unwrap().new_segments, 0);
    drop(shard);
    check_model(&reopen(&path), &rows, "after final reopen");

    mapping.settings.storage = vecsearch_dsl::StorageMode::Sqlite;
    assert!(mapping.validate().is_err());
}

#[test]
fn undo_delete_of_sealed_binary_document_restores_exact_vector() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let shard = create(&path);
    let binary = BinaryDocOp {
        action: BulkAction::Index,
        id: "d0".into(),
        source: Some(json!({})),
        vectors: BTreeMap::from([(
            "emb".into(),
            [3.25_f32, -1.5]
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect(),
        )]),
    };
    assert!(
        !shard
            .bulk_binary(&[binary], Some("insert"), false)
            .unwrap()
            .errors
    );
    assert_eq!(shard.optimize(false).unwrap().sealed_docs, 1);
    drop(shard);

    let shard = reopen(&path);
    write(&shard, 0, None, "delete");
    let knn = SearchRequest::parse_json(
        r#"{"size": 1, "query": {"knn": {"field": "emb", "vector": [3.25, -1.5], "k": 1}}}"#,
    )
    .unwrap();
    assert!(shard.search(&knn, None).unwrap().hits.hits.is_empty());
    drop(shard);

    let shard = reopen(&path);
    shard.undo("delete", false).unwrap();
    let hot = shard.search(&knn, None).unwrap();
    assert_eq!(hot.hits.hits.len(), 1);
    assert_eq!(hot.hits.hits[0].id, "d0");
    assert_eq!(hot.hits.hits[0].score, Some(1.0));
    assert_eq!(shard.optimize(false).unwrap().sealed_docs, 1);
    drop(shard);

    let cold = reopen(&path).search(&knn, None).unwrap();
    assert_eq!(cold.hits.hits.len(), 1);
    assert_eq!(cold.hits.hits[0].id, "d0");
    assert_eq!(cold.hits.hits[0].score, Some(1.0));
}

#[test]
fn tiered_seal_recovers_from_rename_and_commit_failures() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let shard = create(&path);
    let mut rows = [None; SLOTS];
    write(&shard, 0, Some(1), "cold");
    rows[0] = Some(1);
    assert_eq!(shard.optimize(false).unwrap().new_segments, 1);
    write(&shard, 1, Some(2), "hot");
    rows[1] = Some(2);

    let pending = shard.cold_store.as_ref().unwrap().segment_path(2);
    // Renaming a regular file onto a directory fails after the temp file is written.
    std::fs::create_dir(&pending).unwrap();
    let error = shard.optimize(false).unwrap_err();
    assert!(error.to_string().contains("rename cold segment"), "{error}");
    std::fs::remove_dir(&pending).unwrap();
    check_failed_seal(&shard, &rows, "rename failure");
    drop(shard);
    let shard = reopen(&path);
    check_failed_seal(&shard, &rows, "reopen after rename failure");

    // Veto SQLite's actual COMMIT after the segment has been published.
    let published = pending.clone();
    shard
        .writer
        .lock()
        .unwrap()
        .commit_hook(Some(move || {
            assert!(published.is_file());
            true
        }))
        .unwrap();
    let error = shard.optimize(false).unwrap_err();
    shard
        .writer
        .lock()
        .unwrap()
        .commit_hook(None::<fn() -> bool>)
        .unwrap();
    assert!(error.to_string().contains("constraint"), "{error}");
    assert!(pending.is_file());
    check_failed_seal(&shard, &rows, "commit failure");
    drop(shard);

    let shard = reopen(&path);
    check_failed_seal(&shard, &rows, "reopen after commit failure");
    let sealed = shard.optimize(false).unwrap();
    assert_eq!(sealed.sealed_docs, 1);
    assert_eq!(sealed.total_cold_segments, 2);
    assert_eq!(sealed.total_cold_docs, 2);
    drop(shard);
    check_model(&reopen(&path), &rows, "reopen after successful retry");
}

fn check_failed_seal(shard: &LocalShard, rows: &[Option<u32>; SLOTS], context: &str) {
    let state = shard.optimize(true).unwrap();
    assert_eq!(state.total_cold_segments, 1, "{context}");
    assert_eq!(state.total_cold_docs, 1, "{context}");
    assert_eq!(state.remaining_hot_docs, 1, "{context}");
    check_model(shard, rows, context);
}
