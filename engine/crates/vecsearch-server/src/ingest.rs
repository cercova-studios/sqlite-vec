use crate::citation::{Citation, digest};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use vecsearch_core::Engine;
use vecsearch_dsl::{CreateIndexRequest, DslError};

type Result<T> = std::result::Result<T, DslError>;

fn git(folder: &str) -> Command {
    let mut cmd = Command::new("git");
    for key in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        cmd.env_remove(key);
    }
    cmd.current_dir(folder)
        .args(["--no-replace-objects", "--no-lazy-fetch"]);
    cmd
}

fn storage(e: std::io::Error) -> DslError {
    DslError::Storage {
        reason: format!("reading Git snapshot: {e}"),
    }
}

fn invalid(stage: &str) -> DslError {
    DslError::invalid(
        format!("cannot read the committed Git snapshot during {stage}"),
        "use a local Git folder with a complete HEAD and UTF-8 paths",
    )
}

fn read_git(folder: &str, args: &[&str]) -> Result<String> {
    let mut child = git(folder)
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(storage)?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .unwrap()
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes);
    let status = child.wait().map_err(storage)?;
    if read.map_err(storage)? > 4 * 1024 * 1024 || !status.success() {
        return Err(invalid(args[0]));
    }
    String::from_utf8(bytes).map_err(|_| invalid("path decoding"))
}

#[derive(Default)]
struct Snapshot {
    docs: BTreeMap<String, Value>,
    files: usize,
    skipped: usize,
    bytes: usize,
}

impl Snapshot {
    fn add(&mut self, index: &str, revision: &str, path: &str, bytes: Vec<u8>) -> Result<()> {
        let Ok(body) = String::from_utf8(bytes) else {
            self.skipped += 1;
            return Ok(());
        };
        if body.is_empty() || body.contains('\0') {
            self.skipped += 1;
            return Ok(());
        }
        self.files += 1;
        let file_sha256 = digest(&body);
        let mut start = 0;
        let mut line = 1;
        while start < body.len() {
            if self.docs.len() >= 8192 {
                return Err(DslError::invalid(
                    "snapshot exceeds 8192 spans",
                    "select a smaller folder",
                ));
            }
            let limit = body.floor_char_boundary((start + 4096).min(body.len()));
            let end = if limit == body.len() {
                limit
            } else {
                body[start..limit]
                    .rfind('\n')
                    .map_or(limit, |i| start + i + 1)
            };
            let text = &body[start..end];
            let id = format!("{path}:{start}");
            let span = Citation {
                index: index.into(),
                id: id.clone(),
                path: path.into(),
                revision: revision.into(),
                file_sha256: file_sha256.clone(),
                span_sha256: digest(text),
                byte_start: start,
                byte_end: end,
                line_start: line,
                line_end: line + text.lines().count() - 1,
            };
            self.docs.insert(
                id.clone(),
                json!({"code_id":id,"path":path,"body":text,"code_span":span}),
            );
            start = end;
            line = span.line_end + usize::from(text.ends_with('\n'));
        }
        Ok(())
    }

    fn read(&mut self, folder: &str, index: &str, revision: &str, tree: &str) -> Result<()> {
        let mut child = git(folder)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(storage)?;
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let result = tree.split_terminator('\0').try_for_each(|entry| {
            let (meta, path) = entry
                .split_once('\t')
                .ok_or_else(|| invalid("tree decoding"))?;
            let mut fields = meta.split_ascii_whitespace();
            if !matches!(fields.next(), Some("100644" | "100755")) {
                self.skipped += 1;
                return Ok(());
            }
            let oid = fields.nth(1).ok_or_else(|| invalid("object lookup"))?;
            let size = fields
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or_else(|| invalid("object size lookup"))?;
            if size > 1024 * 1024 || path.len() > 4096 {
                self.skipped += 1;
                return Ok(());
            }
            self.bytes += size;
            if self.bytes > 16 * 1024 * 1024 {
                return Err(DslError::invalid(
                    "snapshot exceeds 16 MiB",
                    "select a smaller folder",
                ));
            }
            writeln!(input, "{oid}").map_err(storage)?;
            let mut header = String::new();
            output.read_line(&mut header).map_err(storage)?;
            if header != format!("{oid} blob {size}\n") {
                return Err(invalid("blob header verification"));
            }
            let mut data = vec![0; size + 1];
            output.read_exact(&mut data).map_err(storage)?;
            if data.pop() != Some(b'\n') {
                return Err(invalid("blob framing"));
            }
            self.add(index, revision, path, data)
        });
        drop(input);
        drop(output);
        let status = child.wait().map_err(storage)?;
        result?;
        if !status.success() {
            return Err(invalid("cat-file"));
        }
        Ok(())
    }
}

pub fn ingest(engine: &Engine, args: &[String]) -> Result<Value> {
    let (index, folder, replace) = match args {
        [index, folder] => (index, folder, false),
        [index, folder, flag] if flag == "--replace" => (index, folder, true),
        _ => {
            return Err(DslError::invalid(
                "invalid ingest arguments",
                "use ingest-code INDEX FOLDER [--replace]",
            ));
        }
    };
    let head = read_git(folder, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let revision = head.trim();
    let tree = read_git(
        folder,
        &["ls-tree", "-rzl", "--full-name", revision, "--", "."],
    )?;
    let mut snapshot = Snapshot::default();
    snapshot.read(folder, index, revision, &tree)?;
    if snapshot.docs.is_empty() {
        return Err(DslError::invalid(
            "no committed text files to index",
            "choose a folder with nonempty UTF-8 files",
        ));
    }
    let schema = CreateIndexRequest::parse_json(
        r#"{"settings":{"versioned":true},"mappings":{"properties":{
        "body":{"type":"text"},"path":{"type":"keyword"},"code_id":{"type":"keyword"}
    }}}"#,
    )?;
    if !replace {
        engine.create_index(index, &schema)?;
    }
    let receipt = engine.replace_documents(index, &schema, &snapshot.docs)?;
    Ok(
        json!({"index":index,"revision":revision,"files":snapshot.files,"skipped":snapshot.skipped,
        "spans":snapshot.docs.len(),"request_id":receipt.request_id,"complete":snapshot.skipped==0}),
    )
}
