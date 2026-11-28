use crate::{Result, identifier, reject};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Seek, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const INPUT_LIMIT: usize = 512 * 1024;
const OUTPUT_LIMIT: u64 = 4096;
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub(super) title_column: String,
    command: Vec<String>,
    #[serde(default)]
    persistent: bool,
    #[serde(skip)]
    worker: Arc<Mutex<Option<Worker>>>,
}

type Message = (Vec<u8>, mpsc::Sender<Result<Vec<Score>>>);

struct Worker {
    child: Child,
    requests: mpsc::Sender<Message>,
}

fn io_error(_: std::io::Error) -> crate::Rejected {
    reject(
        "reranker_failed",
        "could not use the configured cascade command",
    )
}

fn response(bytes: &[u8]) -> Result<Vec<Score>> {
    if bytes.len() as u64 > OUTPUT_LIMIT {
        return Err(reject(
            "reranker_response",
            "cascade response exceeds 4096 bytes",
        ));
    }
    serde_json::from_slice(bytes).map_err(|_| {
        reject(
            "reranker_response",
            "expected a JSON array of {id, score} objects",
        )
    })
}

impl Worker {
    fn start(command: &[String]) -> Result<Self> {
        let child = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(io_error)?;
        let (requests, pending) = mpsc::channel::<Message>();
        let mut worker = Self { child, requests };
        let mut input = worker.child.stdin.take().expect("piped stdin");
        let mut output = BufReader::new(worker.child.stdout.take().expect("piped stdout"));
        thread::Builder::new()
            .name("cascade-stdio".into())
            .spawn(move || {
                while let Ok((request, reply)) = pending.recv() {
                    let result = (|| {
                        input.write_all(&request).map_err(io_error)?;
                        input.write_all(b"\n").map_err(io_error)?;
                        input.flush().map_err(io_error)?;
                        let mut line = Vec::new();
                        output
                            .by_ref()
                            .take(OUTPUT_LIMIT + 2)
                            .read_until(b'\n', &mut line)
                            .map_err(io_error)?;
                        if line.len() as u64 > OUTPUT_LIMIT + 1 {
                            return Err(reject(
                                "reranker_response",
                                "cascade response exceeds 4096 bytes",
                            ));
                        }
                        if line.pop() != Some(b'\n') {
                            return Err(reject(
                                "reranker_failed",
                                "cascade command closed its response stream",
                            ));
                        }
                        response(&line)
                    })();
                    let failed = result.is_err();
                    if reply.send(result).is_err() || failed {
                        break;
                    }
                }
            })
            .map_err(io_error)?;
        Ok(worker)
    }

    fn request(&self, request: Vec<u8>, cancelled: impl Fn() -> bool) -> Result<Vec<Score>> {
        let disconnected = || reject("reranker_failed", "cascade command stopped responding");
        let (reply, response) = mpsc::channel();
        self.requests
            .send((request, reply))
            .map_err(|_| disconnected())?;
        let start = Instant::now();
        loop {
            if cancelled() {
                return Err(reject("cancelled", "cascade request cancelled"));
            }
            let remaining = TIMEOUT
                .checked_sub(start.elapsed())
                .ok_or_else(|| reject("reranker_timeout", "cascade command exceeded 15 seconds"))?;
            match response.recv_timeout(remaining.min(Duration::from_millis(5))) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(disconnected()),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Score {
    id: i64,
    score: f64,
}

impl Config {
    pub(super) fn validate(&self) -> Result<()> {
        identifier(&self.title_column)?;
        if self.command.is_empty()
            || self.command.len() > 16
            || !Path::new(&self.command[0]).is_absolute()
            || self
                .command
                .iter()
                .any(|part| part.len() > 4096 || part.contains('\0'))
        {
            return Err(reject(
                "configuration",
                "cascade command needs an absolute executable and at most 15 arguments",
            ));
        }
        Ok(())
    }

    pub(super) fn rank(
        &self,
        input: Value,
        result: &mut Value,
        cancelled: Option<&AtomicBool>,
    ) -> Result<()> {
        let mut candidates = std::mem::take(result["rows"].as_array_mut().expect("candidate rows"))
            .into_iter()
            .map(|row| (row["id"].as_i64().expect("candidate id"), row))
            .collect::<BTreeMap<_, _>>();
        let scores = if candidates.is_empty() {
            Vec::new()
        } else {
            self.call(&input, cancelled)?
        };
        if scores.len() != candidates.len().min(15) {
            self.reset();
            return Err(reject(
                "reranker_response",
                "cascade must return min(15, shortlist_count) scores",
            ));
        }
        let scored_count = scores.len();
        let mut ordered = Vec::with_capacity(scored_count);
        for score in scores {
            let Some(mut row) = candidates.remove(&score.id) else {
                self.reset();
                return Err(reject(
                    "reranker_response",
                    "cascade IDs must be unique shortlist members",
                ));
            };
            if !score.score.is_finite() {
                self.reset();
                return Err(reject("reranker_response", "cascade scores must be finite"));
            }
            row["rrf_score"] = row["score"].clone();
            row["score"] = json!(score.score);
            ordered.push((score, row));
        }
        ordered.sort_by(|(a, _), (b, _)| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
        let limit = result["requested"].as_u64().expect("requested rows") as usize;
        let rows: Vec<_> = ordered
            .into_iter()
            .take(limit)
            .map(|(_, row)| row)
            .collect();
        let truncated =
            result["candidate_union"].as_u64().expect("candidate union") > rows.len() as u64;
        result["returned"] = json!(rows.len());
        result["reranked_count"] = json!(scored_count);
        result["rows"] = json!(rows);
        result["truncated"] = json!(truncated);
        result["complete"] = json!(!truncated);
        Ok(())
    }

    fn reset(&self) {
        if self.persistent {
            self.worker.lock().expect("cascade worker lock").take();
        }
    }

    fn call(&self, request: &Value, cancelled: Option<&AtomicBool>) -> Result<Vec<Score>> {
        let cancelled = || cancelled.is_some_and(|flag| flag.load(Ordering::SeqCst));
        let cancel_error = || reject("cancelled", "cascade request cancelled");
        if cancelled() {
            return Err(cancel_error());
        }
        let request = serde_json::to_vec(request).expect("JSON value");
        if request.len() > INPUT_LIMIT {
            return Err(reject(
                "reranker_input_limit",
                "cascade input exceeds 512 KiB",
            ));
        }
        if self.persistent {
            let mut worker = self.worker.lock().expect("cascade worker lock");
            if worker.is_none() {
                *worker = Some(Worker::start(&self.command)?);
            }
            let result = worker
                .as_ref()
                .expect("started worker")
                .request(request, cancelled);
            if result.is_err() {
                worker.take();
            }
            return result;
        }
        // Anonymous files avoid pipe deadlocks and keep helper output off the public transport.
        let mut input = tempfile::tempfile().map_err(io_error)?;
        input.write_all(&request).map_err(io_error)?;
        input.rewind().map_err(io_error)?;
        let mut output = tempfile::tempfile().map_err(io_error)?;
        let mut child = Command::new(&self.command[0])
            .args(&self.command[1..])
            .stdin(Stdio::from(input))
            .stdout(Stdio::from(output.try_clone().map_err(io_error)?))
            .stderr(Stdio::null())
            .spawn()
            .map_err(io_error)?;
        let start = Instant::now();
        let status = loop {
            let failure = if cancelled() {
                Some(cancel_error())
            } else if start.elapsed() >= TIMEOUT {
                Some(reject(
                    "reranker_timeout",
                    "cascade command exceeded 15 seconds",
                ))
            } else if output
                .metadata()
                .map(|m| m.len() > OUTPUT_LIMIT)
                .unwrap_or(true)
            {
                Some(reject(
                    "reranker_response",
                    "cascade response exceeds 4096 bytes",
                ))
            } else {
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) => None,
                    Err(e) => Some(io_error(e)),
                }
            };
            if let Some(failure) = failure {
                let _ = child.kill();
                let _ = child.wait();
                break Err(failure);
            }
            thread::sleep(Duration::from_millis(5));
        }?;
        if !status.success() {
            return Err(reject(
                "reranker_failed",
                "cascade command exited unsuccessfully",
            ));
        }
        let mut bytes = Vec::new();
        output.rewind().map_err(io_error)?;
        output
            .take(OUTPUT_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(io_error)?;
        response(&bytes)
    }
}
