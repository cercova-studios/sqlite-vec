use super::*;
use rusqlite::params;
use sha2::{Digest, Sha256};

pub(super) const QUERY: &str = "native build command needle";
pub(super) const OLD: &str = "needle make loadable";
pub(super) const APPROVED: &str = "needle just loadable";

struct Source<'a> {
    path: &'a str,
    revision: &'a str,
    text: String,
}

impl Source<'_> {
    fn anchor(&self, quote: &str) -> Value {
        let start = self.text.find(quote).unwrap();
        json!({"repository":"fixture","path":self.path,"revision":self.revision,
              "file_sha256":format!("{:x}",Sha256::digest(self.text.as_bytes())),
              "byte_start":start,"byte_end":start+quote.len()})
    }
}

pub(super) struct RevisionIndex {
    pub(super) fixture: Fixture,
    files: Vec<Source<'static>>,
}

impl RevisionIndex {
    pub(super) fn new() -> Self {
        let fixture = Fixture::new();
        fixture.configure(|cfg| {
            cfg["corpora"]["demo"]["source_spans"] = json!({"repository":"fixture","files":"source_files"});
            cfg["corpora"]["demo"]["revision_repair"] = json!({"edge_corpus":"relations","claims":"claims.json","tokenizer":"tokenizer.json"});
            cfg["corpora"]["relations"] = json!({"documents":"relation_docs","vectors":"relation_vectors",
                "fts":"relation_fts","edges":"relation_links","dimensions":2,"tenant":"ours","as_of":100});
        });
        fs::write(fixture.directory.path().join("tokenizer.json"),json!({
          "version":"1.0","truncation":{"direction":"Right","max_length":1,"strategy":"LongestFirst","stride":0},
          "padding":null,"added_tokens":[],"normalizer":null,"pre_tokenizer":{"type":"WhitespaceSplit"},
          "post_processor":null,"decoder":null,"model":{"type":"WordLevel","vocab":{"[UNK]":0},"unk_token":"[UNK]"}
        }).to_string()).unwrap();
        let mut db = fixture.db();
        let tx = db.transaction().unwrap();
        super::source_spans::source_columns(&tx);
        tx.execute_batch(
            "delete from documents;delete from vectors;delete from lexical;
             create table relation_docs as select * from documents where 0;
             create virtual table relation_vectors using vec0(embedding float[2]);
             create virtual table relation_fts using fts5(body);
             create table relation_links(id integer primary key,src integer,dst integer);",
        )
        .unwrap();
        let files = vec![
            Source {
                path: "build.md",
                revision: "old",
                text: format!("before\n{OLD}\n"),
            },
            Source {
                path: "build.md",
                revision: "new",
                text: format!("prefix\n{APPROVED}\n"),
            },
            Source {
                path: "other.md",
                revision: "old",
                text: format!("before\n{OLD}\n"),
            },
            Source {
                path: "support3.md",
                revision: "old",
                text: "support three context".into(),
            },
            Source {
                path: "support4.md",
                revision: "old",
                text: "support four context".into(),
            },
        ];
        for (file_id, file) in (1_i64..).zip(&files) {
            tx.execute(
                "insert into source_files values (?,?,?,?)",
                params![file_id, file.path, file.revision, file.text.as_bytes()],
            )
            .unwrap();
        }
        for (id, file_id, start, end, x) in [
            (1, 1, 7, 7 + OLD.len(), 0),
            (2, 3, 7, 7 + OLD.len(), 1),
            (3, 4, 0, files[3].text.len(), 2),
            (4, 5, 0, files[4].text.len(), 3),
            (8, 1, 0, files[0].text.len(), 40),
            (9, 2, 0, files[1].text.len(), 50),
        ] {
            let body = &files[file_id - 1].text[start..end];
            tx.execute(
                "insert into documents values (?,?,'ours',0,null,null,?,?,0,0,?,?,?)",
                params![
                    id,
                    format!("doc:{id}"),
                    format!("text:{id}"),
                    body,
                    file_id as i64,
                    start as i64,
                    end as i64
                ],
            )
            .unwrap();
            tx.execute(
                "insert into vectors(rowid,embedding) values (?,?)",
                params![id, json!([x, 0]).to_string()],
            )
            .unwrap();
            tx.execute(
                "insert into lexical(rowid,body) values (?,?)",
                params![id, body],
            )
            .unwrap();
        }
        for (id, (src, dst), x) in [
            (101, (8, 9), 0),
            (102, (3, 4), 1),
            (103, (3, 4), 2),
            (104, (3, 4), 3),
            (105, (3, 4), 4),
            (106, (8, 9), 5),
        ] {
            tx.execute("insert into relation_docs(id,tenant,valid_from,body,source_id) values (?,'ours',0,?,?)",
                params![id,QUERY,format!("edge:{id}")]).unwrap();
            tx.execute(
                "insert into relation_vectors(rowid,embedding) values (?,?)",
                params![id, json!([x, 0]).to_string()],
            )
            .unwrap();
            tx.execute(
                "insert into relation_fts(rowid,body) values (?,?)",
                params![id, QUERY],
            )
            .unwrap();
            tx.execute(
                "insert into relation_links values (?,?,?)",
                params![id, src, dst],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let index = Self { fixture, files };
        index.save_claims(&json!([
            {"edge_id":101,"claim_id":"wrong:subject","subject":"Unrelated deployment setting","subject_aliases":["deploy target"],
                "old":index.files[0].anchor(OLD),"approved":index.files[1].anchor(APPROVED)},
            {"edge_id":106,"claim_id":"build:loadable","subject":"Native build command","subject_aliases":["loadable build step"],
                "old":index.files[0].anchor(OLD),"approved":index.files[1].anchor(APPROVED)}
        ]));
        index
    }

    fn claims_path(&self) -> PathBuf {
        self.fixture.directory.path().join("claims.json")
    }

    fn claims(&self) -> Value {
        serde_json::from_slice(&fs::read(self.claims_path()).unwrap()).unwrap()
    }

    fn save_claims(&self, claims: &Value) {
        fs::write(self.claims_path(), claims.to_string()).unwrap();
    }

    fn update_approval(
        &self,
        prefix_len: usize,
        text: String,
        quote: &str,
        signature: Option<&Value>,
    ) -> Value {
        let source = Source {
            path: "build.md",
            revision: "new",
            text,
        };
        let db = self.fixture.db();
        db.execute(
            "update source_files set content=? where id=2",
            [source.text.as_bytes()],
        )
        .unwrap();
        db.execute(
            "update documents set body=?,byte_start=?,byte_end=? where id=9",
            params![
                &source.text[prefix_len..],
                prefix_len as i64,
                source.text.len() as i64
            ],
        )
        .unwrap();
        let mut claims = self.claims();
        let anchor = source.anchor(quote);
        for claim in claims.as_array_mut().unwrap() {
            claim["approved"] = anchor.clone();
            if let Some(range) = signature {
                claim["approved_signature"] = range.clone();
            }
        }
        self.save_claims(&claims);
        anchor
    }
}

fn repair(intent: &str, changes: Value) -> Value {
    let mut args =
        json!({"text":QUERY,"vector":[0,0],"preset":"revision_repair","revision_intent":intent});
    for (key, value) in changes.as_object().unwrap() {
        args[key] = value.clone();
    }
    request("search", args)
}

fn repair_ok(cli: &mut Process, intent: &str, changes: Value) -> Value {
    let response = cli.call(repair(intent, changes));
    assert_eq!(response["ok"], true, "{response}");
    response
}

fn ids(result: &Value) -> Value {
    json!(
        result["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| &row["id"])
            .collect::<Vec<_>>()
    )
}

fn assert_tokens(result: &Value) {
    let text = result["packet"].as_str().unwrap();
    let count = text.split_whitespace().count();
    assert_eq!(result["packet_tokens"], count);
    assert!(count <= 128);
}

#[test]
fn revision_arguments_and_mcp_presets_preserve_the_contract() {
    let index = RevisionIndex::new();
    let mut cli = index.fixture.cli();
    let mut missing = repair("current", json!({}));
    missing["args"]
        .as_object_mut()
        .unwrap()
        .shift_remove("revision_intent");
    for invalid in [
        missing,
        repair("latest", json!({})),
        repair("current", json!({"evictable_span_ids":[4]})),
        repair("compare", json!({"evictable_span_ids":[4,4]})),
        repair("compare", json!({"evictable_span_ids":[1,2,3,4,5]})),
        request(
            "search",
            json!({"text":QUERY,"vector":[0,0],"revision_intent":"current"}),
        ),
        repair("current", json!({"enrich_signature":"yes"})),
        request(
            "search",
            json!({"text":QUERY,"vector":[0,0],"enrich_signature":true}),
        ),
    ] {
        assert_eq!(cli.call(invalid)["error"]["code"], "invalid_input");
    }
    let mut mcp = index.fixture.mcp();
    let tools = mcp.rpc(2, "tools/list", json!({}));
    let search = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "search")
        .unwrap();
    let props = &search["inputSchema"]["properties"]["args"]["properties"];
    assert!(
        props["preset"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("revision_repair"))
    );
    assert_eq!(
        props["revision_intent"]["enum"],
        json!(["current", "compare"])
    );
    assert!(props.get("evictable_span_ids").is_some());
    assert_eq!(props["enrich_signature"]["type"], "boolean");
    for (n, record) in [
        repair("current", json!({})),
        repair("compare", json!({"evictable_span_ids":[4]})),
    ]
    .into_iter()
    .enumerate()
    {
        let actual = mcp.tool(n as u64 + 3, record.clone());
        assert_ne!(actual["isError"], true);
        assert_eq!(
            clean(actual["structuredContent"].clone()),
            clean(cli.call(record))
        );
    }
}

#[test]
fn verified_rank_six_claim_replaces_only_anchored_evidence_and_fails_closed() {
    let index = RevisionIndex::new();
    let mut cli = index.fixture.cli();
    assert!(
        cli.call(request("describe", json!({})))["search_presets"]
            .as_array()
            .unwrap()
            .contains(&json!("revision_repair"))
    );
    assert!(
        cli.call(request("search", json!({"text":QUERY,"vector":[0,0]})))
            .get("packet")
            .is_none()
    );
    let result = repair_ok(&mut cli, "current", json!({}));
    assert_eq!(result["candidate_ids"], json!([1, 2, 3, 4]));
    assert_eq!(
        result["edge_hit_ids"],
        json!([101, 102, 103, 104, 105, 106])
    );
    let status = &result["revision_repair"];
    for (key, want) in [
        ("intent", json!("current")),
        ("action", json!("replaced")),
        ("approved_form", json!("full")),
        ("claim_id", json!("build:loadable")),
        ("supplemental_fetch", json!(true)),
    ] {
        assert_eq!(status[key], want);
    }
    assert!(status["bytes_hashed"].as_u64().unwrap() > 0);
    assert!(status["packet_encodes"].as_u64().unwrap() >= 1);
    assert_eq!(ids(&result), json!([9, 2, 3, 4]));
    assert!(result["rows"][0].get("excerpt").is_none());
    let packet = result["packet"].as_str().unwrap();
    assert!(packet.contains(APPROVED));
    assert_eq!(packet.matches(OLD).count(), 1);
    assert_tokens(&result);
    let fetched = cli.call(request(
        "fetch",
        json!({"spans":[result["rows"][0]["span"]]}),
    ));
    assert_eq!(fetched["rows"][0]["body"], index.files[1].text);
    let alias = repair_ok(
        &mut cli,
        "current",
        json!({"text":"loadable build step needle"}),
    );
    assert_eq!(alias["revision_repair"]["action"], "replaced");
    let noop = repair_ok(&mut cli, "current", json!({"text":"unrelated query"}));
    assert_eq!(noop["revision_repair"]["action"], "unchanged");
    assert_eq!(noop["revision_repair"]["supplemental_fetch"], false);
    assert_eq!(ids(&noop), json!([1, 2, 3, 4]));
    assert_eq!(
        noop["packet"],
        format!(
            "[text:1] {OLD}\n\n[text:2] {OLD}\n\n[text:3] support three context\n\n[text:4] support four context"
        )
    );
    let db = index.fixture.db();
    for sql in [
        "update documents set tenant='other' where id=9",
        "update documents set tenant='ours' where id=9;
         update source_files set content=cast(content || 'footer' as blob) where id=2",
    ] {
        db.execute_batch(sql).unwrap();
        let stale = cli.call(repair("current", json!({})));
        assert_eq!(stale["error"]["code"], "stale_span");
        assert!(stale.get("packet").is_none());
    }
}

#[test]
fn repair_falls_back_to_excerpt_then_drops_old_on_overflow() {
    let index = RevisionIndex::new();
    let anchor = index.update_approval(
        0,
        format!("prefix {}\n{APPROVED}\n", "pad ".repeat(125)),
        APPROVED,
        None,
    );
    let result = repair_ok(&mut index.fixture.cli(), "current", json!({}));
    assert_eq!(result["revision_repair"]["action"], "replaced");
    assert_eq!(result["revision_repair"]["approved_form"], "excerpt");
    assert_eq!(ids(&result), json!([9, 2, 3, 4]));
    assert_eq!(
        result["rows"][0]["excerpt"],
        json!({"byte_start":anchor["byte_start"],"byte_end":anchor["byte_end"]})
    );
    assert!(result["packet"].as_str().unwrap().contains(APPROVED));
    assert_tokens(&result);
    let huge = format!("{APPROVED}{}", " word".repeat(128));
    index.update_approval(0, format!("prefix\n{huge}\n"), &huge, None);
    let dropped = repair_ok(&mut index.fixture.cli(), "current", json!({}));
    assert_eq!(dropped["revision_repair"]["action"], "dropped_old");
    assert_eq!(
        dropped["revision_repair"]["budget_outcome"],
        "approved_overflow"
    );
    assert_eq!(ids(&dropped), json!([2, 3, 4]));
    assert_eq!(dropped["truncated"], true);
}

#[test]
fn duplicates_collapse_and_already_packed_approvals_leave_packet_intact() {
    let index = RevisionIndex::new();
    let db = index.fixture.db();
    let duplicate = format!("before\n{OLD}");
    db.execute(
        "update documents set file_id=1,body=?,byte_start=0,byte_end=? where id=3",
        params![duplicate, duplicate.len() as i64],
    )
    .unwrap();
    let mut cli = index.fixture.cli();
    let repaired = repair_ok(&mut cli, "current", json!({}));
    assert_eq!(repaired["revision_repair"]["action"], "replaced");
    assert_eq!(ids(&repaired), json!([9, 2, 4]));
    db.execute_batch(
        "update vectors set embedding='[2,0]' where rowid=9;
        update vectors set embedding='[50,0]' where rowid=3",
    )
    .unwrap();
    let noop = repair_ok(&mut cli, "current", json!({}));
    assert_eq!(noop["revision_repair"]["action"], "unchanged");
    assert_eq!(noop["revision_repair"]["supplemental_fetch"], false);
    let ids = ids(&noop);
    assert!(ids.as_array().unwrap().contains(&json!(1)));
    assert!(ids.as_array().unwrap().contains(&json!(9)));
}

#[test]
fn compare_eviction_is_caller_controlled_and_can_fetch_either_counterpart() {
    let index = RevisionIndex::new();
    let mut cli = index.fixture.cli();
    let incomplete = repair_ok(&mut cli, "compare", json!({}));
    assert_eq!(
        incomplete["revision_repair"]["action"],
        "comparison_incomplete"
    );
    assert_eq!(
        incomplete["revision_repair"]["budget_outcome"],
        "comparison_incomplete"
    );
    assert_eq!(incomplete["revision_repair"]["evicted_span_ids"], json!([]));
    assert_eq!(ids(&incomplete), json!([1, 2, 3, 4]));
    assert_eq!(incomplete["truncated"], true);
    let pair = repair_ok(
        &mut cli,
        "compare",
        json!({"evictable_span_ids":[999,1,2,4]}),
    );
    assert_eq!(pair["revision_repair"]["action"], "paired");
    assert_eq!(pair["revision_repair"]["evicted_span_ids"], json!([4]));
    assert_eq!(ids(&pair), json!([1, 9, 2, 3]));
    assert_tokens(&pair);

    let db = index.fixture.db();
    db.execute_batch(
        "update vectors set embedding='[2,0]' where rowid=9;
        update vectors set embedding='[50,0]' where rowid=3",
    )
    .unwrap();
    let both = repair_ok(&mut cli, "compare", json!({}));
    assert_eq!(both["revision_repair"]["action"], "unchanged");
    assert_eq!(both["revision_repair"]["claim_id"], "build:loadable");
    assert_eq!(both["revision_repair"]["supplemental_fetch"], false);
    db.execute_batch(
        "update vectors set embedding='[0,0]' where rowid=9;
        update vectors set embedding='[2,0]' where rowid=3;
        update vectors set embedding='[50,0]' where rowid=1",
    )
    .unwrap();
    let reverse = repair_ok(&mut cli, "compare", json!({"evictable_span_ids":[4]}));
    assert_eq!(reverse["revision_repair"]["action"], "paired");
    assert_eq!(reverse["revision_repair"]["supplemental_fetch"], true);
    assert_eq!(reverse["revision_repair"]["evicted_span_ids"], json!([4]));
    assert_eq!(ids(&reverse), json!([8, 9, 2, 3]));
}

#[test]
fn distinct_qualifying_claims_leave_the_packet_ambiguous() {
    let index = RevisionIndex::new();
    index
        .fixture
        .db()
        .execute_batch("update relation_links set src=2,dst=9 where id=105")
        .unwrap();
    let mut claims = index.claims();
    claims.as_array_mut().unwrap().push(
        json!({"edge_id":105,"claim_id":"other:loadable","subject":"Native build command",
        "old":index.files[2].anchor(OLD),"approved":index.files[1].anchor(APPROVED)}),
    );
    index.save_claims(&claims);
    let result = repair_ok(&mut index.fixture.cli(), "current", json!({}));
    assert_eq!(result["revision_repair"]["action"], "ambiguous");
    assert_eq!(result["revision_repair"]["supplemental_fetch"], false);
    assert_eq!(ids(&result), json!([1, 2, 3, 4]));
}

#[test]
fn signature_is_additive_within_the_packet_budget_and_never_duplicated() {
    for (intent, overflows) in [("current", false), ("current", true), ("compare", false)] {
        let index = RevisionIndex::new();
        let mut args = if intent == "compare" {
            json!({"evictable_span_ids":[4]})
        } else {
            json!({})
        };
        let control = repair_ok(&mut index.fixture.cli(), intent, args.clone());
        args["enrich_signature"] = json!(true);
        let no_anchor = repair_ok(&mut index.fixture.cli(), intent, args.clone());
        assert_eq!(control["packet"], no_anchor["packet"]);
        let words =
            128 - control["packet_tokens"].as_u64().unwrap() as usize + usize::from(overflows);
        let signature = format!("def loadable({}):", " a".repeat(words - 2));
        let prefix = format!("{signature}\n");
        let file = format!("{prefix}{}", index.files[1].text);
        let range = json!({"byte_start":0,"byte_end":signature.len()});
        index.update_approval(prefix.len(), file.clone(), APPROVED, Some(&range));
        let mut cli = index.fixture.cli();
        let mut off_args = args.clone();
        off_args["enrich_signature"] = json!(false);
        let off = repair_ok(&mut cli, intent, off_args.clone());
        let mut on = repair_ok(&mut cli, intent, args.clone());
        assert_eq!(off["packet"], control["packet"]);
        for key in ["candidate_ids", "edge_hit_ids", "complete", "truncated"] {
            assert_eq!(on[key], off[key]);
        }
        let row = on["rows"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["id"] == 9)
            .unwrap();
        let span = row["span"].clone();
        if overflows {
            assert_eq!(on["packet"], off["packet"]);
            assert_eq!(on["packet_tokens"], off["packet_tokens"]);
        } else {
            assert_eq!(
                row.as_object_mut().unwrap().shift_remove("signature"),
                Some(range)
            );
            assert_eq!(
                on["packet"].as_str().unwrap().replacen(&prefix, "", 1),
                off["packet"]
            );
            assert_eq!(on["packet_tokens"], 128);
            assert_tokens(&on);
        }
        assert_eq!(on["rows"], off["rows"]);
        assert_eq!(
            on["revision_repair"]["action"],
            off["revision_repair"]["action"]
        );
        let fetched = cli.call(request("fetch", json!({"spans":[span]})));
        assert_eq!(fetched["rows"][0]["body"], index.files[1].text);
        if !overflows {
            index
                .fixture
                .db()
                .execute(
                    "update documents set body=?,byte_start=0 where id=9",
                    [&file],
                )
                .unwrap();
            let already = repair_ok(&mut cli, intent, off_args);
            let duplicate = repair_ok(&mut cli, intent, args);
            assert!(already["packet"].as_str().unwrap().contains(&signature));
            assert_eq!(duplicate["packet"], already["packet"]);
            assert_eq!(duplicate["rows"], already["rows"]);
        }
    }
}
