use rusqlite::Connection;
use serde_json::{Value, json};
use vecsearch_core::graph::application::{Error, Session};

const SCHEMA: &str = "CREATE NODE TABLE V(k INT64 PRIMARY KEY, score INT64);CREATE REL TABLE E(FROM V TO V,eid INT64)";
const ADD: &str = "CREATE (:V{k:$k,score:$s})";
const EDGE: &str = "MATCH (a:V {k:$a}),(b:V {k:$b}) CREATE (a)-[:E {eid:$i}]->(b)";
const READ: &str = "MATCH (x:V) RETURN x.k,x.score ORDER BY x.k";
const LOOKUP: &str = "MATCH (x:V) WHERE x.k=$k RETURN x.score";

fn run(session: &mut Session, text: &str) -> Value {
    json!(session.execute(text, &json!({})).unwrap())
}

#[test]
fn syntax_preflight_and_runtime_failures_have_different_boundaries() {
    let mut s = Session::open(":memory:").unwrap();
    run(&mut s, SCHEMA);
    let add = "CREATE (:V{k:1,score:2})";
    for bad in [
        "CREATE (",
        "LOAD 'no'",
        "COPY V FROM 'unknown' (header=true,delim=',')",
        "ATTACH 'x'",
        "SAVEPOINT a",
    ] {
        assert_eq!(
            s.execute(&format!("{add};{bad}"), &json!({})),
            Err(Error::Invalid)
        );
        assert_eq!(run(&mut s, READ), json!([[]]));
        assert_eq!(s.generation().unwrap(), 2);
    }
    assert_eq!(
        s.execute(&format!("{add};{add}"), &json!({})),
        Err(Error::Duplicate)
    );
    assert_eq!(run(&mut s, READ), json!([[[1, 2]]]));
    assert_eq!(s.generation().unwrap(), 3);
    for bad in [
        add,
        "MATCH (x:Missing) RETURN x.k",
        "RETURN CAST('bad' AS INT64)",
    ] {
        run(&mut s, "BEGIN TRANSACTION; CREATE (:V{k:2})");
        assert!(s.execute(bad, &json!({})).is_err());
        assert_eq!(s.execute("COMMIT", &json!({})), Err(Error::Transaction));
        assert_eq!(run(&mut s, READ), json!([[[1, 2]]]));
        assert_eq!(s.generation().unwrap(), 3);
    }
    run(&mut s, "BEGIN TRANSACTION; CREATE (:V{k:2})");
    assert_eq!(s.execute("CREATE (", &json!({})), Err(Error::Invalid));
    run(&mut s, "COMMIT");
    assert_eq!(run(&mut s, READ), json!([[[1, 2], [2, null]]]));
    assert_eq!(
        s.execute("RETURN CAST($s AS INT64)", &json!({"s":"bad"})),
        Err(Error::Cast)
    );
}

#[test]
fn commit_visibility_savepoints_busy_and_durable_index_state() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("graph.db");
    let mut a = Session::open(&file).unwrap();
    run(&mut a, SCHEMA);
    let mut b = Session::open(&file).unwrap();
    assert_eq!(a.savepoint(), Err(Error::Transaction));
    run(&mut a, "BEGIN TRANSACTION");
    let insert = a.prepare(ADD).unwrap();
    for i in [1, 2] {
        a.execute_prepared(&insert, &json!({"k":i,"s":10*i}))
            .unwrap();
    }
    assert_eq!(b.execute(ADD, &json!({"k":3,"s":4})), Err(Error::Busy));
    assert_eq!(run(&mut b, READ), json!([[]]));
    assert_eq!(b.generation().unwrap(), 2);
    a.savepoint().unwrap();
    a.execute(EDGE, &json!({"a":1,"b":2,"i":7})).unwrap();
    a.savepoint().unwrap();
    run(&mut a, "MATCH (x:V{k:1}) SET x.score=99");
    assert_eq!(run(&mut a, READ), json!([[[1, 99], [2, 20]]]));
    a.rollback_to().unwrap();
    a.release().unwrap();
    assert_eq!(run(&mut a, READ), json!([[[1, 10], [2, 20]]]));
    assert_eq!(a.generation().unwrap(), 5);
    a.rollback_to().unwrap();
    a.release().unwrap();
    assert_eq!(a.generation().unwrap(), 4);
    a.execute(EDGE, &json!({"a":2,"b":1,"i":8})).unwrap();
    run(&mut a, "COMMIT; CHECKPOINT");
    assert_eq!(b.generation().unwrap(), 5);
    let q = "MATCH (x:V)-[e:E]->(y:V) RETURN x.k,e.eid,y.k";
    assert_eq!(run(&mut b, q), json!([[[2, 8, 1]]]));
    drop(a);
    drop(b);
    let mut c = Session::open(&file).unwrap();
    assert_eq!(run(&mut c, q), json!([[[2, 8, 1]]]));
    assert_eq!(
        c.execute("MATCH (x:V{k:2}) DELETE x", &json!({})),
        Err(Error::Invalid)
    );
    let raw = Connection::open(&file).unwrap();
    for idx in ["app_out", "app_in"] {
        let sql = format!("SELECT src,id,dst FROM app_edges INDEXED BY {idx} WHERE label='E'");
        let edge: [i64; 3] = raw
            .query_row(&sql, [], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?]))
            .unwrap();
        assert_eq!(edge, [2, 8, 1]);
    }
    assert_eq!(
        raw.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
}

#[test]
fn prepared_schema_identity_survives_data_changes_but_not_recreated_ddl() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("graph.db");
    let mut s = Session::open(&file).unwrap();
    let mut other = Session::open(&file).unwrap();
    run(&mut s, "BEGIN TRANSACTION");
    run(&mut s, SCHEMA);
    let stale = s.prepare(LOOKUP).unwrap();
    run(&mut s, "ROLLBACK");
    assert_eq!(s.generation().unwrap(), 0);
    run(&mut other, SCHEMA);
    assert_eq!(
        s.execute_prepared(&stale, &json!({"k":1})),
        Err(Error::Stale)
    );
    let lookup = s.prepare(LOOKUP).unwrap();
    run(&mut other, "CREATE (:V{k:1,score:7})");
    assert_eq!(
        s.execute_prepared(&lookup, &json!({"k":1})).unwrap(),
        vec![vec![vec![json!(7)]]]
    );
    run(&mut other, "CREATE NODE TABLE Extra(k INT64 PRIMARY KEY)");
    assert_eq!(
        s.execute_prepared(&lookup, &json!({"k":1})),
        Err(Error::Stale)
    );
}

#[test]
fn copy_is_atomic_per_statement_and_never_opens_client_paths() {
    let mut s = Session::open(":memory:").unwrap();
    run(
        &mut s,
        "CREATE NODE TABLE N(id STRING, title STRING, enabled BOOLEAN, PRIMARY KEY(id));CREATE REL TABLE L(FROM N TO N, weight DOUBLE)",
    );
    let copy = "COPY N FROM 'source' (header=true, delim=',')";
    for (rows, error) in [
        (
            "id,title,enabled\na,one,true\na,two,false",
            Error::Duplicate,
        ),
        ("id,title,enabled\na,one,true\nb,two,7", Error::Cast),
        ("id,title,enabled\na,one,true\nb,two", Error::Invalid),
        ("title,id,enabled\na,one,true", Error::Invalid),
    ] {
        s.register_csv("source", rows.as_bytes().to_vec()).unwrap();
        assert_eq!(s.execute(copy, &json!({})), Err(error));
        assert_eq!(s.generation().unwrap(), 2);
        assert_eq!(run(&mut s, "MATCH (n:N) RETURN count(n)"), json!([[[0]]]));
    }
    s.register_csv(
        "source",
        b"id,title,enabled\na,\"one,two\",true\nb,three,false".to_vec(),
    )
    .unwrap();
    run(&mut s, copy);
    s.register_csv("edges", b"FROM,TO,weight\na,b,1.5\na,b,0.5".to_vec())
        .unwrap();
    run(&mut s, "COPY L FROM 'edges' (header=true,delim=',')");
    let rows = run(
        &mut s,
        "MATCH (a:N)-[e:L]->(b:N) RETURN a.title,b.enabled,e.weight ORDER BY e.weight",
    );
    assert_eq!(
        rows,
        json!([[["one,two", false, 0.5], ["one,two", false, 1.5]]])
    );
}

#[test]
fn interrupted_path_releases_the_snapshot() {
    let mut session = Session::open(":memory:").unwrap();
    run(
        &mut session,
        "CREATE NODE TABLE N(id INT64 PRIMARY KEY);CREATE REL TABLE L(FROM N TO N);CREATE (:N{id:1})",
    );
    let rows = format!("FROM,TO\n{}", "1,1\n".repeat(100));
    session.register_csv("edges", rows.into_bytes()).unwrap();
    run(&mut session, "COPY L FROM 'edges' (header=true,delim=',')");
    let handle = session.interrupt_handle();
    let result = std::thread::scope(|scope| {
        let (done, rx) = std::sync::mpsc::channel::<()>();
        scope.spawn(move || {
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                rx.recv_timeout(std::time::Duration::from_millis(10))
            {
                handle.interrupt();
            }
        });
        let result = session.execute("MATCH (x:N)-[e:L*4..4]->(y:N) RETURN count(*)", &json!({}));
        drop(done);
        result
    });
    assert_eq!(result, Err(Error::Interrupted));
    assert_eq!(run(&mut session, "MATCH (n:N) RETURN n.id"), json!([[[1]]]));
}

#[test]
fn declared_schema_does_not_inherit_synthetic_read_aliases() {
    let mut s = Session::open(":memory:").unwrap();
    run(
        &mut s,
        "CREATE NODE TABLE N(k INT64 PRIMARY KEY);CREATE REL TABLE L(FROM N TO N); CREATE (:N{k:1})",
    );
    for q in [
        "MATCH (a:N) RETURN a.id",
        "MATCH (a:N) RETURN a.score",
        "MATCH (a:N) RETURN a.labeltext",
        "MATCH (a:N) WHERE a.id=$id RETURN a.k",
        "MATCH (a:N)-[r:L]->(b:N) RETURN r.eid",
        "MATCH p=(a:N)-[r:L*2..2]->(b:N) RETURN properties(rels(p),'eid')",
    ] {
        let p = if q.contains("$id") {
            json!({"id":1})
        } else {
            json!({})
        };
        assert_eq!(s.execute(q, &p), Err(Error::Invalid), "{q}");
    }
    assert_eq!(
        run(
            &mut s,
            "MATCH (a:N) OPTIONAL MATCH (a)-[r:L]->(b:N) RETURN count(a),count(r),count(*)"
        ),
        json!([[[1, 0, 1]]])
    );
}

#[test]
fn nested_begin_aborts_active_transaction() {
    let mut s = Session::open(":memory:").unwrap();
    run(&mut s, SCHEMA);
    run(&mut s, "BEGIN TRANSACTION;CREATE (:V{k:1})");
    assert_eq!(
        s.execute("BEGIN TRANSACTION", &json!({})),
        Err(Error::Transaction)
    );
    assert_eq!(s.execute("COMMIT", &json!({})), Err(Error::Transaction));
    assert_eq!(run(&mut s, READ), json!([[]]));
}
#[test]
fn batch_parameters_are_rejected_before_dispatch() {
    let mut s = Session::open(":memory:").unwrap();
    run(&mut s, SCHEMA);
    assert_eq!(
        s.execute(&format!("{ADD};{ADD}"), &json!({"k":1,"s":3})),
        Err(Error::Invalid)
    );
    assert_eq!(run(&mut s, READ), json!([[]]));
}

#[test]
fn busy_commit_preserves_explicit_transaction_for_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph.db");
    run(&mut Session::open(&path).unwrap(), SCHEMA);
    // A rollback-journal reader holds a shared lock that blocks COMMIT.
    let reader = Connection::open(&path).unwrap();
    reader
        .execute_batch("PRAGMA journal_mode=DELETE;BEGIN;SELECT * FROM app_nodes")
        .unwrap();
    let mut s = Session::open(&path).unwrap();
    run(&mut s, "BEGIN TRANSACTION;CREATE (:V{k:1})");
    assert_eq!(s.execute("COMMIT", &json!({})), Err(Error::Busy));
    assert_eq!(s.generation().unwrap(), 3);
    run(&mut s, "ROLLBACK");
    reader.execute_batch("ROLLBACK").unwrap();
    assert_eq!(s.generation().unwrap(), 2);
    assert_eq!(run(&mut s, READ), json!([[]]));
}

#[test]
fn copy_reads_empty_typed_cells_as_missing_but_never_as_keys() {
    let empty = json!({});
    let mut db = Session::open(":memory:").unwrap();
    db.execute(
        "CREATE NODE TABLE V(k INT64 PRIMARY KEY, score INT64, w DOUBLE, name STRING)",
        &empty,
    )
    .unwrap();
    let copy = "COPY V FROM 'v' (header=true, delim=',')";
    db.register_csv("v", b"k,score,w,name\n1,,,\n".to_vec())
        .unwrap();
    db.execute(copy, &empty).unwrap();
    assert_eq!(
        db.execute("MATCH (n:V) RETURN n.score,n.w,n.name", &empty)
            .unwrap()[0],
        [[Value::Null, Value::Null, json!("")]]
    );
    db.register_csv("v", b"k,score,w,name\n,1,1.5,x\n".to_vec())
        .unwrap();
    assert_eq!(db.execute(copy, &empty), Err(Error::Invalid));
}
