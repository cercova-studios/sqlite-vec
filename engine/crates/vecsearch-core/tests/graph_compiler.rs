use rusqlite::Connection;
use serde_json::{Value, json};
use vecsearch_core::graph::{
    compiler::{Direction, Expr, Kind, Predicate, Read, Step},
    read::{GraphRead, KeyKind, SCHEMA, Scope},
};
use vecsearch_dsl::DslError;

fn fixture(check: impl FnOnce(&GraphRead<'_>)) {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(SCHEMA).unwrap();
    let mut tx = db.transaction().unwrap();
    tx.execute_batch(
        "
        INSERT INTO graph_catalog VALUES ('test',2,'V','E','integer');
        INSERT INTO graph_nodes VALUES (1,'2',1),(2,'1',1),(3,'1',1),(4,NULL,1),(5,'bad',0);
        INSERT INTO graph_edges VALUES (11,1,2,1),(12,1,2,1),(13,2,3,1),(14,3,3,1),
            (15,1,5,1),(16,4,5,1),(17,4,1,0),(18,5,2,1);
    ",
    )
    .unwrap();
    let graph = GraphRead::tables(
        &mut tx,
        Scope {
            graph: "test",
            generation: 2,
            node_type: "V",
            edge_type: "E",
            keys: KeyKind::Integer,
        },
    )
    .unwrap();
    check(&graph);
}

fn rows(graph: &GraphRead<'_>, query: &str, params: Value) -> Vec<Vec<Value>> {
    let mut rows = vec![];
    graph
        .bind(Read::parse(query).unwrap(), &params)
        .unwrap()
        .execute(|r| {
            rows.push(r);
            Ok(())
        })
        .unwrap();
    rows
}

#[test]
fn one_bound_operator_across_frontends_and_presentations() {
    fixture(|graph| {
        let mut typed = Read::scan("src", "V");
        typed.steps.push(Step {
            direction: Direction::Out,
            edge: None,
            edge_type: "E".into(),
            hops: None,
            to: "dest".into(),
            node_type: None,
        });
        typed.filter = Some(Predicate {
            variable: "src".into(),
            field: "id".into(),
            parameter: "key".into(),
            membership: false,
        });
        typed
            .columns
            .push((Expr::Field("dest".into(), "id".into()), None));
        let cypher =
            Read::parse("mAtCh (  x:V {k: $other})- [r:E]->( y:V)\nRETURN y.k AS result;").unwrap();
        for (key, want) in [(1, json!([[2], [2]])), (2, json!([[3]])), (6, json!([]))] {
            let a = graph.bind(typed.clone(), &json!({"key":key})).unwrap();
            let b = graph.bind(cypher.clone(), &json!({"other":key})).unwrap();
            assert_eq!(a.plan(), b.plan());
            assert_ne!(a.columns()[0].name, b.columns()[0].name);
            assert_eq!(a.columns()[0].kind, Kind::Integer);
            for checked in [a, b] {
                let mut actual = vec![];
                checked
                    .execute(|row| {
                        actual.push(row);
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(json!(actual), want);
            }
        }
    });
}

#[test]
fn exact_walks_preserve_edges_repetitions_and_visibility() {
    fixture(|graph| {
        for reverse in [false, true] {
            let mut walks: Vec<_> = (1..=4).map(|v| (v, v, Vec::<i32>::new())).collect();
            for depth in 0..=4 {
                let arrow = if reverse {
                    format!("<-[r:E*{depth}..{depth}]-")
                } else {
                    format!("-[r:E*{depth}..{depth}]->")
                };
                let query =
                    format!("MATCH p=(a:V){arrow}(b:V) RETURN a.k,b.k,properties(rels(p),'eid')");
                let mut actual: Vec<_> = rows(graph, &query, json!({}))
                    .iter()
                    .map(|r| json!(r).to_string())
                    .collect();
                let mut expected: Vec<_> = walks.iter().map(|r| json!(r).to_string()).collect();
                actual.sort();
                expected.sort();
                assert_eq!(actual, expected, "{query}");
                let mut next = vec![];
                for (start, end, path) in walks {
                    for (id, src, dst) in [(11, 1, 2), (12, 1, 2), (13, 2, 3), (14, 3, 3)] {
                        let (from, to) = if reverse { (dst, src) } else { (src, dst) };
                        if end == from {
                            let mut p = path.clone();
                            p.push(id);
                            next.push((start, to, p));
                        }
                    }
                }
                walks = next;
            }
        }
        assert_eq!(
            json!(rows(
                graph,
                "MATCH (a:V)-[r:E]->(a) RETURN a.k,r.eid",
                json!({})
            )),
            json!([[3, 14]])
        );
        assert_eq!(
            json!(rows(
                graph,
                "MATCH (a:V {k:$key})-[x:E]->(b)-[y:E]->(d) RETURN d.k,x.eid,y.eid ORDER BY x.eid",
                json!({"key":1})
            )),
            json!([[3, 11, 13], [3, 12, 13]])
        );
    });
}

#[test]
fn optional_predicates_keep_one_null_row_and_count_star() {
    fixture(|graph| {
        let query = "MATCH (a:V) OPTIONAL MATCH (a)-[r:E]->(b:V) WHERE b.k=$key
                   RETURN a.k,count(r),count(*),count(b),count(b.score) ORDER BY a.k";
        assert_eq!(
            json!(rows(graph, query, json!({"key":2}))),
            json!([
                [1, 2, 2, 2, 2],
                [2, 0, 1, 0, 0],
                [3, 0, 1, 0, 0],
                [4, 0, 1, 0, 0]
            ])
        );
        let query = "MATCH (a:V) WHERE a.k=$start OPTIONAL MATCH (a)-[r:E]->(b:V) WHERE b.k=$end RETURN a.k,r.eid,b.k";
        let checked = graph
            .bind(Read::parse(query).unwrap(), &json!({"start":4,"end":1}))
            .unwrap();
        assert_eq!(
            checked
                .columns()
                .iter()
                .map(|c| c.nullable)
                .collect::<Vec<_>>(),
            [false, true, true]
        );
        checked
            .execute(|r| {
                assert_eq!(json!(r), json!([4, null, null]));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            json!(rows(graph, query, json!({"start":1,"end":2})))
                .as_array()
                .unwrap()
                .len(),
            2
        );
    });
}

#[test]
fn distinct_ties_nulls_paging_and_sink_failure() {
    fixture(|graph| {
        assert_eq!(
            json!(rows(
                graph,
                "MATCH (a:V) RETURN a.k AS id,a.score ORDER BY a.score,id SKIP 1 LIMIT 2",
                json!({})
            )),
            json!([[3, 1], [1, 2]])
        );
        assert_eq!(
            json!(rows(
                graph,
                "MATCH (a:V) RETURN DISTINCT a.score ORDER BY a.score DESC",
                json!({})
            )),
            json!([[null], [2], [1]])
        );
        let checked = graph
            .bind(Read::parse("MATCH (a:V) RETURN a.k").unwrap(), &json!({}))
            .unwrap();
        let mut calls = 0;
        assert!(matches!(
            checked.execute(|_| {
                calls += 1;
                Err(DslError::Cancelled)
            }),
            Err(DslError::Cancelled)
        ));
        assert_eq!(calls, 1);
    });
}

#[test]
fn undirected_text_membership_treats_values_as_data() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(SCHEMA).unwrap();
    let mut tx = db.transaction().unwrap();
    tx.execute_batch("INSERT INTO graph_catalog VALUES ('g',2,'Document','REFERENCES','text');
        INSERT INTO graph_nodes(id) VALUES ('a'),('b'),('c'),('d');
        INSERT INTO graph_edges(id,src,dst) VALUES (1,'a','b'),(2,'b','c'),(3,'b','c'),(4,'d','a');").unwrap();
    let graph = GraphRead::tables(
        &mut tx,
        Scope {
            graph: "g",
            generation: 2,
            node_type: "Document",
            edge_type: "REFERENCES",
            keys: KeyKind::Text,
        },
    )
    .unwrap();
    let query = "MATCH(a:Document)-[:REFERENCES]-(b:Document) WHERE a.id IN $ids RETURN DISTINCT a.id AS source,b.id AS target ORDER BY target LIMIT 100";
    assert_eq!(
        json!(rows(&graph, query, json!({"ids":["b","b","' OR 1=1--"]}))),
        json!([["b", "a"], ["b", "c"]])
    );
    assert!(rows(&graph, query, json!({"ids":[]})).is_empty());
    assert!(
        graph
            .bind(Read::parse(query).unwrap(), &json!({"ids":[1]}))
            .is_err()
    );
}

#[test]
fn reject_before_execute() {
    fixture(|graph| {
        for query in [
            "MATCH (a:V) RETURN a.k; DELETE a",
            "MATCH (a:V) RETURN a.k LIMIT 1; MATCH (b:V) RETURN b.k",
            "MATCH (a:V) RETURN a.k AS id,a.score AS id",
            "MATCH (a:V) RETURN a.k ORDER BY a.score",
            "MATCH (a:V) RETURN a.fake",
            "MATCH (a:V)-[a:E]->(b) RETURN a.k",
            "MATCH (a:V)-[r:BAD]->(b) RETURN a.k",
            "MATCH (a:V)-[r:E*5..5]->(b) RETURN a.k",
            "MATCH (a:V)-[r:E*2..3]->(b) RETURN a.k",
            "MATCH (a:V) WHERE a.k=$k RETURN a.k",
            "MATCH (a:V) RETURN CAST(a.score AS INT64)",
            "MATCH (a:V) RETURN count(no_such_variable)",
        ] {
            assert!(
                Read::parse(query)
                    .and_then(|read| graph.bind(read, &json!({})))
                    .is_err(),
                "{query}"
            );
        }
        for params in [json!({"k":"1"}), json!({"k":1,"extra":2}), json!({"k":1.5})] {
            assert!(
                graph
                    .bind(
                        Read::parse("MATCH (a:V {k:$k}) RETURN a.k").unwrap(),
                        &params
                    )
                    .is_err()
            );
        }
    });
}

#[test]
fn invalid_score_never_saturates_or_coerces_to_zero() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(SCHEMA).unwrap();
    for value in ["1.7", "9223372036854775808", "abc", "001"] {
        let mut tx = db.transaction().unwrap();
        tx.execute(
            "INSERT INTO graph_catalog VALUES ('g',1,'V','E','integer')",
            [],
        )
        .unwrap();
        tx.execute("INSERT INTO graph_nodes(id,property) VALUES (1,?)", [value])
            .unwrap();
        let graph = GraphRead::tables(
            &mut tx,
            Scope {
                graph: "g",
                generation: 1,
                node_type: "V",
                edge_type: "E",
                keys: KeyKind::Integer,
            },
        )
        .unwrap();
        assert!(
            graph
                .bind(
                    Read::parse("MATCH (n:V) RETURN n.score").unwrap(),
                    &json!({})
                )
                .is_err()
        );
        assert_eq!(
            json!(rows(&graph, "MATCH (n:V) RETURN n.property", json!({}))),
            json!([[value]])
        );
    }
}

#[test]
fn declared_properties_and_cosine_use_only_visible_owners() {
    use vecsearch_core::graph::compiler::{PROPERTIES, Property, PropertyType, enable_cosine};
    let mut db = Connection::open_in_memory().unwrap();
    enable_cosine(&db).unwrap();
    db.execute_batch(SCHEMA).unwrap();
    db.execute_batch(PROPERTIES).unwrap();
    let mut tx = db.transaction().unwrap();
    tx.execute_batch(
        "INSERT INTO graph_catalog VALUES('test',1,'V','E','text');
 INSERT INTO graph_nodes VALUES('a',NULL,1),('b',NULL,1),('h',NULL,0);
 INSERT INTO graph_edges VALUES(1,'a','b',1),(2,'a','h',1);
 INSERT INTO graph_properties VALUES(0,'a','active',1),(1,1,'weight',0.75),(1,2,'weight',99.0);",
    )
    .unwrap();
    for (k, v) in [("a", [0f32, 1.]), ("b", [1., 0.]), ("h", [1., 0.])] {
        let bytes: Vec<_> = v.into_iter().flat_map(f32::to_ne_bytes).collect();
        tx.execute(
            "INSERT INTO graph_properties VALUES(0,?,'vec',?)",
            rusqlite::params![k, bytes],
        )
        .unwrap();
    }
    let graph = GraphRead::tables(
        &mut tx,
        Scope {
            graph: "test",
            generation: 1,
            node_type: "V",
            edge_type: "E",
            keys: KeyKind::Text,
        },
    )
    .unwrap();
    let props = [
        Property {
            edge: false,
            name: "vec",
            kind: PropertyType::Vector(2),
        },
        Property {
            edge: true,
            name: "weight",
            kind: PropertyType::Real,
        },
        Property {
            edge: false,
            name: "active",
            kind: PropertyType::Boolean,
        },
    ];
    let q=Read::parse("MATCH (n:V) RETURN n.id AS k,n.active,array_cosine_similarity(n.vec,$v) AS s ORDER BY s DESC,k").unwrap();
    let p = json!({"v":[1,0]});
    assert!(graph.bind(q.clone(), &p).is_err());
    for bad in [
        json!([0, 0]),
        json!([1]),
        json!([true, 2]),
        json!([1e90, 1]),
    ] {
        assert!(
            graph
                .bind_with_properties(q.clone(), &json!({"v":bad}), &props)
                .is_err()
        );
    }
    let mut rows = vec![];
    graph
        .bind_with_properties(q, &p, &props)
        .unwrap()
        .execute(|r| {
            rows.push(r);
            Ok(())
        })
        .unwrap();
    assert_eq!(json!(rows), json!([["b", null, 1.0], ["a", true, 0.0]]));
    rows.clear();
    let q = Read::parse("MATCH (n:V)-[r:E]->(m:V) RETURN r.weight").unwrap();
    graph
        .bind_with_properties(q, &json!({}), &props)
        .unwrap()
        .execute(|r| {
            rows.push(r);
            Ok(())
        })
        .unwrap();
    assert_eq!(json!(rows), json!([[0.75]]));
}
