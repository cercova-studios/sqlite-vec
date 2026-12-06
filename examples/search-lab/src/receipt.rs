use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    error::Error,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Client {
    fn start(binary: &Path, config: &Path) -> Result<Self> {
        let mut child = Command::new(binary)
            .arg("--config")
            .arg(config)
            .arg("cli")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take().expect("piped input");
        let output = BufReader::new(child.stdout.take().expect("piped output"));
        Ok(Self {
            child,
            input: Some(input),
            output,
        })
    }

    fn call(&mut self, record: Value) -> Result<Value> {
        let input = self.input.as_mut().expect("replay is open");
        serde_json::to_writer(&mut *input, &record)?;
        input.write_all(b"\n")?;
        input.flush()?;
        let mut line = String::new();
        if self.output.read_line(&mut line)? == 0 {
            return Err("search adapter closed stdout before replying".into());
        }
        Ok(serde_json::from_str(&line)?)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.input.take();
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Ok(None) = self.child.try_wait() {
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Deserialize)]
pub struct Query {
    pub id: Value,
    pub text: String,
    #[serde(default, deserialize_with = "present")]
    pub vector: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    pub embedding_id: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    pub rerank_query: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    pub revision_intent: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    pub evictable_span_ids: Option<Value>,
    pub question: Option<String>,
}

fn present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Clone, Copy)]
pub struct Presets {
    pub cascade: bool,
    pub repair: bool,
}

pub type Reader<'a> = Option<&'a mut dyn FnMut(&str, &str) -> Result<(String, Value)>>;

fn search(client: &mut Client, corpus: &str, query: &Query, args: Value) -> Result<Value> {
    let preset = args["preset"].clone();
    let out = client.call(json!({"op":"search","corpus":corpus,"args":args}))?;
    if out["ok"] != true {
        return Err(format!("{preset} search failed for {}: {out}", query.id).into());
    }
    Ok(out)
}

fn rows(result: &Value) -> Result<&[Value]> {
    result["rows"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| "missing search rows".into())
}

fn elapsed_ms(result: &Value) -> Result<f64> {
    result["elapsed_ms"]
        .as_f64()
        .ok_or_else(|| "missing search elapsed_ms".into())
}

fn summary(rows: &[Value], rrf_ids: Option<&Value>) -> Value {
    let top_ids: Vec<_> = rows.iter().take(4).map(|row| &row["id"]).collect();
    let top1 = rows.first().and_then(|r| r["score"].as_f64());
    let top2 = rows.get(1).and_then(|r| r["score"].as_f64());
    let mut out = json!({
        "top1":top1, "top2":top2, "margin_1_2":top1.zip(top2).map(|(a,b)| a-b),
        "top_ids":top_ids
    });
    if let Some(rrf_ids) = rrf_ids.and_then(Value::as_array) {
        out["agrees_top1"] = json!(
            top_ids
                .first()
                .is_some_and(|id| Some(*id) == rrf_ids.first())
        );
        out["top4_overlap"] = json!(rrf_ids.iter().filter(|id| top_ids.contains(id)).count());
        out["scores"] = json!(
            rows.iter()
                .map(|r| { json!({"id":r["id"],"score":r["score"],"rrf_score":r["rrf_score"]}) })
                .collect::<Vec<_>>()
        );
    } else {
        let top4 = rows.iter().take(4).last().and_then(|r| r["score"].as_f64());
        out["margin_1_4"] = json!(top1.zip(top4).map(|(a, b)| a - b));
        out["scores"] = json!(
            rows.iter()
                .map(|r| { json!({"id":r["id"],"score":r["score"]}) })
                .collect::<Vec<_>>()
        );
    }
    out
}

fn execute(
    client: &mut Client,
    corpus: &str,
    query: &Query,
    boot_kind: &str,
    presets: Presets,
    reader: &mut Reader<'_>,
) -> Result<Value> {
    let mut base = json!({"text":query.text});
    if let Some(vector) = &query.vector {
        base["vector"] = vector.clone();
    } else if let Some(id) = &query.embedding_id {
        base["embedding_id"] = id.clone();
    } else {
        return Err(format!("query {} requires vector or embedding_id", query.id).into());
    }
    let mut args = base.clone();
    args["preset"] = json!("rrf");
    args["candidates"] = json!(if presets.cascade { 25 } else { 12 });
    args["limit"] = json!(if presets.cascade { 15 } else { 4 });
    let result = search(client, corpus, query, args)?;
    let retrieval = elapsed_ms(&result)?;
    let rrf = summary(rows(&result)?, None);
    let mut candidates = json!({
        "keyword_returned":result["branches"]["keyword"]["returned"].as_u64().unwrap_or(0),
        "vector_returned":result["branches"]["vector"]["returned"].as_u64().unwrap_or(0),
        "candidate_union":result["candidate_union"].as_u64().unwrap_or(rows(&result)?.len() as u64)
    });
    let mut timings = json!({"retrieval_ms":retrieval,"packing_ms":null,"reranking_ms":null,"generation_ms":null});
    let mut tokens = json!({"packet_tokens":null,"prompt_tokens":null,"completion_tokens":null});
    let mut minilm = Value::Null;
    let mut evidence = Value::Null;
    let mut answer = Value::Null;
    if presets.cascade {
        let mut args = base.clone();
        args["preset"] = json!("cascade15");
        args["rerank_query"] = query
            .rerank_query
            .clone()
            .unwrap_or_else(|| json!(query.text));
        args["candidates"] = json!(25);
        args["limit"] = json!(15);
        let result = search(client, corpus, query, args)?;
        let elapsed = elapsed_ms(&result)?;
        timings["reranking_ms"] = json!((elapsed - retrieval).max(0.0));
        timings["cascade_total_ms"] = json!(elapsed);
        candidates["shortlist_count"] = result["shortlist_count"].clone();
        candidates["reranked_count"] = result["reranked_count"].clone();
        minilm = summary(rows(&result)?, Some(&rrf["top_ids"]));
    }
    if presets.repair {
        let mut args = base;
        args["preset"] = json!("revision_repair");
        args["revision_intent"] = query
            .revision_intent
            .clone()
            .unwrap_or_else(|| json!("current"));
        if let Some(ids) = &query.evictable_span_ids {
            args["evictable_span_ids"] = ids.clone();
        }
        let result = search(client, corpus, query, args)?;
        let elapsed = elapsed_ms(&result)?;
        timings["packing_ms"] = json!((elapsed - retrieval).max(0.0));
        timings["revision_repair_total_ms"] = json!(elapsed);
        candidates["edge_hit_count"] = json!(result["edge_hit_ids"].as_array().map_or(0, Vec::len));
        candidates["packed_spans"] = json!(result["returned"].as_u64().unwrap_or(0));
        tokens["packet_tokens"] = result["packet_tokens"].clone();
        let repair = &result["revision_repair"];
        evidence = json!({});
        for key in [
            "intent",
            "action",
            "claim_id",
            "approved_form",
            "old_form",
            "budget_outcome",
            "evicted_span_ids",
            "bytes_hashed",
            "packet_encodes",
        ] {
            evidence[key] = repair[key].clone();
        }
        evidence["supplemental_fetch"] = json!(repair["supplemental_fetch"] == true);
        if let (Some(reader), Some(packet)) = (reader, result["packet"].as_str()) {
            let start = Instant::now();
            let (text, usage) = reader(query.question.as_deref().unwrap_or(&query.text), packet)?;
            answer = json!(text);
            timings["generation_ms"] = json!(milliseconds(start));
            tokens["prompt_tokens"] = usage["prompt_tokens"].clone();
            tokens["completion_tokens"] = usage["completion_tokens"].clone();
        }
    }
    Ok(json!({
        "query_id":query.id, "boot_kind":boot_kind, "candidates":candidates, "rrf":rrf,
        "minilm":minilm, "evidence":evidence, "tokens":tokens, "timings_ms":timings, "answer":answer
    }))
}

fn milliseconds(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn round(value: f64, scale: f64) -> f64 {
    (value * scale).round_ties_even() / scale
}

fn p95(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    values.get(values.len().saturating_mul(95) / 100).copied()
}

pub fn calibrate_rerank_gate(receipts: &[Value], thresholds: Option<&[f64]>) -> Vec<Value> {
    let eligible: Vec<_> = receipts.iter().filter(|r| !r["minilm"].is_null()).collect();
    if eligible.is_empty() {
        return Vec::new();
    }
    let mut defaults = vec![0.0, 0.001, 0.002, 0.004, 0.008, 0.016];
    defaults.extend(
        eligible
            .iter()
            .filter_map(|r| r["rrf"]["margin_1_2"].as_f64())
            .map(|value| round(value, 1_000_000.0)),
    );
    defaults.sort_by(f64::total_cmp);
    defaults.dedup();
    thresholds
        .unwrap_or(&defaults)
        .iter()
        .map(|&threshold| {
            let mut skipped = 0;
            let mut matches = 0;
            let mut overlap = 0.0;
            let latencies = eligible
                .iter()
                .map(|r| {
                    let retrieval = r["timings_ms"]["retrieval_ms"].as_f64().unwrap_or(0.0);
                    if r["rrf"]["margin_1_2"]
                        .as_f64()
                        .is_some_and(|margin| margin >= threshold)
                    {
                        skipped += 1;
                        matches += usize::from(r["minilm"]["agrees_top1"] == true);
                        let count = r["minilm"]["top_ids"].as_array().map_or(0, Vec::len).max(1);
                        overlap +=
                            r["minilm"]["top4_overlap"].as_f64().unwrap_or(0.0) / count as f64;
                        retrieval
                    } else {
                        matches += 1;
                        overlap += 1.0;
                        retrieval + r["timings_ms"]["reranking_ms"].as_f64().unwrap_or(0.0)
                    }
                })
                .collect();
            let total = eligible.len();
            json!({
                "rrf_margin_threshold":threshold, "total_queries":total, "skipped_count":skipped,
                "skip_rate":round(skipped as f64 / total as f64, 10_000.0),
                "rerank_calls":total-skipped,
                "top1_agreement_rate":round(matches as f64 / total as f64, 10_000.0),
                "avg_top4_recall_vs_minilm":round(overlap / total as f64, 10_000.0),
                "estimated_warm_p95_ms":round(p95(latencies).unwrap_or(0.0), 1_000.0)
            })
        })
        .collect()
}

pub fn run_receipt_replay(
    binary: &Path,
    config: &Path,
    corpus: &str,
    queries: &[Query],
    mut presets: Presets,
    warmup: usize,
    mut reader: Reader<'_>,
) -> Result<Value> {
    let start = Instant::now();
    let mut client = Client::start(binary, config)?;
    let desc = client.call(json!({"op":"describe","corpus":corpus}))?;
    let startup = milliseconds(start);
    if desc["ok"] != true {
        return Err(format!("describe failed: {desc}").into());
    }
    let available: HashSet<_> = desc["search_presets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    presets.cascade &= available.contains("cascade15");
    presets.repair &= available.contains("revision_repair");
    let mut run = |queries: &[Query], boot_kind| -> Result<Vec<_>> {
        queries
            .iter()
            .map(|q| execute(&mut client, corpus, q, boot_kind, presets, &mut reader))
            .collect()
    };
    let cold = run(&queries[..warmup.min(queries.len())], "cold")?;
    let warm = run(queries, "warm")?;
    let mut warm_p95 = json!({});
    for key in [
        "retrieval_ms",
        "packing_ms",
        "reranking_ms",
        "generation_ms",
    ] {
        warm_p95[key] = json!(p95(warm
            .iter()
            .filter_map(|r| r["timings_ms"][key].as_f64())
            .collect()));
    }
    Ok(json!({
        "corpus":corpus,
        "presets_run":{"rrf":true,"cascade15":presets.cascade,"revision_repair":presets.repair},
        "summary":{
            "boot":{"adapter_startup_ms":round(startup,1_000.0),
                    "reranker_cold_ms":cold.first().and_then(|r|r["timings_ms"]["reranking_ms"].as_f64())
                        .map(|time| round(time,1_000.0))},
            "warm_p95_ms":warm_p95,
            "supplemental_fetches":warm.iter().filter(|r|r["evidence"]["supplemental_fetch"] == true).count(),
            "calibration":if presets.cascade {calibrate_rerank_gate(&warm,None)} else {vec![]}
        },
        "cold_receipts":cold,"warm_receipts":warm
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibration_keeps_missing_margin_and_counts_agreement() {
        let receipts = [
            json!({"rrf":{"margin_1_2":0.01},"minilm":{"agrees_top1":false,"top_ids":[1,2],"top4_overlap":1},
                   "timings_ms":{"retrieval_ms":10,"reranking_ms":15}}),
            json!({"rrf":{"margin_1_2":null},"minilm":{"agrees_top1":true,"top_ids":[3],"top4_overlap":1},
                   "timings_ms":{"retrieval_ms":12,"reranking_ms":2}}),
        ];
        let table = calibrate_rerank_gate(&receipts, Some(&[0.01, 0.02]));
        assert_eq!(table[0]["skipped_count"], 1);
        assert_eq!(table[0]["top1_agreement_rate"], 0.5);
        assert_eq!(table[0]["avg_top4_recall_vs_minilm"], 0.75);
        assert_eq!(table[0]["estimated_warm_p95_ms"], 14.0);
        assert_eq!(table[1]["skipped_count"], 0);
        assert_eq!(table[1]["top1_agreement_rate"], 1.0);
        assert_eq!(table[1]["estimated_warm_p95_ms"], 25.0);
    }
}
