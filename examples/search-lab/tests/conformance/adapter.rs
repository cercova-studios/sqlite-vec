use super::*;
use std::collections::{BTreeMap, BTreeSet};

fn oracle(fixture: &Fixture) -> (Value, Value, Value) {
    let db = fixture.db();
    // Exhaustive scalar L2 and independent window ranks avoid the adapter SQL.
    let search = db.prepare(
        "with eligible as materialized (
           select * from documents where tenant='ours' and invalidated_at is null
             and valid_from<=100 and (valid_to is null or valid_to>100)
         ), vector_raw as (
           select v.rowid id,vec_distance_l2(v.embedding,'[0,0]') distance
           from vectors v join eligible e on e.id=v.rowid order by distance,id limit 3
         ), v as (select *,row_number() over(order by distance,id) vr from vector_raw),
         keyword_raw as (
           select rowid id,rank bm25 from lexical where lexical match 'deploy'
             and rowid in (select id from eligible) order by rank,rowid limit 3
         ), f as (select *,row_number() over(order by bm25,id) kr from keyword_raw)
         select coalesce(v.id,f.id) id,vr,kr,distance,bm25,
           coalesce(1.0/(60+vr),0)+coalesce(1.0/(60+kr),0) score,e.source_id
         from v full join f on v.id=f.id join eligible e on e.id=coalesce(v.id,f.id)
         order by score desc,id limit 3"
    ).unwrap().query_map([], |r| Ok(json!({
        "id":r.get::<_,i64>(0)?, "vector_rank":r.get::<_,Option<i64>>(1)?,
        "keyword_rank":r.get::<_,Option<i64>>(2)?, "vector_distance":r.get::<_,Option<f64>>(3)?,
        "keyword_bm25":r.get::<_,Option<f64>>(4)?, "score":r.get::<_,f64>(5)?,
        "source_id":r.get::<_,String>(6)?
    }))).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
    let seeds: Vec<_> = search.iter().map(|r| r["id"].as_i64().unwrap()).collect();
    let graph = db
        .prepare(
            "with recursive walk(node,depth) as (
           select value,0 from json_each(?) union
           select e.dst,w.depth+1 from walk w join admitted_edges e on e.src=w.node where w.depth<2
         ) select node,min(depth) depth from walk group by node order by depth,node",
        )
        .unwrap()
        .query_map([json!(seeds).to_string()], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let mut native = BTreeMap::<i64, i64>::new();
    let mut bfs = db
        .prepare("select node,depth from graph_bfs('admitted_edges','src','dst',?,2)")
        .unwrap();
    for seed in seeds {
        for row in bfs
            .query_map([seed], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .unwrap()
        {
            let (id, depth) = row.unwrap();
            native
                .entry(id)
                .and_modify(|prev| *prev = (*prev).min(depth))
                .or_insert(depth);
        }
    }
    assert_eq!(native, graph.iter().copied().collect());
    let evidence: Vec<_> = graph.iter().map(|(id,_)| db.query_row(
        "select document_id,body,source_id,start_ms,end_ms from documents where id=?", [id], |r| Ok(json!({
            "id":id,"document_id":r.get::<_,String>(0)?,"body":r.get::<_,String>(1)?,
            "source_id":r.get::<_,String>(2)?,"start_ms":r.get::<_,i64>(3)?,"end_ms":r.get::<_,i64>(4)?
        }))).unwrap()).collect();
    let graph: Vec<_> = graph
        .into_iter()
        .map(|(id, depth)| json!({"id":id,"depth":depth}))
        .collect();
    (json!(search), json!(graph), json!(evidence))
}

fn ids(result: &Value) -> Vec<Value> {
    result["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].clone())
        .collect()
}

#[test]
fn cli_and_mcp_journeys_match_independent_sql() {
    let fixture = Fixture::new();
    let (search, graph, evidence) = oracle(&fixture);
    let records = [
        request("describe", json!({})),
        request(
            "search",
            json!({"text":"deploy","vector":[0,0],"candidates":3,"limit":3}),
        ),
        request(
            "traverse",
            json!({"ids":ids(&json!({"rows":search})),"depth":2}),
        ),
        request("fetch", json!({"ids":ids(&json!({"rows":graph}))})),
    ];
    let output = batch(command(&fixture.config, "cli"), super::records(&records));
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{output:?}"
    );
    let reference = replies(&output);
    assert_eq!(reference.len(), 4);
    assert_eq!(reference[0]["dimensions"], 2);
    assert_eq!(reference[0]["approximation"], false);
    assert_eq!(reference[0]["cancellation"], false);
    assert_eq!(reference[1]["rows"], search);
    assert_eq!(reference[2]["rows"], graph);
    assert_eq!(reference[3]["rows"], evidence);
    assert_eq!(reference[3]["missing_ids"], json!([]));
    let mut cli = fixture.cli();
    let mut mcp = fixture.mcp();
    let list = mcp.rpc(2, "tools/list", json!({}));
    let tools = list["tools"].as_array().unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "describe", "search", "traverse", "fetch", "reach", "witness", "query"
        ]
    );
    assert!(
        tools
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == true)
    );
    for (idx, (record, want)) in records.iter().zip(reference).enumerate() {
        let reply = cli.call(record.clone());
        assert_eq!(clean(reply), clean(want.clone()));
        let reply = mcp.tool(idx as u64 + 3, record.clone());
        assert_ne!(reply["isError"], true);
        assert_eq!(clean(reply["structuredContent"].clone()), clean(want));
    }
    assert_eq!(
        mcp.tool(7, records[0].clone())["structuredContent"]["ok"],
        true
    );
}

#[test]
fn invalid_requests_and_transport_limits_recover() {
    let fixture = Fixture::new();
    fixture
        .db()
        .execute(
            "update documents set body=? where id=1",
            ["x".repeat(270_000)],
        )
        .unwrap();
    let mut cli = fixture.cli();
    let mut mcp = fixture.mcp();
    let bad = [
        request("bogus", json!({})),
        request("search", json!({"text":"deploy","vector":[0]})),
        request(
            "search",
            json!({"text":"deploy","vector":[0,0],"candidates":4097}),
        ),
        request("fetch", json!({"ids":[]})),
        request("fetch", json!({"ids":[true]})),
        request("fetch", json!({"ids":[1,1]})),
        request("fetch", json!({"ids":(0..65).collect::<Vec<_>>()})),
        request("traverse", json!({"ids":[1],"depth":9})),
        request("search", json!({"mode":"lexical","text":"\""})),
        request(
            "search",
            json!({"text":"deploy","vector":[0,0],"tenant":"other"}),
        ),
        json!({"op":"describe","corpus":"absent"}),
        json!({"op":"fetch","corpus":"demo","args":[],"extra":1}),
        request("fetch", json!({"ids":[1]})),
        request("search", json!({"text":"x".repeat(65_536),"vector":[0,0]})),
    ];
    for (n, record) in bad.into_iter().enumerate() {
        let expected = cli.call(record.clone());
        assert_eq!(expected["ok"], false, "{record}");
        let reply = mcp.tool(n as u64 + 2, record);
        assert_eq!(reply["isError"], true);
        if n >= 12 {
            assert_eq!(
                reply["structuredContent"]["error"]["code"],
                expected["error"]["code"]
            );
            assert_eq!(
                expected["error"]["code"],
                ["output_limit", "input_limit"][n - 12]
            );
        } else {
            assert_eq!(reply["structuredContent"], expected);
        }
    }
    for vector in [
        json!([true, 0]),
        json!([1e11, 0]),
        json!(["1", 0]),
        json!([]),
        json!([0, 0, 0]),
    ] {
        assert_eq!(
            cli.call(request("search", json!({"mode":"dense","vector":vector})))["error"]["code"],
            "invalid_vector"
        );
    }
    for value in [
        Value::Null,
        json!([]),
        json!("text"),
        json!({"op":[]}),
        json!({"op":"describe","corpus":[]}),
    ] {
        assert_eq!(cli.call(value)["ok"], false);
    }
    let mut bytes = b"not json\n".to_vec();
    bytes.extend(std::iter::repeat_n(b'x', 65_556));
    write!(bytes, "\n{}", request("describe", json!({}))).unwrap();
    let output = batch(command(&fixture.config, "cli"), bytes);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty());
    let results = replies(&output);
    assert_eq!(results[0]["error"]["code"], "invalid_json");
    assert_eq!(results[1]["error"]["code"], "input_limit");
    assert_eq!(results[2]["ok"], true);
}

#[test]
fn scope_paging_ties_and_stored_embeddings() {
    let fixture = Fixture::new();
    let mut cli = fixture.cli();
    let fetched = cli.call(request("fetch", json!({"ids":[1,6,7,8,9,999]})));
    assert_eq!(json!(ids(&fetched)), json!([1]));
    assert_eq!(fetched["missing_ids"], json!([6, 7, 8, 9, 999]));
    let full = cli.call(request(
        "search",
        json!({"text":"deploy","vector":[0,0],"candidates":10}),
    ));
    assert_eq!(
        ids(&full)
            .iter()
            .map(|id| id.as_i64().unwrap())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([1, 2, 3, 4, 5, 10])
    );
    let tie = cli.call(request(
        "search",
        json!({"mode":"dense","vector":[0,0],"candidates":3}),
    ));
    assert_eq!(json!(ids(&tie)), json!([1, 2, 3]));
    assert_eq!(
        json!(
            tie["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| &row["vector_rank"])
                .collect::<Vec<_>>()
        ),
        json!([1, 2, 3])
    );
    let limited = cli.call(request(
        "search",
        json!({"text":"deploy","vector":[0,0],"limit":1}),
    ));
    assert_eq!(limited["returned"], 1);
    assert_eq!(limited["truncated"], true);
    let empty = cli.call(request(
        "search",
        json!({"mode":"lexical","text":"absentword"}),
    ));
    assert_eq!(empty["rows"], json!([]));
    let single = cli.call(request(
        "search",
        json!({"text":"absentword","vector":[0,0]}),
    ));
    assert_eq!(single["branches"]["keyword"]["returned"], 0);
    assert!(
        single["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["keyword_rank"].is_null())
    );
    let graph = cli.call(request("traverse", json!({"ids":[1,5,6,999],"depth":0})));
    assert_eq!(
        graph["rows"],
        json!([{"id":1,"depth":0},{"id":5,"depth":0}])
    );
    assert_eq!(graph["missing_ids"], json!([6, 999]));
    assert_eq!(
        cli.call(request("traverse", json!({"ids":[1],"depth":8,"limit":1})))["truncated"],
        true
    );
    let supplied = cli.call(request("search", json!({"mode":"dense","vector":[1,0]})));
    let stored = cli.call(request("search", json!({"mode":"dense","embedding_id":1})));
    assert_eq!(stored["rows"], supplied["rows"]);
    assert_eq!(
        cli.call(request("search", json!({"mode":"dense","embedding_id":6})))["error"]["code"],
        "missing_embedding"
    );
    fixture.configure(|cfg| cfg["corpora"]["demo"]["tenant"] = json!("no-records"));
    let mut cli = fixture.cli();
    for (mode, mut args) in [
        ("dense", json!({"vector":[0,0]})),
        ("hybrid", json!({"text":"deploy","vector":[0,0]})),
        ("lexical", json!({"text":"deploy"})),
    ] {
        args["mode"] = json!(mode);
        let out = cli.call(request("search", args));
        assert_eq!(out["ok"], true);
        assert_eq!(out["rows"], json!([]));
    }
}

#[test]
fn workload_admission_and_later_commits() {
    let fixture = Fixture::new();
    let mut cli = fixture.cli();
    let db = fixture.db();
    let traverse = request("traverse", json!({"ids":[1]}));
    assert!(!ids(&cli.call(traverse.clone())).contains(&json!(5)));
    db.execute_batch("insert into edges values (1,5)").unwrap();
    assert!(ids(&cli.call(traverse.clone())).contains(&json!(5)));
    fixture.configure(|cfg| cfg["corpora"]["demo"]["edges"] = json!("edges"));
    assert_eq!(
        fixture.cli().call(traverse.clone())["error"]["code"],
        "graph_scope"
    );
    fixture.configure(|cfg| cfg["corpora"]["demo"]["edges"] = json!("admitted_edges"));
    db.execute_batch(
        "with recursive n(i) as (values(1) union all select i+1 from n where i<20001)
        insert into edges select 1,2 from n",
    )
    .unwrap();
    assert_eq!(
        fixture.cli().call(traverse)["error"]["code"],
        "workload_limit"
    );
    db.execute_batch(
        "with recursive n(i) as (values(100) union all select i+1 from n where i<10100)
        insert into documents(id) select i from n",
    )
    .unwrap();
    assert_eq!(
        cli.call(request("describe", json!({})))["error"]["code"],
        "workload_limit"
    );
    db.execute_batch("drop table documents").unwrap();
    assert_eq!(
        cli.call(request("describe", json!({})))["error"]["code"],
        "database_error"
    );
}

#[test]
fn startup_errors_and_flags() {
    let fixture = Fixture::new();
    for flags in [
        vec![
            "cli".into(),
            "--config".into(),
            fixture.config.display().to_string(),
        ],
        vec![
            format!("--config={}", fixture.config.display()),
            "cli".into(),
        ],
    ] {
        let mut cmd = Command::new(BINARY);
        cmd.args(flags).env("PATH", "/nonexistent");
        let out = batch(cmd, request("describe", json!({})).to_string().into_bytes());
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
        assert_eq!(replies(&out)[0]["ok"], true);
    }
    let help = Command::new(BINARY).arg("--help").output().unwrap();
    assert!(help.status.success() && help.stderr.is_empty());
    assert!(String::from_utf8(help.stdout).unwrap().contains("--config"));
    fixture.configure(|cfg| cfg["database"] = json!("absent.db"));
    let out = command(&fixture.config, "mcp").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"]["code"],
        "startup_error"
    );
    assert!(!fixture.directory.path().join("absent.db").exists());
}

fn witness_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture
        .db()
        .execute_batch(
            "create table evidence_edges(id integer primary key,src,dst);
         insert into evidence_edges values (101,1,2),(102,2,4),(103,1,3),(104,3,4),(105,1,2)",
        )
        .unwrap();
    fixture.configure(|cfg| {
        cfg["corpora"]["demo"]["edges"] = json!("evidence_edges");
        cfg["corpora"]["demo"]["graph"]["edge_id"] = json!("id");
    });
    fixture
}

fn witness(changes: Value) -> Value {
    let mut args = json!({"version":"g2/1","node_type":"Function","edge_type":"CALLS",
        "direction":"out","source":1,"target":4,"work":100_000,"bytes":65_536});
    for (key, value) in changes.as_object().unwrap() {
        args[key] = value.clone();
    }
    request("witness", args)
}

#[test]
fn witness_cli_failures_recovery_and_mcp_parity() {
    let fixture = witness_fixture();
    let mut cli = fixture.cli();
    let result = cli.call(witness(json!({})));
    assert!(
        [
            json!([[1, null], [2, 101], [4, 102]]),
            json!([[1, null], [3, 103], [4, 104]])
        ]
        .contains(&result["path"])
    );
    for (change, code) in [
        (json!({"work":1}), "work_limit"),
        (json!({"bytes":128}), "memory_limit"),
    ] {
        assert_eq!(cli.call(witness(change))["error"]["code"], code);
    }
    assert_eq!(cli.call(witness(json!({})))["ok"], true);
    assert_eq!(
        cli.call(witness(json!({"source":6})))["missing_ids"],
        json!([6])
    );
    assert_eq!(
        cli.call(witness(json!({"target":1})))["path"],
        json!([[1, null]])
    );
    assert_eq!(cli.call(request("fetch", json!({"ids":[1]})))["ok"], true);
    assert_eq!(
        fixture.mcp().tool(2, witness(json!({})))["structuredContent"]["path"],
        result["path"]
    );
}

#[test]
fn witness_mapping_rejections_preserve_connection() {
    for (mutation, code) in [
        ("missing", "schema_error"),
        ("duplicate", "database_error"),
        ("null", "database_error"),
        ("type", "unsupported"),
    ] {
        let fixture = witness_fixture();
        let change = match mutation {
            "missing" => {
                fixture
                    .configure(|cfg| cfg["corpora"]["demo"]["graph"]["edge_id"] = json!("missing"));
                json!({})
            }
            "type" => json!({"node_type":"File"}),
            _ => {
                let sql = if mutation == "duplicate" {
                    "create view bad_ids as select * from evidence_edges union all select * from evidence_edges"
                } else {
                    "create view bad_ids as select NULL as id,src,dst from evidence_edges"
                };
                fixture.db().execute_batch(sql).unwrap();
                fixture.configure(|cfg| cfg["corpora"]["demo"]["edges"] = json!("bad_ids"));
                json!({})
            }
        };
        let mut cli = fixture.cli();
        assert_eq!(cli.call(witness(change))["error"]["code"], code);
        assert_eq!(cli.call(request("fetch", json!({"ids":[1]})))["ok"], true);
    }
}

fn colliding_ids(count: u64) -> impl Iterator<Item = i64> {
    // Invert the native SplitMix64 hash so each ID hashes to the same low bits.
    (0..count).map(|i| {
        let mut x = i << 32;
        x ^= (x >> 31) ^ (x >> 62);
        x = x.wrapping_mul(0x319642b2d24d8ec3);
        x ^= (x >> 27) ^ (x >> 54);
        x = x.wrapping_mul(0x96de1b173f119089);
        x ^= (x >> 30) ^ (x >> 60);
        x.wrapping_sub(0x9e3779b97f4a7c15) as i64
    })
}

#[test]
fn witness_mcp_cancellation_leaves_session_reusable() {
    let fixture = witness_fixture();
    let mut db = fixture.db();
    let tx = db.transaction().unwrap();
    tx.execute_batch("delete from evidence_edges").unwrap();
    {
        let mut insert = tx
            .prepare("insert into evidence_edges values (?,1,2)")
            .unwrap();
        for id in colliding_ids(19_999) {
            insert.execute([id]).unwrap();
        }
    }
    tx.commit().unwrap();
    let send_tool = |mcp: &mut Process, id, name, args| {
        mcp.send(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                         "params":{"name":name,"arguments":{"corpus":"demo","args":args}}}));
    };
    for cancel_queued in [false, true] {
        let mut mcp = fixture.mcp();
        send_tool(
            &mut mcp,
            2,
            "witness",
            witness(json!({"work":1_000_000_000,"bytes":4*1024*1024}))["args"].clone(),
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
        let cancel_id = if cancel_queued {
            send_tool(&mut mcp, 3, "fetch", json!({"ids":[1]}));
            std::thread::sleep(std::time::Duration::from_millis(10));
            3
        } else {
            2
        };
        mcp.send(&json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":cancel_id}}));
        mcp.send(&json!({"jsonrpc":"2.0","id":4,"method":"tools/list","params":{}}));
        let mut discovered = false;
        let mut witness_complete = false;
        while !discovered || (cancel_queued && !witness_complete) {
            let reply = mcp.read();
            match reply["id"].as_u64() {
                Some(2) if cancel_queued => {
                    assert_eq!(reply["result"]["structuredContent"]["ok"], true, "{reply}");
                    witness_complete = true;
                }
                Some(id) if id == cancel_id => {
                    assert_ne!(
                        reply["result"]["structuredContent"]["ok"], true,
                        "cancelled call completed: {reply}"
                    );
                }
                Some(4) => {
                    assert!(
                        reply["result"]["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|t| t["name"] == "witness")
                    );
                    discovered = true;
                }
                id => panic!("unexpected response id {id:?}: {reply}"),
            }
        }
        send_tool(&mut mcp, 5, "fetch", json!({"ids":[1]}));
        loop {
            let reply = mcp.read();
            if reply["id"] == 5 {
                assert_eq!(
                    reply["result"]["structuredContent"]["rows"][0]["id"], 1,
                    "{reply}"
                );
                break;
            }
            assert_eq!(reply["id"], cancel_id);
            assert_ne!(reply["result"]["structuredContent"]["ok"], true);
        }
    }
}

#[test]
fn exact_flat_requires_host_opt_in_and_preserves_branch_order() {
    let fixture = Fixture::new();
    fixture.configure(|config| config["exact_flat"] = json!(true));
    let db = fixture.db();
    let available: bool = db
        .query_row(
            "select exists(select 1 from pragma_table_xinfo('vectors') where name='exact_k')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let search = request(
        "search",
        json!({"mode":"dense","vector":[0,0],"candidates":1}),
    );
    if !available {
        let result = batch(command(&fixture.config, "cli"), super::records(&[search]));
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr)
                .contains("explicit exact flat support required")
        );
        return;
    }
    // Both distances display as 1. Only row 2 has exact squared distance 1.
    db.execute_batch(
        "update vectors set embedding='[3,0]';
                      update vectors set embedding='[1,0.000000001]' where rowid=1;
                      update vectors set embedding='[1,0]' where rowid=2;",
    )
    .unwrap();
    let mut cli = fixture.cli();
    let mut mcp = fixture.mcp();
    let reply = cli.call(search.clone());
    assert_eq!(reply["dense_strategy"], "exact_flat_l2");
    assert_eq!(reply["rows"][0]["id"], 2);
    assert_eq!(reply["rows"][0]["vector_rank"], 1);
    let other = mcp.tool(3, search.clone());
    assert_eq!(clean(other["structuredContent"].clone()), clean(reply));
    // Maintenance can advance schema_version without changing the vector table.
    for maintenance in ["vacuum", "analyze"] {
        db.execute_batch(maintenance).unwrap();
        assert_eq!(cli.call(search.clone())["error"]["code"], "configuration");
        cli = fixture.cli();
        assert_eq!(cli.call(search.clone())["rows"][0]["id"], 2);
    }
    db.execute_batch("create table changed(x)").unwrap();
    assert_eq!(cli.call(search)["error"]["code"], "configuration");
}
