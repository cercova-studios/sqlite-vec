use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};
use vecsearch_dsl::{DslError, ModelBackend};

const SUBPROCESS_OUTPUT_LIMIT: u64 = 1024 * 1024;

pub trait Embedder: Send + Sync {
    fn model_id(&self) -> &str;
    fn dimensions(&self) -> usize;
    fn embed(
        &self,
        texts: &[&str],
        cancelled: Option<&AtomicBool>,
    ) -> Result<Vec<Vec<f32>>, DslError>;
}

pub trait Reranker: Send + Sync {
    fn reranker_id(&self) -> &str;
    fn rerank(
        &self,
        query: &str,
        docs: &[(String, String)],
        cancelled: Option<&AtomicBool>,
    ) -> Result<Vec<(String, f64)>, DslError>;
}

type WorkerMsg = (Vec<u8>, mpsc::Sender<Result<Vec<u8>, DslError>>);

struct JsonlWorker {
    child: Child,
    tx: mpsc::Sender<WorkerMsg>,
}

impl JsonlWorker {
    fn start(command: &[String]) -> Result<Self, DslError> {
        let mut child = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| DslError::Storage {
                reason: format!("spawn model subprocess '{}': {e}", command[0]),
            })?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let (tx, rx) = mpsc::channel::<WorkerMsg>();

        thread::Builder::new()
            .name("vecsearch-model-stdio".into())
            .spawn(move || {
                while let Ok((payload, reply)) = rx.recv() {
                    let outcome = (|| -> Result<Vec<u8>, DslError> {
                        stdin.write_all(&payload).map_err(|e| DslError::Storage {
                            reason: format!("subprocess write failed: {e}"),
                        })?;
                        stdin.write_all(b"\n").map_err(|e| DslError::Storage {
                            reason: format!("subprocess newline failed: {e}"),
                        })?;
                        stdin.flush().map_err(|e| DslError::Storage {
                            reason: format!("subprocess flush failed: {e}"),
                        })?;
                        let mut line = Vec::new();
                        stdout
                            .by_ref()
                            .take(SUBPROCESS_OUTPUT_LIMIT + 2)
                            .read_until(b'\n', &mut line)
                            .map_err(|e| DslError::Storage {
                                reason: format!("subprocess read failed: {e}"),
                            })?;
                        if line.len() as u64 > SUBPROCESS_OUTPUT_LIMIT + 1 {
                            return Err(DslError::Storage {
                                reason: "model subprocess response exceeded 1 MiB limit".into(),
                            });
                        }
                        if line.pop() != Some(b'\n') {
                            return Err(DslError::Storage {
                                reason: "model subprocess closed stdout unexpectedly".into(),
                            });
                        }
                        Ok(line)
                    })();
                    let failed = outcome.is_err();
                    if reply.send(outcome).is_err() || failed {
                        break;
                    }
                }
            })
            .map_err(|e| DslError::Storage {
                reason: format!("spawn model stdio thread: {e}"),
            })?;

        Ok(Self { child, tx })
    }

    fn call(
        &self,
        payload: Vec<u8>,
        timeout: Duration,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Vec<u8>, DslError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send((payload, reply_tx))
            .map_err(|_| DslError::Storage {
                reason: "model subprocess disconnected".into(),
            })?;
        let start = Instant::now();
        loop {
            if cancelled.is_some_and(|f| f.load(Ordering::SeqCst)) {
                return Err(DslError::Cancelled);
            }
            let rem = timeout
                .checked_sub(start.elapsed())
                .ok_or_else(|| DslError::Storage {
                    reason: format!("model subprocess timed out after {}ms", timeout.as_millis()),
                })?;
            match reply_rx.recv_timeout(rem.min(Duration::from_millis(5))) {
                Ok(res) => return res,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(DslError::Storage {
                        reason: "model subprocess terminated mid-request".into(),
                    });
                }
            }
        }
    }
}

impl Drop for JsonlWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct SubprocessChannel {
    command: Vec<String>,
    persistent: bool,
    timeout: Duration,
    worker: Mutex<Option<JsonlWorker>>,
}

impl SubprocessChannel {
    fn new(command: Vec<String>, persistent: bool, timeout_ms: u64) -> Self {
        Self {
            command,
            persistent,
            timeout: Duration::from_millis(timeout_ms),
            worker: Mutex::new(None),
        }
    }

    fn exchange(
        &self,
        req: &Value,
        serialize_msg: &str,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Vec<u8>, DslError> {
        let payload = serde_json::to_vec(req).expect(serialize_msg);
        if !self.persistent {
            let w = JsonlWorker::start(&self.command)?;
            return w.call(payload, self.timeout, cancelled);
        }
        let mut slot = self.worker.lock().expect("worker lock");
        if slot.is_none() {
            *slot = Some(JsonlWorker::start(&self.command)?);
        }
        let res = slot
            .as_ref()
            .unwrap()
            .call(payload, self.timeout, cancelled);
        if res.is_err() {
            *slot = None;
        }
        res
    }
}

pub struct SubprocessEmbedder {
    id: String,
    dims: usize,
    channel: SubprocessChannel,
}

impl SubprocessEmbedder {
    pub fn new(
        id: impl Into<String>,
        dims: usize,
        command: Vec<String>,
        persistent: bool,
        timeout_ms: u64,
    ) -> Self {
        Self {
            id: id.into(),
            dims,
            channel: SubprocessChannel::new(command, persistent, timeout_ms),
        }
    }

    fn exchange(&self, req: &Value, cancelled: Option<&AtomicBool>) -> Result<Vec<u8>, DslError> {
        self.channel.exchange(req, "serialize embed req", cancelled)
    }
}

impl Embedder for SubprocessEmbedder {
    fn model_id(&self) -> &str {
        &self.id
    }

    fn dimensions(&self) -> usize {
        self.dims
    }

    fn embed(
        &self,
        texts: &[&str],
        cancelled: Option<&AtomicBool>,
    ) -> Result<Vec<Vec<f32>>, DslError> {
        let req = json!({ "model": self.id, "inputs": texts });
        let raw = self.exchange(&req, cancelled)?;
        #[derive(Deserialize)]
        struct Resp {
            embeddings: Vec<Vec<f32>>,
        }
        let parsed: Resp = serde_json::from_slice(&raw).map_err(|e| DslError::Storage {
            reason: format!("invalid subprocess embedder JSON: {e}"),
        })?;
        if parsed.embeddings.len() != texts.len() {
            return Err(DslError::Storage {
                reason: format!(
                    "embedder '{}' returned {} vectors for {} inputs",
                    self.id,
                    parsed.embeddings.len(),
                    texts.len()
                ),
            });
        }
        for v in &parsed.embeddings {
            if v.len() != self.dims || v.iter().any(|x| !x.is_finite()) {
                return Err(DslError::SpaceMismatch {
                    reason: format!(
                        "embedder '{}' returned {} dims (expected {})",
                        self.id,
                        v.len(),
                        self.dims
                    ),
                    hint: "align embedder dimensions with the index knn_vector mapping".into(),
                });
            }
        }
        Ok(parsed.embeddings)
    }
}

pub struct SubprocessReranker {
    id: String,
    channel: SubprocessChannel,
}

impl SubprocessReranker {
    pub fn new(
        id: impl Into<String>,
        command: Vec<String>,
        persistent: bool,
        timeout_ms: u64,
    ) -> Self {
        Self {
            id: id.into(),
            channel: SubprocessChannel::new(command, persistent, timeout_ms),
        }
    }

    fn exchange(&self, req: &Value, cancelled: Option<&AtomicBool>) -> Result<Vec<u8>, DslError> {
        self.channel
            .exchange(req, "serialize rerank req", cancelled)
    }
}

impl Reranker for SubprocessReranker {
    fn reranker_id(&self) -> &str {
        &self.id
    }

    fn rerank(
        &self,
        query: &str,
        docs: &[(String, String)],
        cancelled: Option<&AtomicBool>,
    ) -> Result<Vec<(String, f64)>, DslError> {
        #[derive(Serialize)]
        struct Candidate<'a> {
            id: &'a str,
            text: &'a str,
        }
        #[derive(Deserialize)]
        struct Scored {
            id: String,
            score: f64,
        }
        let candidates: Vec<Candidate<'_>> = docs
            .iter()
            .map(|(id, text)| Candidate { id, text })
            .collect();
        let req = json!({ "query": query, "candidates": candidates });
        let raw = self.exchange(&req, cancelled)?;
        let parsed: Vec<Scored> = serde_json::from_slice(&raw).map_err(|e| DslError::Storage {
            reason: format!("invalid subprocess reranker JSON: {e}"),
        })?;
        let mut out = Vec::with_capacity(parsed.len());
        for s in parsed {
            if !s.score.is_finite() {
                return Err(DslError::Storage {
                    reason: format!("reranker '{}' returned non-finite score", self.id),
                });
            }
            out.push((s.id, s.score));
        }
        Ok(out)
    }
}

/// Zero-dependency HTTP/1.1 OpenAI/Ollama-compatible embeddings client (`http://host:port/path`).
pub struct HttpEmbedder {
    id: String,
    model: String,
    dims: usize,
    url: String,
    api_key_env: Option<String>,
    timeout: Duration,
}

impl HttpEmbedder {
    pub fn new(
        id: impl Into<String>,
        model: impl Into<String>,
        dims: usize,
        url: impl Into<String>,
        api_key_env: Option<String>,
        timeout_ms: u64,
    ) -> Self {
        Self {
            id: id.into(),
            model: model.into(),
            dims,
            url: url.into(),
            api_key_env,
            timeout: Duration::from_millis(timeout_ms),
        }
    }
}

fn parse_http_url(url: &str) -> Result<(String, String), DslError> {
    let rest = url.strip_prefix("http://").ok_or_else(|| {
        DslError::unsupported(
            "embedder.url",
            "builtin zero-dep HttpEmbedder supports plain http:// (e.g. Ollama/vLLM localhost)",
            "use http://127.0.0.1:11434/v1/embeddings or a subprocess adapter for HTTPS",
        )
    })?;
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp.to_string(), format!("/{p}")),
        None => (rest.to_string(), "/".to_string()),
    };
    let addr = if host_port.contains(':') {
        host_port
    } else {
        format!("{host_port}:80")
    };
    Ok((addr, path))
}

impl Embedder for HttpEmbedder {
    fn model_id(&self) -> &str {
        &self.id
    }

    fn dimensions(&self) -> usize {
        self.dims
    }

    fn embed(
        &self,
        texts: &[&str],
        cancelled: Option<&AtomicBool>,
    ) -> Result<Vec<Vec<f32>>, DslError> {
        if cancelled.is_some_and(|f| f.load(Ordering::SeqCst)) {
            return Err(DslError::Cancelled);
        }
        let (addr, path) = parse_http_url(&self.url)?;
        let body = serde_json::to_string(&json!({ "model": self.model, "input": texts }))
            .expect("serialize http embed req");

        let mut stream = TcpStream::connect(&addr).map_err(|e| DslError::Storage {
            reason: format!("connect embedder {addr}: {e}"),
        })?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));

        let mut req_head = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(ref env_var) = self.api_key_env {
            if let Ok(token) = std::env::var(env_var) {
                req_head.push_str(&format!("Authorization: Bearer {token}\r\n"));
            }
        }
        req_head.push_str("\r\n");
        stream
            .write_all(req_head.as_bytes())
            .and_then(|_| stream.write_all(body.as_bytes()))
            .map_err(|e| DslError::Storage {
                reason: format!("send embedder HTTP request: {e}"),
            })?;

        let mut raw = Vec::new();
        stream
            .take(4 * 1024 * 1024)
            .read_to_end(&mut raw)
            .map_err(|e| DslError::Storage {
                reason: format!("read embedder HTTP response: {e}"),
            })?;
        let raw_str = String::from_utf8(raw).map_err(|e| DslError::Storage {
            reason: format!("embedder HTTP non-UTF8 response: {e}"),
        })?;
        let (head, body_part) = raw_str.split_once("\r\n\r\n").ok_or_else(|| {
            DslError::Storage {
                reason: "malformed HTTP response from embedder".into(),
            }
        })?;
        if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
            return Err(DslError::Storage {
                reason: format!(
                    "embedder HTTP error: {}",
                    head.lines().next().unwrap_or("unknown")
                ),
            });
        }
        parse_http_embeddings(body_part, &self.id, self.dims, texts.len())
    }
}

fn parse_http_embeddings(
    body_part: &str,
    model: &str,
    dimensions: usize,
    input_count: usize,
) -> Result<Vec<Vec<f32>>, DslError> {
    #[derive(Deserialize)]
    struct Item {
        embedding: Vec<f32>,
        #[serde(default)]
        index: Option<usize>,
    }
    #[derive(Deserialize)]
    struct OpenAiResp {
        data: Vec<Item>,
    }
    let mut parsed: OpenAiResp =
        serde_json::from_str(body_part).map_err(|e| DslError::Storage {
            reason: format!("parse OpenAI-compatible embeddings JSON: {e}"),
        })?;
    if parsed.data.iter().any(|item| item.index.is_some()) {
        parsed.data.sort_unstable_by_key(|item| item.index);
        if parsed
            .data
            .iter()
            .enumerate()
            .any(|(i, item)| item.index != Some(i))
        {
            return Err(DslError::Storage {
                reason: "HTTP embedder returned invalid embedding indexes".into(),
            });
        }
    }
    let vecs: Vec<Vec<f32>> = parsed.data.into_iter().map(|i| i.embedding).collect();
    if vecs.len() != input_count {
        return Err(DslError::Storage {
            reason: format!(
                "HTTP embedder '{}' returned {} vectors for {} texts",
                model,
                vecs.len(),
                input_count
            ),
        });
    }
    for v in &vecs {
        if v.len() != dimensions {
            return Err(DslError::SpaceMismatch {
                reason: format!(
                    "HTTP embedder '{}' returned {} dims (expected {})",
                    model,
                    v.len(),
                    dimensions
                ),
                hint: "align embedder dimensions with the index knn_vector mapping".into(),
            });
        }
    }
    Ok(vecs)
}

#[cfg(test)]
mod embedding_tests {
    use super::parse_http_embeddings;

    #[test]
    fn http_embedding_indexes_restore_input_order_and_reject_invalid_batches() {
        let parse = |body| parse_http_embeddings(body, "fixture", 1, 2);
        assert_eq!(
            parse(r#"{"data":[{"index":1,"embedding":[2]},{"index":0,"embedding":[1]}]}"#).unwrap(),
            [vec![1.0], vec![2.0]]
        );
        assert_eq!(
            parse(r#"{"data":[{"embedding":[1]},{"embedding":[2]}]}"#).unwrap(),
            [vec![1.0], vec![2.0]]
        );
        assert!(
            parse(r#"{"data":[{"index":0,"embedding":[1]},{"index":0,"embedding":[2]}]}"#).is_err()
        );
        assert!(parse(r#"{"data":[{"index":0,"embedding":[1]},{"embedding":[2]}]}"#).is_err());
    }
}

#[derive(Default)]
pub struct ModelRegistry {
    embedders: RwLock<BTreeMap<String, Arc<dyn Embedder>>>,
    rerankers: RwLock<BTreeMap<String, Arc<dyn Reranker>>>,
}

impl ModelRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_embedder(&self, name: impl Into<String>, embedder: Arc<dyn Embedder>) {
        self.embedders
            .write()
            .expect("embedders lock")
            .insert(name.into(), embedder);
    }

    pub fn register_reranker(&self, name: impl Into<String>, reranker: Arc<dyn Reranker>) {
        self.rerankers
            .write()
            .expect("rerankers lock")
            .insert(name.into(), reranker);
    }

    pub fn get_embedder(&self, name: &str) -> Option<Arc<dyn Embedder>> {
        self.embedders
            .read()
            .expect("embedders lock")
            .get(name)
            .cloned()
    }

    pub fn get_reranker(&self, name: &str) -> Option<Arc<dyn Reranker>> {
        self.rerankers
            .read()
            .expect("rerankers lock")
            .get(name)
            .cloned()
    }

    pub fn register_from_settings(
        &self,
        embedders: &BTreeMap<String, ModelBackend>,
        rerankers: &BTreeMap<String, ModelBackend>,
        default_dims: Option<usize>,
    ) -> Result<(), DslError> {
        for (name, backend) in embedders {
            if self.get_embedder(name).is_some() {
                continue;
            }
            match backend {
                ModelBackend::Http {
                    url,
                    model,
                    dimensions,
                    api_key_env,
                    timeout_ms,
                } => {
                    let dims = dimensions.or(default_dims).ok_or_else(|| {
                        DslError::invalid(
                            format!("embedder '{name}' requires 'dimensions'"),
                            "set dimensions in settings.embedders or knn_vector mapping",
                        )
                    })?;
                    self.register_embedder(
                        name.clone(),
                        Arc::new(HttpEmbedder::new(
                            name.clone(),
                            model.clone(),
                            dims,
                            url.clone(),
                            api_key_env.clone(),
                            *timeout_ms,
                        )),
                    );
                }
                ModelBackend::Subprocess {
                    command,
                    dimensions,
                    persistent,
                    timeout_ms,
                } => {
                    let dims = dimensions.or(default_dims).ok_or_else(|| {
                        DslError::invalid(
                            format!("embedder '{name}' requires 'dimensions'"),
                            "set dimensions in settings.embedders or knn_vector mapping",
                        )
                    })?;
                    self.register_embedder(
                        name.clone(),
                        Arc::new(SubprocessEmbedder::new(
                            name.clone(),
                            dims,
                            command.clone(),
                            *persistent,
                            *timeout_ms,
                        )),
                    );
                }
            }
        }
        for (name, backend) in rerankers {
            if self.get_reranker(name).is_some() {
                continue;
            }
            match backend {
                ModelBackend::Subprocess {
                    command,
                    persistent,
                    timeout_ms,
                    ..
                } => {
                    self.register_reranker(
                        name.clone(),
                        Arc::new(SubprocessReranker::new(
                            name.clone(),
                            command.clone(),
                            *persistent,
                            *timeout_ms,
                        )),
                    );
                }
                ModelBackend::Http { .. } => {
                    return Err(DslError::unsupported(
                        format!("settings.rerankers.{name}.type=http"),
                        "HTTP reranker adapter is planned; use subprocess reranker in Phase 2",
                        "configure reranker with type=\"subprocess\"",
                    ));
                }
            }
        }
        Ok(())
    }
}
