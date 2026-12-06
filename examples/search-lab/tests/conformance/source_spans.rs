use super::*;
use rusqlite::params;
use sha2::{Digest, Sha256};

const TARGET: &str = "fn needle() {\r\n    println!(\"café\");\r\n}\r\n";
const PREFIX: &str = "// π\r\n";

struct CodeIndex {
    fixture: Fixture,
    source: PathBuf,
    revision: String,
}

pub(super) fn source_columns(db: &Connection) {
    db.execute_batch(
        "create table source_files(id integer primary key,path text,revision text,content blob);
        alter table documents add column file_id integer;
        alter table documents add column byte_start integer;
        alter table documents add column byte_end integer;",
    )
    .unwrap();
}

impl CodeIndex {
    fn new() -> Self {
        let fixture = Fixture::new();
        let checkout = fixture.directory.path().join("checkout");
        fs::create_dir(&checkout).unwrap();
        let git = |args: &[&str]| {
            let result = Command::new("git")
                .current_dir(&checkout)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgSign=false",
                    "-c",
                    "core.autocrlf=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        let source = checkout.join("entry.rs");
        fs::write(&source, format!("{PREFIX}{TARGET}")).unwrap();
        git(&["add", "entry.rs"]);
        git(&["commit", "-qm", "pinned code fixture"]);
        let revision = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "--quiet", "--detach", &revision]);
        fixture.configure(|cfg| {
            cfg["corpora"]["demo"]["source_spans"] =
                json!({"repository":"fixture","files":"source_files"})
        });
        source_columns(&fixture.db());
        let result = Self {
            fixture,
            source,
            revision,
        };
        result.index();
        result
    }

    fn index(&self) {
        let text = fs::read_to_string(&self.source).unwrap();
        let start = text.find(TARGET).unwrap();
        let mut db = self.fixture.db();
        let tx = db.transaction().unwrap();
        tx.execute(
            "insert or replace into source_files values (1,'entry.rs',?,?)",
            params![self.revision, text.as_bytes()],
        )
        .unwrap();
        tx.execute(
            "update documents set body=?,file_id=1,byte_start=?,byte_end=? where id=1",
            params![TARGET, start as i64, (start + TARGET.len()) as i64],
        )
        .unwrap();
        tx.execute("update lexical set body=? where rowid=1", [TARGET])
            .unwrap();
        tx.commit().unwrap();
    }
}

fn search() -> Value {
    request("search", json!({"mode":"lexical","text":"needle"}))
}

fn fetch(spans: Value) -> Value {
    request("fetch", json!({"spans":spans}))
}

fn stale(result: Value) {
    assert_eq!(result["error"]["code"], "stale_span");
    assert!(result.get("rows").is_none());
}

#[test]
fn indexed_git_bytes_survive_disk_edit_and_reject_stale_spans_after_reindex() {
    let index = CodeIndex::new();
    let mut cli = index.fixture.cli();
    let original = fs::read_to_string(&index.source).unwrap();
    let span = cli.call(search())["rows"][0]["span"].clone();
    assert_eq!(
        span,
        json!({
            "corpus":"demo","id":1,"repository":"fixture","revision":index.revision,
            "path":"entry.rs","file_sha256":format!("{:x}",Sha256::digest(original.as_bytes())),
            "byte_start":PREFIX.len(),"byte_end":original.len(),"line_start":2,"line_end":4
        })
    );
    assert_eq!(
        cli.call(request("traverse", json!({"ids":[1],"depth":0})))["rows"][0]["span"],
        span
    );
    for req in [
        request("fetch", json!({"ids":[1]})),
        fetch(json!([{"id":1}])),
        fetch(json!([span, span])),
    ] {
        assert_eq!(cli.call(req)["error"]["code"], "invalid_input");
    }
    let edited = format!("// inserted line\r\n{original}");
    fs::write(&index.source, &edited).unwrap();
    let bytes = edited.as_bytes();
    assert_ne!(&bytes[PREFIX.len()..original.len()], TARGET.as_bytes());
    assert_eq!(
        cli.call(fetch(json!([span])))["rows"],
        json!([{"id":1,"span":span,"body":TARGET}])
    );
    index.index();
    stale(cli.call(fetch(json!([span]))));
    let fresh = cli.call(search())["rows"][0]["span"].clone();
    assert_eq!(fresh["revision"], index.revision);
    assert_eq!(fresh["line_start"], 3);
    assert_eq!(fresh["line_end"], 5);
    assert_eq!(fresh["file_sha256"], format!("{:x}", Sha256::digest(bytes)));
    let start = fresh["byte_start"].as_u64().unwrap() as usize;
    let end = fresh["byte_end"].as_u64().unwrap() as usize;
    assert_eq!(&bytes[start..end], TARGET.as_bytes());
    assert_eq!(cli.call(fetch(json!([fresh])))["rows"][0]["body"], TARGET);

    fs::write(&index.source, format!("{edited}// footer")).unwrap();
    index.index();
    stale(cli.call(fetch(json!([fresh]))));
    let fresh = cli.call(search())["rows"][0]["span"].clone();
    for (key, value) in [
        ("revision", json!("other")),
        ("path", json!("other.rs")),
        ("line_start", json!(1)),
        ("corpus", json!("other")),
        ("repository", json!("other")),
    ] {
        let mut wrong = fresh.clone();
        wrong[key] = value;
        stale(cli.call(fetch(json!([wrong]))));
    }
    let mut missing = fresh.clone();
    missing["id"] = json!(999);
    stale(cli.call(fetch(json!([fresh, missing]))));
    let db = index.fixture.db();
    db.execute_batch("update documents set tenant='other' where id=1")
        .unwrap();
    stale(cli.call(fetch(json!([fresh]))));
    assert_eq!(cli.call(search())["rows"], json!([]));
    db.execute_batch("update documents set tenant='ours',byte_end=-1 where id=1")
        .unwrap();
    stale(cli.call(search()));
}

#[test]
fn mcp_fetch_uses_the_checked_span_contract() {
    let index = CodeIndex::new();
    let mut mcp = index.fixture.mcp();
    let tools = mcp.rpc(2, "tools/list", json!({}));
    let tool = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "fetch")
        .unwrap();
    assert!(
        tool["inputSchema"]["properties"]["args"]["properties"]
            .get("spans")
            .is_some()
    );
    let hit = mcp.tool(3, search());
    let req = fetch(json!([hit["structuredContent"]["rows"][0]["span"]]));
    let ok = mcp.tool(4, req.clone());
    assert_ne!(ok["isError"], true);
    assert_eq!(ok["structuredContent"]["rows"][0]["body"], TARGET);
    index
        .fixture
        .db()
        .execute_batch("update documents set body='wrong lines' where id=1")
        .unwrap();
    let result = mcp.tool(5, req);
    assert_eq!(result["isError"], true);
    stale(result["structuredContent"].clone());
}
