use super::{Adapter, Corpus, Result, bounded, only, reject};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

const DEFAULT_CANDIDATES: i64 = 12;
const MAX_CANDIDATES: i64 = 100;
const DEFAULT_ANCHORS: i64 = 4;
const MAX_ANCHORS: i64 = 8;
const DEFAULT_MAX_PAIRS: i64 = 6;
const MAX_PAIRS: i64 = 16;
const DEFAULT_MAX_MATCHES: i64 = 2;
const MAX_MATCHES: i64 = 8;
const DEFAULT_MAX_HOPS: i64 = 4;
const MAX_HOPS: i64 = 8;
const DEFAULT_WORK: i64 = 100_000;
const MAX_WORK: i64 = 1_000_000_000;
const DEFAULT_BYTES: i64 = 262_144;
const MIN_BYTES: i64 = 128;
const MAX_BYTES: i64 = 67_108_864;

pub(super) fn limits() -> Value {
    json!({
        "candidates_max": MAX_CANDIDATES,
        "anchors_max": MAX_ANCHORS,
        "pairs_max": MAX_PAIRS,
        "matches_max": MAX_MATCHES,
        "hops_max": MAX_HOPS,
        "work_default": DEFAULT_WORK,
        "bytes_default": DEFAULT_BYTES
    })
}

struct MatchParams {
    candidates: i64,
    anchors: i64,
    max_pairs: usize,
    max_matches: usize,
    max_hops: usize,
    work: i64,
    bytes: i64,
    has_target: bool,
}

fn parse_params(args: &Map<String, Value>) -> Result<MatchParams> {
    only(
        args,
        &[
            "preset",
            "mode",
            "text",
            "vector",
            "embedding_id",
            "target_text",
            "target_vector",
            "target_embedding_id",
            "candidates",
            "limit",
            "max_pairs",
            "max_matches",
            "max_hops",
            "work",
            "bytes",
        ],
        "unknown semantic_match argument",
    )?;
    if args.get("mode").is_some_and(|v| v != "hybrid") {
        return Err(reject(
            "invalid_input",
            "semantic_match requires hybrid mode",
        ));
    }
    let has_target_text = args.contains_key("target_text");
    let has_target_vec =
        args.contains_key("target_vector") || args.contains_key("target_embedding_id");
    if has_target_text != has_target_vec {
        return Err(reject(
            "invalid_input",
            "target_text requires target_vector or target_embedding_id",
        ));
    }
    Ok(MatchParams {
        candidates: bounded(args, "candidates", DEFAULT_CANDIDATES, 1, MAX_CANDIDATES)?,
        anchors: bounded(args, "limit", DEFAULT_ANCHORS, 1, MAX_ANCHORS)?,
        max_pairs: bounded(args, "max_pairs", DEFAULT_MAX_PAIRS, 1, MAX_PAIRS)? as usize,
        max_matches: bounded(args, "max_matches", DEFAULT_MAX_MATCHES, 1, MAX_MATCHES)? as usize,
        max_hops: bounded(args, "max_hops", DEFAULT_MAX_HOPS, 1, MAX_HOPS)? as usize,
        work: bounded(args, "work", DEFAULT_WORK, 1, MAX_WORK)?,
        bytes: bounded(args, "bytes", DEFAULT_BYTES, MIN_BYTES, MAX_BYTES)?,
        has_target: has_target_text,
    })
}

fn build_anchor_query(
    args: &Map<String, Value>,
    text_key: &str,
    vector_key: &str,
    emb_key: &str,
    candidates: i64,
    limit: i64,
) -> Map<String, Value> {
    let mut query = Map::new();
    query.insert("mode".into(), json!("hybrid"));
    query.insert("candidates".into(), json!(candidates));
    query.insert("limit".into(), json!(limit));
    if let Some(v) = args.get(text_key) {
        query.insert("text".into(), v.clone());
    }
    if let Some(v) = args.get(vector_key) {
        query.insert("vector".into(), v.clone());
    }
    if let Some(v) = args.get(emb_key) {
        query.insert("embedding_id".into(), v.clone());
    }
    query
}

fn anchor_scores(result: &Value) -> Vec<(i64, f64)> {
    result["rows"]
        .as_array()
        .expect("search rows")
        .iter()
        .map(|row| {
            (
                row["id"].as_i64().expect("document ID"),
                row["score"].as_f64().expect("rrf score"),
            )
        })
        .collect()
}

fn ordered_pairs(
    left: &[(i64, f64)],
    right: &[(i64, f64)],
    max_pairs: usize,
) -> Vec<(i64, i64, f64)> {
    let mut scored = Vec::new();
    let mut seen = HashSet::new();
    for &(lid, lscore) in left {
        for &(rid, rscore) in right {
            if lid == rid || !seen.insert((lid, rid)) {
                continue;
            }
            scored.push((lscore + rscore, lid, rid));
        }
    }
    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    scored.truncate(max_pairs);
    scored
        .into_iter()
        .map(|(score, src, dst)| (src, dst, score))
        .collect()
}

fn parse_witness_path(witness: &Value) -> Option<(Vec<i64>, Vec<i64>)> {
    let steps = witness["path"].as_array()?;
    if steps.len() < 2 {
        return None;
    }
    let mut nodes = Vec::with_capacity(steps.len());
    let mut edges = Vec::with_capacity(steps.len() - 1);
    for (idx, step) in steps.iter().enumerate() {
        let pair = step.as_array()?;
        nodes.push(pair.first()?.as_i64()?);
        if idx > 0 {
            edges.push(pair.get(1)?.as_i64()?);
        }
    }
    Some((nodes, edges))
}

impl Adapter {
    pub(super) fn search_semantic_match(
        &self,
        corpus: &Corpus,
        args: &Map<String, Value>,
    ) -> Result<Value> {
        let graph = corpus
            .graph
            .as_ref()
            .filter(|g| g.edge_id.is_some())
            .ok_or_else(|| {
                reject(
                    "preset_unavailable",
                    "semantic_match requires a graph mapping with edge_id",
                )
            })?;
        let params = parse_params(args)?;

        let left_query = build_anchor_query(
            args,
            "text",
            "vector",
            "embedding_id",
            params.candidates,
            params.anchors,
        );
        let left_res = self.search(corpus, &left_query, &mut None)?;
        let left_anchors = anchor_scores(&left_res);

        let right_anchors = if params.has_target {
            let right_query = build_anchor_query(
                args,
                "target_text",
                "target_vector",
                "target_embedding_id",
                params.candidates,
                params.anchors,
            );
            let right_res = self.search(corpus, &right_query, &mut None)?;
            anchor_scores(&right_res)
        } else {
            left_anchors.clone()
        };

        let pairs = ordered_pairs(&left_anchors, &right_anchors, params.max_pairs);
        let mut matches = Vec::new();
        let mut witness_calls = 0usize;
        let mut seen_nodes = HashSet::new();
        let mut rows = Vec::new();

        for &(src, dst, anchor_score) in &pairs {
            if matches.len() >= params.max_matches {
                break;
            }
            witness_calls += 1;
            let wit_args = json!({
                "version": "g2/1",
                "node_type": graph.node_type,
                "edge_type": graph.edge_type,
                "direction": "out",
                "source": src,
                "target": dst,
                "work": params.work,
                "bytes": params.bytes
            });
            let wit = self.witness(corpus, wit_args.as_object().expect("witness object"))?;
            let Some((nodes, edge_ids)) = parse_witness_path(&wit) else {
                continue;
            };
            let hops = nodes.len() - 1;
            if hops > params.max_hops {
                continue;
            }
            for &nid in &nodes {
                if seen_nodes.insert(nid) {
                    rows.push(json!({"id": nid}));
                }
            }
            matches.push(json!({
                "source": src,
                "target": dst,
                "anchor_score": anchor_score,
                "hops": hops,
                "nodes": nodes,
                "edge_ids": edge_ids
            }));
        }

        let truncated = matches.len() >= params.max_matches && witness_calls < pairs.len();
        Ok(json!({
            "preset": "semantic_match",
            "mode": "hybrid",
            "rows": rows,
            "returned": rows.len(),
            "left_anchor_ids": left_anchors.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            "right_anchor_ids": right_anchors.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            "pairs_considered": pairs.len(),
            "witness_calls": witness_calls,
            "matches": matches,
            "truncated": truncated,
            "complete": !truncated,
            "approximation": false,
            "completeness_domain": "bounded_semantic_match_pairs"
        }))
    }
}
