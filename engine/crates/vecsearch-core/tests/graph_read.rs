use rusqlite::Connection;
use serde_json::json;
use vecsearch_core::{
    Engine,
    graph::read::{Binding, GraphRead, Key, KeyKind, SCHEMA, Scope},
};
use vecsearch_dsl::{CreateIndexRequest, DslError};

fn scope() -> Scope<'static> {
    Scope {
        graph: "demo",
        generation: 1,
        node_type: "Function",
        edge_type: "CALLS",
        keys: KeyKind::Integer,
    }
}

fn seed(db: &Connection) {
    db.execute_batch(SCHEMA).unwrap();
    db.execute_batch(
        "
      INSERT INTO graph_catalog VALUES ('demo',1,'Function','CALLS','integer');
      INSERT INTO graph_nodes(id) VALUES(1),(2),(3),(4);
      INSERT INTO graph_edges(id,src,dst) VALUES(11,1,2),(12,1,2),(13,2,4),(14,1,4);
    ",
    )
    .unwrap();
}

fn bindings(read: &GraphRead<'_>, k: Key) -> Vec<Binding> {
    let mut rows = vec![];
    read.two_hop(&k, |row| {
        rows.push(row);
        Ok(())
    })
    .unwrap();
    rows.sort_by_key(|r| r.edges);
    rows
}

fn check(read: &GraphRead<'_>) {
    use Key::Integer as I;
    let rows = bindings(read, I(1));
    assert_eq!(
        rows,
        [11, 12].map(|id| Binding {
            via: I(2),
            destination: I(4),
            edges: [id, 13],
            property: None
        })
    );
    assert_eq!(
        read.reach(&I(1)).unwrap(),
        [(I(1), 0), (I(2), 1), (I(4), 1)]
    );
    assert_eq!(read.reach(&I(3)).unwrap(), [(I(3), 0)]);
    assert!(read.reach(&I(99)).unwrap().is_empty());
    assert!(bindings(read, I(99)).is_empty());
    assert!(read.reach(&Key::Text("1".into())).is_err());
    let mut calls = 0;
    let err = read.two_hop(&I(1), |_| {
        calls += 1;
        Err(DslError::Cancelled)
    });
    assert!(matches!(err, Err(DslError::Cancelled)));
    assert_eq!(calls, 1);
}

#[test]
fn document_and_tables_keep_the_same_bag_on_one_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    let mapping = CreateIndexRequest::parse_json(
        r#"{"mappings":{"properties":{"node_type":{"type":"keyword"}}}}"#,
    )
    .unwrap();
    engine.create_index("demo", &mapping).unwrap();
    let mut doc = json!({"node_type":"Function","edge_type":"CALLS","nodes":[1,2,3,4],
        "edges":[[11,1,2],[12,1,2],[13,2,4],[14,1,4]]});
    engine
        .put_doc("demo", "graph", doc.clone(), None, false)
        .unwrap();
    let read = GraphRead::document(&engine, scope()).unwrap();
    // Document visibility is selected by the host before publication.
    doc["nodes"] = json!([1, 3, 4]);
    doc["edges"] = json!([[14, 1, 4]]);
    engine
        .put_doc("demo", "graph", doc.clone(), None, false)
        .unwrap();
    check(&read);
    assert!(GraphRead::document(&engine, scope()).is_err());
    let filtered = GraphRead::document(
        &engine,
        Scope {
            generation: 2,
            ..scope()
        },
    )
    .unwrap();
    assert!(bindings(&filtered, Key::Integer(1)).is_empty());
    assert_eq!(
        filtered.reach(&Key::Integer(1)).unwrap(),
        [(Key::Integer(1), 0), (Key::Integer(4), 1)]
    );
    for (generation, edges) in [
        (3, json!([[14, 1, 4], [14, 1, 3]])),
        (4, json!([[11, 1, 2]])),
    ] {
        doc["edges"] = edges;
        engine
            .put_doc("demo", "graph", doc.clone(), None, false)
            .unwrap();
        let expected = Scope {
            generation,
            ..scope()
        };
        assert_eq!(
            engine.get_doc("demo", "graph").unwrap()["_version"],
            generation
        );
        assert!(GraphRead::document(&engine, expected).is_err());
    }
    let mut db = Connection::open_in_memory().unwrap();
    seed(&db);
    db.execute_batch("CREATE TEMP TABLE graph_nodes(id); CREATE TEMP TABLE graph_edges(id);")
        .unwrap();
    let mut tx = db.transaction().unwrap();
    check(&GraphRead::tables(&mut tx, scope()).unwrap());
}

#[test]
fn text_keys_and_scope_are_applied_before_expansion() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(SCHEMA).unwrap();
    db.execute_batch(
        "
      INSERT INTO graph_catalog VALUES ('demo',1,'Function','CALLS','text');
      INSERT INTO graph_nodes VALUES ('01',NULL,1),('1',NULL,1),('B',NULL,1),('D','leaf',1);
      INSERT INTO graph_edges(id,src,dst) VALUES (11,'01','B'),(13,'B','D');
    ",
    )
    .unwrap();
    let mut tx = db.transaction().unwrap();
    let sc = Scope {
        keys: KeyKind::Text,
        ..scope()
    };
    let text = |s: &str| Key::Text(s.to_owned());
    let r = GraphRead::tables(&mut tx, sc).unwrap();
    assert_eq!(
        bindings(&r, text("01")),
        [Binding {
            via: text("B"),
            destination: text("D"),
            edges: [11, 13],
            property: Some("leaf".into())
        }]
    );
    assert!(bindings(&r, text("1")).is_empty());
    assert_eq!(
        r.reach(&text("01")).unwrap(),
        [(text("01"), 0), (text("B"), 1), (text("D"), 2)]
    );
    drop(r);
    for (table, id) in [
        ("graph_nodes", "'B'"),
        ("graph_edges", "11"),
        ("graph_edges", "13"),
        ("graph_nodes", "'D'"),
        ("graph_nodes", "'01'"),
    ] {
        tx.execute_batch(&format!(
            "SAVEPOINT s; UPDATE {table} SET visible=0 WHERE id={id}"
        ))
        .unwrap();
        let r = GraphRead::tables(&mut tx, sc).unwrap();
        assert!(bindings(&r, text("01")).is_empty());
        assert!(
            !r.reach(&text("01"))
                .unwrap()
                .iter()
                .any(|(k, _)| *k == text("D"))
        );
        drop(r);
        tx.execute_batch("ROLLBACK TO s; RELEASE s").unwrap();
        assert_eq!(
            bindings(&GraphRead::tables(&mut tx, sc).unwrap(), text("01")).len(),
            1
        );
    }
}

#[test]
fn writer_owns_transaction_and_reader_keeps_snapshot() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut writer = Connection::open(file.path()).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    seed(&writer);
    let mut reader = Connection::open(file.path()).unwrap();
    let mut rt = reader.transaction().unwrap();
    let read = GraphRead::tables(&mut rt, scope()).unwrap();
    for commit in [false, true] {
        let mut tx = writer.transaction().unwrap();
        tx.execute_batch("DELETE FROM graph_edges WHERE id=11")
            .unwrap();
        let r = GraphRead::tables(&mut tx, scope()).unwrap();
        assert_eq!(bindings(&r, Key::Integer(1)).len(), 1);
        drop(r);
        check(&read);
        if commit {
            tx.commit().unwrap()
        } else {
            tx.rollback().unwrap();
            check(&GraphRead::tables(&mut writer.transaction().unwrap(), scope()).unwrap());
        }
    }
    check(&read);
    drop(read);
    rt.commit().unwrap();
    let mut tx = reader.transaction().unwrap();
    assert_eq!(
        bindings(
            &GraphRead::tables(&mut tx, scope()).unwrap(),
            Key::Integer(1)
        )
        .len(),
        1
    );
}

#[test]
fn admission_rejects_stale_and_corrupt_sources_before_query() {
    for bad in [
        "UPDATE graph_catalog SET generation=2",
        "UPDATE graph_catalog SET graph='other'",
        "UPDATE graph_catalog SET node_type='Other'",
        "UPDATE graph_catalog SET edge_type='Other'",
        "INSERT INTO graph_catalog SELECT * FROM graph_catalog",
        "UPDATE graph_catalog SET key_kind='text'",
        "UPDATE graph_nodes SET id='1' WHERE id=1",
        "INSERT INTO graph_edges VALUES(99,999,4,0)",
        "INSERT INTO graph_edges VALUES(99,4,999,1)",
        "DROP INDEX graph_edge_id; INSERT INTO graph_edges VALUES(11,4,1,1)",
        "ALTER TABLE graph_nodes RENAME COLUMN property TO stale",
        "ALTER TABLE graph_edges ADD COLUMN new_type TEXT",
        "DROP INDEX graph_out",
        "ALTER TABLE graph_edges RENAME TO raw; CREATE VIEW graph_edges AS SELECT * FROM raw",
    ] {
        let mut db = Connection::open_in_memory().unwrap();
        seed(&db);
        db.execute_batch(bad).unwrap();
        let mut tx = db.transaction().unwrap();
        assert!(GraphRead::tables(&mut tx, scope()).is_err(), "{bad}");
    }
}

#[test]
fn cyclic_walk_can_reuse_an_edge_while_reach_keeps_the_anchor_at_zero() {
    let mut db = Connection::open_in_memory().unwrap();
    seed(&db);
    assert!(
        db.execute("INSERT INTO graph_edges VALUES(11,4,1,1)", [])
            .is_err()
    );
    db.execute("INSERT INTO graph_edges VALUES(15,3,3,1)", [])
        .unwrap();
    let mut tx = db.transaction().unwrap();
    let read = GraphRead::tables(&mut tx, scope()).unwrap();
    let rows = bindings(&read, Key::Integer(3));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].edges, [15, 15]);
    assert_eq!(
        read.reach(&Key::Integer(3)).unwrap(),
        [(Key::Integer(3), 0)]
    );
}

#[test]
fn all_three_node_graphs_match_direct_enumeration() {
    use Key::Integer as I;
    let mut db = Connection::open_in_memory().unwrap();
    seed(&db);
    let mut tx = db.transaction().unwrap();
    tx.execute("DELETE FROM graph_nodes WHERE id=4", [])
        .unwrap();
    // Each bit selects one ordered pair, including loops.
    for mask in 0..512 {
        tx.execute("DELETE FROM graph_edges", []).unwrap();
        let has = |id: i64| mask & (1 << id) != 0;
        for id in (0..9).filter(|&id| has(id)) {
            tx.execute(
                "INSERT INTO graph_edges(id,src,dst) VALUES(?,?,?)",
                [id, 1 + id / 3, 1 + id % 3],
            )
            .unwrap();
        }
        let read = GraphRead::tables(&mut tx, scope()).unwrap();
        for a in 0..3 {
            let mut expected = vec![];
            let mut depths = [None; 3];
            for b in 0..3 {
                let x = 3 * a + b;
                if !has(x) {
                    continue;
                }
                depths[b as usize] = Some(1);
                for d in 0..3 {
                    let y = 3 * b + d;
                    if has(y) {
                        depths[d as usize].get_or_insert(2);
                        expected.push(Binding {
                            via: I(b + 1),
                            destination: I(d + 1),
                            edges: [x, y],
                            property: None,
                        });
                    }
                }
            }
            depths[a as usize] = Some(0);
            let mut reach: Vec<_> = depths
                .iter()
                .enumerate()
                .filter_map(|(i, d)| d.map(|depth| (I(i as i64 + 1), depth)))
                .collect();
            reach.sort_by_key(|pair| pair.1);
            assert_eq!(bindings(&read, I(a + 1)), expected, "mask={mask} start={a}");
            assert_eq!(
                read.reach(&I(a + 1)).unwrap(),
                reach,
                "mask={mask} start={a}"
            );
        }
    }
}
