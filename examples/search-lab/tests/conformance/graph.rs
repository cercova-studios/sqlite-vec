use super::*;
use rusqlite::{params, types::ValueRef};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

type Edge = (Option<i64>, Option<i64>);
type Hops = Vec<(i64, i64)>;

#[derive(Deserialize)]
struct Data {
    graphs: Vec<Graph>,
    identity_examples: Vec<(String, String, i64)>,
}

#[derive(Deserialize)]
struct Graph {
    name: String,
    nodes: Vec<i64>,
    edges: Vec<(i64, Option<i64>, Option<i64>)>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    start: i64,
    depth: Option<i64>,
    expected: Hops,
}

fn fixture_data() -> Data {
    serde_json::from_str(include_str!("../../graph-fixtures.json")).unwrap()
}

fn pairs(graph: &Graph) -> Vec<Edge> {
    graph
        .edges
        .iter()
        .map(|&(_, src, dst)| (src, dst))
        .collect()
}

fn memory() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    load(&db);
    db
}

fn setup(db: &Connection, graph: &Graph) {
    db.execute_batch("create table nodes(id integer primary key);create table edges(id integer primary key,src,dst)").unwrap();
    for &id in &graph.nodes {
        db.execute("insert into nodes values (?)", [id]).unwrap();
    }
    for &(id, src, dst) in &graph.edges {
        db.execute("insert into edges values (?,?,?)", params![id, src, dst])
            .unwrap();
    }
}

fn hops(
    db: &Connection,
    table: &str,
    columns: (&str, &str),
    start: Option<i64>,
    depth: Option<i64>,
) -> rusqlite::Result<Hops> {
    db.prepare("select node,depth from graph_bfs(?,?,?,?,?) order by depth,node")?
        .query_map(params![table, columns.0, columns.1, start, depth], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect()
}

fn native(db: &Connection, start: i64, depth: Option<i64>) -> Hops {
    hops(db, "edges", ("src", "dst"), Some(start), depth).unwrap()
}

// All-pairs Floyd–Warshall relaxation is independent of native BFS.
fn minimum_hops(edges: &[Edge], anchors: &[i64], max_depth: Option<i64>) -> Hops {
    let dense: Vec<_> = edges
        .iter()
        .filter_map(|&(src, dst)| src.zip(dst))
        .collect();
    let vertices: BTreeSet<_> = anchors
        .iter()
        .copied()
        .chain(dense.iter().flat_map(|&(s, d)| [s, d]))
        .collect();
    let vertices: Vec<_> = vertices.into_iter().collect();
    let rows: BTreeMap<_, _> = vertices
        .iter()
        .enumerate()
        .map(|(i, &id)| (id, i))
        .collect();
    let n = vertices.len();
    let inf = i64::MAX / 2;
    let mut distance = vec![vec![inf; n]; n];
    for (i, row) in distance.iter_mut().enumerate() {
        row[i] = 0;
    }
    for (s, d) in dense {
        let cell = &mut distance[rows[&s]][rows[&d]];
        *cell = (*cell).min(1);
    }
    for p in 0..n {
        for s in 0..n {
            for d in 0..n {
                distance[s][d] = distance[s][d].min(distance[s][p] + distance[p][d]);
            }
        }
    }
    let mut result: Hops = vertices
        .iter()
        .enumerate()
        .filter_map(|(d, &id)| {
            let best = anchors.iter().map(|s| distance[rows[s]][d]).min()?;
            (best != inf && max_depth.is_none_or(|cap| best <= cap)).then_some((id, best))
        })
        .collect();
    result.sort_by_key(|&(id, depth)| (depth, id));
    result
}

fn row_values(db: &Connection, sql: &str) -> Value {
    let mut stmt = db.prepare(sql).unwrap();
    let count = stmt.column_count();
    let rows: Vec<_> = stmt
        .query_map([], |row| {
            (0..count)
                .map(|i| {
                    Ok(match row.get_ref(i)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Integer(x) => json!(x),
                        ValueRef::Text(x) => json!(std::str::from_utf8(x).unwrap()),
                        other => panic!("unexpected value: {other:?}"),
                    })
                })
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    json!(rows)
}

#[test]
fn fixture_expectations_and_shortest_sequences_match_oracle() {
    for graph in fixture_data().graphs {
        let db = memory();
        setup(&db, &graph);
        let edges = pairs(&graph);
        let reversed: Vec<_> = edges.iter().map(|&(s, d)| (d, s)).collect();
        for case in &graph.cases {
            assert_eq!(
                minimum_hops(&edges, &[case.start], case.depth),
                case.expected,
                "{}",
                graph.name
            );
            assert_eq!(
                native(&db, case.start, case.depth),
                case.expected,
                "{}",
                graph.name
            );
        }
        let points: Vec<_> = graph.nodes.iter().copied().chain([99]).collect();
        for &start in &points {
            for depth in [
                None,
                Some(0),
                Some(1),
                Some(2),
                Some(graph.nodes.len() as i64 + 1),
            ] {
                assert_eq!(
                    native(&db, start, depth),
                    minimum_hops(&edges, &[start], depth)
                );
                assert_eq!(
                    hops(&db, "edges", ("dst", "src"), Some(start), depth).unwrap(),
                    minimum_hops(&reversed, &[start], depth)
                );
            }
            let distances: BTreeMap<_, _> =
                minimum_hops(&edges, &[start], None).into_iter().collect();
            let mut paths = db.prepare("select step,node from graph_shortest_path('edges','src','dst',?,?) order by step").unwrap();
            for &target in &points {
                let rows: Hops = paths
                    .query_map([start, target], |row| Ok((row.get(0)?, row.get(1)?)))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                let Some(&length) = distances.get(&target) else {
                    assert!(rows.is_empty());
                    continue;
                };
                assert_eq!(
                    rows.iter().map(|r| r.0).collect::<Vec<_>>(),
                    (0..=length).collect::<Vec<_>>()
                );
                let sequence: Vec<_> = rows.into_iter().map(|r| r.1).collect();
                assert_eq!(sequence.first(), Some(&start));
                assert_eq!(sequence.last(), Some(&target));
                assert_eq!(
                    sequence.iter().collect::<BTreeSet<_>>().len(),
                    sequence.len()
                );
                assert!(
                    sequence
                        .windows(2)
                        .all(|w| edges.contains(&(Some(w[0]), Some(w[1]))))
                );
            }
        }
        db.execute_batch("create view undirected as select src,dst from edges union all select dst,src from edges").unwrap();
        let both: Vec<_> = edges.into_iter().chain(reversed).collect();
        assert_eq!(
            hops(
                &db,
                "undirected",
                ("src", "dst"),
                Some(graph.nodes[0]),
                None
            )
            .unwrap(),
            minimum_hops(&both, &[graph.nodes[0]], None)
        );
    }
}

#[test]
fn graph_identity_edge_bags_optional_nulls_and_path_bindings() {
    let data = fixture_data();
    let db = memory();
    setup(&db, &data.graphs[0]);
    for (sql, want) in [
        (
            "select id from edges where src=1 and dst=2 order by id",
            json!([[101], [105]]),
        ),
        ("select count(*) from edges where src=1", json!([[3]])),
        (
            "select count(*) from graph_bfs('edges','src','dst',1,1) where depth=1",
            json!([[2]]),
        ),
        (
            "select n.id,e.id,e.dst from nodes n left join edges e on e.src=n.id where n.id=5",
            json!([[5, null, null]]),
        ),
        (
            "select count(*),count(e.id) from nodes n left join edges e on e.src=n.id where n.id=5",
            json!([[1, 0]]),
        ),
        ("select id from nodes where id=99", json!([])),
    ] {
        assert_eq!(row_values(&db, sql), want);
    }
    db.execute_batch(
        "alter table nodes add column name text;
        alter table edges add column label text default 'CALLS';
        update edges set label='FLOWS_TO' where id=102;
        create view calls as select src,dst from edges where label='CALLS';
        create table catalog(graph text,node_type text,id integer,primary key(graph,node_type,id));
        create table function_edges(src,dst);insert into function_edges values (1,2);
        create table file_edges(src,dst);insert into file_edges values (1,3)",
    )
    .unwrap();
    assert_eq!(
        row_values(
            &db,
            "select id,name,name=null,name is null from nodes where id=5"
        ),
        json!([[5, null, null, 1]])
    );
    let calls = hops(&db, "calls", ("src", "dst"), Some(1), None).unwrap();
    assert_eq!(calls, [(1, 0), (2, 1), (4, 2)]);
    assert_eq!(
        calls,
        minimum_hops(
            &data.graphs[0]
                .edges
                .iter()
                .filter(|e| e.0 != 102)
                .map(|e| (e.1, e.2))
                .collect::<Vec<_>>(),
            &[1],
            None
        )
    );
    assert_eq!(native(&db, 1, None), [(1, 0), (2, 1), (3, 1), (4, 2)]);
    for (graph, kind, id) in &data.identity_examples {
        db.execute(
            "insert into catalog values (?,?,?)",
            params![graph, kind, id],
        )
        .unwrap();
    }
    assert_eq!(
        row_values(&db, "select count(*) from catalog where id=1"),
        json!([[3]])
    );
    assert_eq!(
        row_values(
            &db,
            "select count(*) from catalog where graph='diamond' and node_type='Function' and id=1"
        ),
        json!([[1]])
    );
    assert!(
        db.execute("insert into catalog select * from catalog", [])
            .is_err()
    );
    for (table, id) in [("function_edges", 2), ("file_edges", 3)] {
        assert_eq!(
            hops(&db, table, ("src", "dst"), Some(1), None).unwrap(),
            [(1, 0), (id, 1)]
        );
    }
    let edge_keys: BTreeSet<_> = data
        .graphs
        .iter()
        .flat_map(|g| g.edges.iter().map(|e| (g.name.as_str(), e.0)))
        .collect();
    assert_eq!(
        edge_keys.len(),
        data.graphs.iter().map(|g| g.edges.len()).sum::<usize>()
    );
    assert!(edge_keys.contains(&("diamond", 101)) && edge_keys.contains(&("cycles", 101)));
    let db = memory();
    setup(&db, &data.graphs[1]);
    assert_eq!(
        row_values(&db, "select id,src from edges where src=dst order by id"),
        json!([[101, 1], [105, 3]])
    );
    assert_eq!(native(&db, 1, Some(0)), [(1, 0)]);
    let db = memory();
    setup(&db, &data.graphs[2]);
    assert_eq!(
        row_values(
            &db,
            "select a.src,a.dst,b.dst from edges a join edges b on a.dst=b.src where a.src=1"
        ),
        json!([[1, 2, 3]])
    );
    assert_eq!(
        row_values(
            &db,
            "select node from graph_bfs('edges','src','dst',1,2) where depth=2"
        ),
        json!([])
    );
    assert!(minimum_hops(&pairs(&data.graphs[2]), &[1], None).contains(&(3, 1)));
}

#[test]
fn native_null_rules_and_savepoint_visibility() {
    let db = memory();
    db.execute_batch(
        "create table edges(src,dst);insert into edges values (1,2),(null,'ignored'),(2,null)",
    )
    .unwrap();
    assert_eq!(native(&db, 1, None), [(1, 0), (2, 1)]);
    db.execute_batch("insert into edges values ('invalid',null)")
        .unwrap();
    assert!(
        hops(&db, "edges", ("src", "dst"), Some(1), Some(0))
            .unwrap_err()
            .to_string()
            .contains("must be integers, got TEXT")
    );
    db.execute_batch("delete from edges where src='invalid'")
        .unwrap();
    for (anchor, depth) in [(None, Some(0)), (Some(1), Some(-1))] {
        assert!(hops(&db, "edges", ("src", "dst"), anchor, depth).is_err());
    }
    assert!(
        db.query_row(
            "select node from graph_bfs('edges','src','dst',1,1.5)",
            [],
            |r| r.get::<_, i64>(0)
        )
        .is_err()
    );

    let db = memory();
    setup(&db, &fixture_data().graphs[0]);
    let check = |is_present| {
        let edges = edges_in(&db, "select src,dst from edges");
        for start in [1, 4, 5, 99] {
            assert_eq!(
                native(&db, start, None),
                minimum_hops(&edges, &[start], None)
            );
        }
        assert_eq!(native(&db, 1, None).contains(&(5, 3)), is_present);
    };
    check(false);
    for (sql, present) in [
        ("begin;insert into edges values(200,4,5)", true),
        ("savepoint s;delete from edges where dst=4", false),
        ("rollback to s;release s", true),
        ("rollback", false),
        ("begin;insert into edges values(200,4,5);commit", true),
    ] {
        db.execute_batch(sql).unwrap();
        check(present);
    }
}

fn edges_in(db: &Connection, sql: &str) -> Vec<Edge> {
    db.prepare(sql)
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn seeded_graphs_preserve_set_reachability_under_reordering_and_duplicates() {
    let vertices = [-9, 0, 2, 7, 17, 23];
    let mut state = 736_u64;
    let mut vertex = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        Some(vertices[state as usize % vertices.len()])
    };
    let db = memory();
    db.execute_batch("create table edges(id integer primary key,src,dst)")
        .unwrap();
    for _ in 0..24 {
        let edges: Vec<_> = (0..16).map(|_| (vertex(), vertex())).collect();
        let variants = [
            edges.clone(),
            edges.iter().rev().copied().collect(),
            edges
                .iter()
                .chain(&edges)
                .copied()
                .chain(vertices.map(|v| (Some(v), Some(v))))
                .collect(),
        ];
        for variant in variants {
            db.execute_batch("delete from edges").unwrap();
            for (src, dst) in variant {
                db.execute("insert into edges(src,dst) values (?,?)", params![src, dst])
                    .unwrap();
            }
            for start in vertices.into_iter().chain([99]) {
                for depth in [None, Some(0), Some(1), Some(3)] {
                    let actual = native(&db, start, depth);
                    assert_eq!(actual, minimum_hops(&edges, &[start], depth));
                    assert_eq!(
                        actual.iter().map(|r| r.0).collect::<BTreeSet<_>>().len(),
                        actual.len()
                    );
                }
            }
        }
    }
}

fn rows(hops: &[(i64, i64)]) -> Value {
    json!(
        hops.iter()
            .map(|(id, depth)| json!({"id":id,"depth":depth}))
            .collect::<Vec<_>>()
    )
}

fn reach(anchors: &[i64], depth: i64, limit: usize) -> Value {
    json!({"version":"g1/1","node_type":"Function","edge_type":"CALLS","direction":"out",
        "anchors":anchors,"max_depth":depth,"limit":limit})
}

#[test]
fn catalog_admission_typed_reach_and_bfs_agree_across_transports() {
    for graph in fixture_data().graphs {
        let fixture = Fixture::new();
        let db = fixture.db();
        db.execute_batch(
            "delete from edges;delete from documents;delete from lexical;delete from vectors",
        )
        .unwrap();
        for id in &graph.nodes {
            db.execute("insert into documents(id,document_id,tenant,valid_from,source_id,body) values (?,?,'ours',0,?,'evidence')",
                       params![id,format!("doc:{id}"),format!("source:{id}")]).unwrap();
            db.execute(
                "insert into vectors(rowid,embedding) values (?,'[0,0]')",
                [id],
            )
            .unwrap();
            db.execute(
                "insert into lexical(rowid,body) values (?,'evidence')",
                [id],
            )
            .unwrap();
        }
        for (s, d) in pairs(&graph) {
            db.execute("insert into edges values (?,?)", params![s, d])
                .unwrap();
        }
        let mut cli = fixture.cli();
        let mut mcp = fixture.mcp();
        for (i, case) in graph.cases.iter().enumerate() {
            let admitted = graph.nodes.contains(&case.start);
            let anchors = admitted
                .then_some(case.start)
                .into_iter()
                .collect::<Vec<_>>();
            let want = if admitted {
                case.expected.as_slice()
            } else {
                &[]
            };
            assert_eq!(minimum_hops(&pairs(&graph), &anchors, case.depth), want);
            let depth = case.depth.unwrap_or(8);
            let records = [
                request(
                    "traverse",
                    json!({"ids":[case.start],"depth":depth,"limit":100}),
                ),
                request("reach", reach(&[case.start], depth, 100)),
            ];
            for (n, req) in records.into_iter().enumerate() {
                let result = cli.call(req.clone());
                assert_eq!(result["ok"], true, "{result}");
                assert_eq!(result["rows"], rows(want));
                assert_eq!(
                    result["missing_ids"],
                    if admitted {
                        json!([])
                    } else {
                        json!([case.start])
                    }
                );
                assert_eq!(result["total_reachable"], want.len());
                if n == 1 {
                    assert_eq!(result["node_type"], "Function");
                    assert_eq!(result["edge_type"], "CALLS");
                }
                let other = mcp.tool((i * 2 + n + 2) as u64, req);
                assert_ne!(other["isError"], true);
                assert_eq!(clean(other["structuredContent"].clone()), clean(result));
            }
        }
    }
}

#[test]
fn graph_scope_multi_seed_paging_and_invalid_mappings() {
    let fixture = Fixture::new();
    let db = fixture.db();
    db.execute_batch("insert into edges values (1,6),(6,5)")
        .unwrap();
    let eligible = [1, 2, 3, 4, 5, 10];
    let raw = edges_in(&db, "select src,dst from edges");
    let scoped = edges_in(&db, "select src,dst from admitted_edges");
    assert!(minimum_hops(&raw, &[1], Some(2)).contains(&(5, 2)));
    let expected = minimum_hops(&scoped, &[1], Some(2));
    assert!(!expected.iter().any(|r| r.0 == 5));
    assert_eq!(
        hops(&db, "admitted_edges", ("src", "dst"), Some(1), Some(2)).unwrap(),
        expected
    );
    assert_eq!(native(&db, 99, None), [(99, 0)]);
    let mut cli = fixture.cli();
    for seeds in [&[1][..], &[1, 2], &[5], &[99], &[6], &[1, 5, 6, 99]] {
        let admitted: Vec<_> = seeds
            .iter()
            .copied()
            .filter(|s| eligible.contains(s))
            .collect();
        let missing: Vec<_> = seeds.iter().filter(|s| !eligible.contains(s)).collect();
        for depth in [0, 1, 2, 8] {
            let expected = minimum_hops(&scoped, &admitted, Some(depth));
            for limit in [1, 100] {
                let result = cli.call(request(
                    "traverse",
                    json!({"ids":seeds,"depth":depth,"limit":limit}),
                ));
                assert_eq!(result["ok"], true);
                assert_eq!(result["rows"], rows(&expected[..expected.len().min(limit)]));
                assert_eq!(result["missing_ids"], json!(missing));
                assert_eq!(result["total_reachable"], expected.len());
                assert_eq!(result["truncated"], expected.len() > limit);
                assert_eq!(result["complete"], expected.len() <= limit);
            }
        }
    }
    let args = reach(&[1, 5, 6, 99], 2, 2);
    let result = cli.call(request("reach", args.clone()));
    assert_eq!(
        result["rows"],
        rows(&minimum_hops(&scoped, &[1, 5], Some(2))[..2])
    );
    assert_eq!(result["missing_ids"], json!([6, 99]));
    assert_eq!(result["truncated"], true);
    assert_eq!(result["complete"], false);
    let mut mcp = fixture.mcp();
    let list = mcp.rpc(2, "tools/list", json!({}));
    let tool = list["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "reach")
        .unwrap();
    let required: BTreeSet<_> = tool["inputSchema"]["properties"]["args"]["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        required,
        args.as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect()
    );
    for (n, (key, value, code)) in [
        ("version", json!("g1/2"), "unsupported"),
        ("direction", json!("in"), "unsupported"),
        ("node_type", json!("File"), "unsupported"),
        ("edge_type", json!("OTHER"), "unsupported"),
        ("anchors", json!([]), "invalid_input"),
        ("anchors", json!([1, 1]), "invalid_input"),
        ("max_depth", json!(-1), "invalid_input"),
        ("max_depth", json!(9), "invalid_input"),
        ("limit", json!(101), "invalid_input"),
        ("min_depth", json!(1), "invalid_input"),
        ("anchors", json!([true]), "invalid_input"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut invalid = args.clone();
        invalid[key] = value;
        let req = request("reach", invalid);
        assert_eq!(cli.call(req.clone())["error"]["code"], code);
        let reply = mcp.tool(n as u64 + 3, req);
        assert_eq!(reply["isError"], true);
        assert_eq!(reply["structuredContent"]["error"]["code"], code);
    }
    db.execute_batch("create table bad_nodes(id text primary key,tenant text,valid_from int,valid_to int,invalidated_at int)").unwrap();
    fixture.configure(|cfg| cfg["corpora"]["demo"]["documents"] = json!("bad_nodes"));
    assert_eq!(
        fixture.cli().call(request("reach", args.clone()))["error"]["code"],
        "schema_error"
    );
    fixture.configure(|cfg| {
        cfg["corpora"]["demo"]["documents"] = json!("documents");
        cfg["corpora"]["demo"]["edges"] = json!("documents");
    });
    assert_eq!(
        fixture.cli().call(request("reach", args.clone()))["error"]["code"],
        "schema_error"
    );
    fixture.configure(|cfg| {
        cfg["corpora"]["demo"]["edges"] = json!("admitted_edges");
        cfg["corpora"]["demo"]
            .as_object_mut()
            .unwrap()
            .shift_remove("graph");
    });
    let mut cli = fixture.cli();
    assert_eq!(
        cli.call(request("reach", args))["error"]["code"],
        "unsupported"
    );
    assert_eq!(
        cli.call(request("traverse", json!({"ids":[1]})))["ok"],
        true
    );
}
