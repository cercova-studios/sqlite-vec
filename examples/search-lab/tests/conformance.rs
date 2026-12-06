use rusqlite::{Connection, LoadExtensionGuard};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio},
};
use tempfile::TempDir;

#[path = "conformance/adapter.rs"]
mod adapter;

const BINARY: &str = env!("CARGO_BIN_EXE_sqlite-vec-search-lab");
const FIXTURE_BIN: &str = env!("CARGO_BIN_EXE_search-lab-fixture");

fn extension() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(if cfg!(target_os = "macos") {
            "../../dist/vec0.dylib"
        } else {
            "../../dist/vec0.so"
        })
        .canonicalize()
        .expect("build the native extension with just loadable")
}

struct Fixture {
    directory: TempDir,
    config: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let output = Command::new(FIXTURE_BIN)
            .arg(directory.path())
            .arg("--extension")
            .arg(extension())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let config = directory.path().join("config.json");
        Self { directory, config }
    }

    fn settings(&self) -> Value {
        serde_json::from_slice(&fs::read(&self.config).unwrap()).unwrap()
    }

    fn configure(&self, edit: impl FnOnce(&mut Value)) {
        let mut config = self.settings();
        edit(&mut config);
        fs::write(&self.config, config.to_string()).unwrap();
    }

    fn db(&self) -> Connection {
        let db = Connection::open(self.directory.path().join("fixture.db")).unwrap();
        load(&db);
        db
    }

    fn cli(&self) -> Process {
        Process::new(command(&self.config, "cli"))
    }

    fn mcp(&self) -> Process {
        let mut proc = Process::new(command(&self.config, "mcp"));
        let response = proc.rpc(
            1,
            "initialize",
            json!({
                "protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"search-lab-conformance","version":"1"}
            }),
        );
        assert_eq!(response["serverInfo"]["name"], "sqlite-vec-search-lab");
        proc.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        proc
    }
}

fn load(db: &Connection) {
    // SAFETY: Only the checked repository build artifact is loaded.
    unsafe {
        let _guard = LoadExtensionGuard::new(db).unwrap();
        db.load_extension(extension(), None::<&str>).unwrap();
    }
}

fn request(op: &str, args: Value) -> Value {
    json!({"op":op,"corpus":"demo","args":args})
}

fn command(config: &Path, transport: &str) -> Command {
    let mut cmd = Command::new(BINARY);
    cmd.arg("--config").arg(config).arg(transport);
    cmd
}

struct Process {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Process {
    fn new(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input: Some(input),
            output,
        }
    }

    fn finish(mut self, expected_code: i32) {
        self.input.take();
        assert_eq!(self.child.wait().unwrap().code(), Some(expected_code));
    }

    fn send(&mut self, record: &Value) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{record}").unwrap();
        input.flush().unwrap();
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        assert!(
            self.output.read_line(&mut line).unwrap() > 0,
            "child closed stdout"
        );
        serde_json::from_str(&line).unwrap_or_else(|error| panic!("{error}: {line}"))
    }

    fn call(&mut self, record: Value) -> Value {
        self.send(&record);
        self.read()
    }

    fn rpc(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        self.rpc_result(id)
    }

    fn rpc_result(&mut self, id: u64) -> Value {
        loop {
            let response = self.read();
            if response["id"] == id {
                assert!(response["error"].is_null(), "{response}");
                return response["result"].clone();
            }
            assert!(response["id"].is_null(), "unexpected response: {response}");
        }
    }

    fn tool(&mut self, id: u64, mut record: Value) -> Value {
        let name = record.as_object_mut().unwrap().shift_remove("op").unwrap();
        self.rpc(id, "tools/call", json!({"name":name,"arguments":record}))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn batch(mut command: Command, input: Vec<u8>) -> Output {
    let mut proc = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = proc.stdin.take().unwrap();
    // Large requests and responses can exceed the OS pipe buffer.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = proc.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    output
}

fn records(input: &[Value]) -> Vec<u8> {
    input.iter().fold(Vec::new(), |mut bytes, record| {
        writeln!(bytes, "{record}").unwrap();
        bytes
    })
}

fn replies(output: &Output) -> Vec<Value> {
    output
        .stdout
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .collect()
}

fn clean(mut result: Value) -> Value {
    result.as_object_mut().unwrap().shift_remove("elapsed_ms");
    result
}

#[path = "conformance/graph.rs"]
mod graph;

#[path = "conformance/revision.rs"]
mod revision;
#[path = "conformance/source_spans.rs"]
mod source_spans;

#[path = "conformance/cascade.rs"]
mod cascade;
