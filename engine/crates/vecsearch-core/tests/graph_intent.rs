use rusqlite::Connection;
use serde_json::{Value, json};
use vecsearch_core::graph::{intent::Intent, read::*, runtime::Meter};

#[test]
fn one_authorized_answer_per_operation() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(SCHEMA).unwrap();
    let mut tx = db.transaction().unwrap();
    tx.execute_batch(
        "INSERT INTO graph_catalog VALUES('demo',7,'V','E','integer');
 INSERT INTO graph_nodes VALUES(1,'a',1),(2,NULL,1),(3,NULL,1),(4,NULL,0),(5,NULL,1);
 INSERT INTO graph_edges VALUES(10,1,2,1),(11,1,2,1),(12,2,3,1),(13,3,1,1),
 (14,1,4,1),(15,4,3,1),(16,1,3,0),(17,5,3,1);",
    )
    .unwrap();
    let graph = GraphRead::tables(
        &mut tx,
        Scope {
            graph: "demo",
            generation: 7,
            node_type: "V",
            edge_type: "E",
            keys: KeyKind::Integer,
        },
    )
    .unwrap();
    let meter = Meter::new(Default::default(), 100000, 4096).unwrap();
    let ask = |tool, args| {
        graph
            .answer(&Intent::resolve(tool, args).unwrap(), &meter)
            .unwrap()
    };
    for (name, mut args, expected) in [
        ("find", json!({"id":1}), json!({"id":1})),
        (
            "neighbors",
            json!({"id":1}),
            json!({"edges":[{"src":1,"edge":10,"dst":2},{"src":1,"edge":11,"dst":2}]}),
        ),
        (
            "path",
            json!({"id":1,"to":3}),
            json!({"route":[{"src":1,"edge":10,"dst":2},{"src":2,"edge":12,"dst":3}]}),
        ),
        (
            "impact",
            json!({"id":3}),
            json!({"tree":[{"src":1,"edge":10,"dst":2},{"src":2,"edge":12,"dst":3},{"src":5,"edge":17,"dst":3}]}),
        ),
        (
            "verify",
            json!({"id":1,"to":3,"via":2}),
            json!({"verdict":"unknown","bypass":null}),
        ),
        (
            "verify",
            json!({"id":1,"to":3,"via":5}),
            json!({"verdict":"false","bypass":[{"src":1,"edge":10,"dst":2},{"src":2,"edge":12,"dst":3}]}),
        ),
        ("fetch", json!({"ref":1}), json!({"id":1,"property":"a"})),
    ] {
        let direct = ask(name, args.clone()).unwrap();
        assert_eq!(direct["evidence"], expected);
        assert_eq!(
            direct["scope"],
            json!({"graph":"demo","generation":7,"node_type":"V","edge_type":"E"})
        );
        assert_eq!(direct["time"], Value::Null);
        args["op"] = json!(name);
        assert_eq!(ask("query", args.clone()).unwrap(), direct);
        if matches!(name, "neighbors" | "impact" | "path") {
            assert_eq!(ask("explore", args).unwrap(), direct)
        }
    }
    assert_eq!(ask("fetch", json!({"ref":4})), None);
    assert_eq!(ask("verify", json!({"id":1,"to":3,"via":4})), None);
    assert_eq!(
        ask("path", json!({"id":1,"to":1})).unwrap()["evidence"]["route"],
        json!([])
    );
    let tiny = Meter::new(Default::default(), 3, 4096).unwrap();
    assert!(
        graph
            .answer(
                &Intent::resolve("path", json!({"id":1,"to":2})).unwrap(),
                &tiny
            )
            .is_err()
    );
}
#[test]
fn refuse_ambiguous_discriminators_and_unavailable_time() {
    for (tool, args) in [
        ("query", json!({"id":1})),
        ("explore", json!({"op":"find","id":1})),
        ("path", json!({"op":"neighbors","id":1})),
        ("find", json!({"id":1,"as_of":7})),
        ("find", json!({"id":1,"coverage":"complete"})),
        ("fetch", json!({"ref":false})),
    ] {
        assert!(Intent::resolve(tool, args).is_err())
    }
}
