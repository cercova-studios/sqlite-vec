use super::*;
use std::process::Command;

fn store(path: &Path) -> Store {
    let images = path.join("images");
    fs::create_dir_all(&images).unwrap();
    Store::new(&path.join("authority"), &images).unwrap()
}

fn fixture(serial: i64) -> (Generation, Vec<Row>) {
    let rows: Vec<_> = [-9, -6, -1, 4, 7, 8, 10][..if serial == 1 { 6 } else { 7 }]
        .iter()
        .map(|&rowid| Row {
            rowid,
            vector: vec![1.0],
        })
        .collect();
    let generation = Generation {
        scope: "test".into(),
        serial,
        cutoff: serial,
        source_sha256: digest(b"independent expected source"),
        model: "fixture".into(),
        dimension: 1,
        rows_sha256: canonical_rows_sha256(&rows, 1).unwrap(),
    };
    (generation, rows)
}

fn query(generation: &Generation) -> Search {
    Search {
        generation: generation.clone(),
        vector: vec![1.0],
        k: 5,
        rowids: None,
    }
}

#[test]
fn exact_masks_and_fail_closed_authority() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let (old, rows) = fixture(1);
    let (next, extension) = fixture(2);
    assert!(store.search(&query(&old)).is_err());
    assert!(store.publish(old.clone(), &rows[..1], None, false).is_err());
    let receipt = store.publish(old.clone(), &rows, None, false).unwrap();
    let prior_authority = fs::read(&store.authority).unwrap();
    let request = query(&old);
    let hits = store.search(&request).unwrap().hits;
    assert_eq!(
        hits.iter().map(|h| h.rowid).collect::<Vec<_>>(),
        [-9, -6, -1, 4, 7]
    );
    assert!(
        store
            .search(&Search {
                rowids: Some(vec![]),
                ..request.clone()
            })
            .unwrap()
            .hits
            .is_empty()
    );
    assert_eq!(
        store
            .search(&Search {
                rowids: Some(vec![8, 8, 99]),
                ..request.clone()
            })
            .unwrap()
            .hits[0]
            .rowid,
        8
    );
    assert!(
        store
            .search(&Search {
                k: 0,
                ..request.clone()
            })
            .is_err()
    );
    assert!(
        store
            .search(&Search {
                vector: vec![f32::NAN],
                ..request.clone()
            })
            .is_err()
    );

    let image = fs::read(store.image_path(&receipt)).unwrap();
    let restored = store.restore(&receipt, true).unwrap();
    fs::write(store.image_path(&receipt), b"replaced").unwrap();
    assert_eq!(
        nearest(&restored, &1.0_f32.to_le_bytes(), 5, None).unwrap(),
        hits
    );
    assert_eq!(
        store.complete(receipt.clone(), hits).unwrap().generation,
        old
    );
    assert!(store.search(&request).is_err());
    fs::write(store.image_path(&receipt), image).unwrap();

    let mut changed = extension.clone();
    changed[0].vector[0] = 2.0;
    let revised = Generation {
        rows_sha256: canonical_rows_sha256(&changed, 1).unwrap(),
        ..next.clone()
    };
    assert!(store.publish(revised, &changed, Some(&old), true).is_err());
    assert!(store.publish(next.clone(), &extension, None, true).is_err());
    let new_receipt = store
        .publish(next.clone(), &extension, Some(&old), true)
        .unwrap();
    assert!(store.complete(receipt, vec![]).is_err());
    assert!(store.search(&request).is_err());
    assert!(store.search(&query(&next)).is_ok());

    let mut invalid_runtime = new_receipt.clone();
    invalid_runtime.native_build = "other".into();
    assert!(store.restore(&invalid_runtime, true).is_err());
    assert!(
        store
            .publish(old.clone(), &rows, Some(&next), false)
            .is_err()
    );
    fs::remove_file(store.image_path(&new_receipt)).unwrap();
    assert!(store.search(&query(&next)).is_err());
    fs::write(&store.authority, prior_authority).unwrap();
    assert!(store.search(&query(&next)).is_err());
    // If the caller restores its expectation too, the old authority can authorize old bytes.
    assert!(store.search(&query(&old)).is_ok());
}

#[test]
fn crash_child() {
    let Some(root) = std::env::var_os("VECSEARCH_IMMUTABLE_CRASH_ROOT") else {
        return;
    };
    let store = store(Path::new(&root));
    let point = std::env::var("VECSEARCH_IMMUTABLE_CRASH_POINT").unwrap();
    let current = store.head().unwrap();
    let (generation, rows) = fixture(2);
    let (_, rows) = prepare_rows(&rows, 1).unwrap();
    let (mut db, offset) = store
        .prepare_image(&generation, Some(&current), true, &rows)
        .unwrap();
    write_rows(&mut db, &rows[offset..]).unwrap();
    verify_rows(&db, &generation).unwrap();
    let image = db.serialize("main").unwrap();
    let receipt = Receipt {
        generation,
        image_sha256: digest(&image),
        ..current.clone()
    };
    if point == "before_stage" {
        std::process::exit(29);
    }
    if point == "partial" {
        let mut temp = NamedTempFile::new_in(&store.images).unwrap();
        temp.write_all(&image[..image.len() / 2]).unwrap();
        temp.as_file().sync_all().unwrap();
        std::process::exit(29);
    }
    store.stage(&receipt, &image).unwrap();
    if point == "after_image" {
        std::process::exit(29);
    }
    if point == "before_commit" {
        let mut authority = Connection::open(&store.authority).unwrap();
        authority
            .pragma_update(None, "synchronous", "FULL")
            .unwrap();
        let tx = authority
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        write_authority(&tx, Some(&current), &receipt).unwrap();
        std::process::exit(29);
    }
    assert_eq!(point, "after_commit");
    store.commit(Some(&current), &receipt).unwrap();
    std::process::exit(29);
}

#[test]
fn recover_publication_after_process_exit() {
    for point in [
        "before_stage",
        "partial",
        "after_image",
        "before_commit",
        "after_commit",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let store = store(temp.path());
        let (old, seed) = fixture(1);
        let (next, rows) = fixture(2);
        store.publish(old.clone(), &seed, None, false).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "immutable_flat::tests::crash_child"])
            .env("VECSEARCH_IMMUTABLE_CRASH_ROOT", temp.path())
            .env("VECSEARCH_IMMUTABLE_CRASH_POINT", point)
            .output()
            .unwrap();
        assert_eq!(status.status.code(), Some(29), "{point}: {:?}", status);
        if point != "after_commit" {
            assert!(store.search(&query(&next)).is_err());
            assert!(store.search(&query(&old)).is_ok());
            store
                .publish(next.clone(), &rows, Some(&old), true)
                .unwrap();
        }
        assert_eq!(store.search(&query(&next)).unwrap().generation, next);
        assert!(store.search(&query(&old)).is_err());
    }
}

#[cfg(unix)]
#[test]
fn published_files_are_readable_by_other_accounts_but_never_writable() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    // An ordinary file shows what the publisher's umask permits.
    let ordinary = temp.path().join("ordinary");
    fs::write(&ordinary, b"").unwrap();
    let expected = mode(&ordinary) & 0o644;

    let (old, rows) = fixture(1);
    let (next, extension) = fixture(2);
    let first = store.publish(old.clone(), &rows, None, false).unwrap();
    let second = store.publish(next, &extension, Some(&old), true).unwrap();
    for path in [
        store.image_path(&first),
        store.image_path(&second),
        store.authority.clone(),
    ] {
        assert_eq!(mode(&path), expected, "{path:?}");
    }
}
