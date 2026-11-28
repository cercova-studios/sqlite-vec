use std::collections::HashMap;
use vecsearch_dsl::VectorMetric;

/// Exact vector distance matching `sqlite-vec`'s `vec0` definitions:
/// - `Cosine`: `1.0 - dot(a, b) / (||a|| * ||b||)` clamped to `>= 0.0` (1.0 on zero norm)
/// - `L2`: Euclidean L2 distance
/// - `InnerProduct`: `-dot(a, b)` (smaller is closer)
pub fn exact_distance_f32(a: &[f32], b: &[f32], metric: VectorMetric) -> f32 {
    if a.len() != b.len() {
        return f32::MAX;
    }
    match metric {
        VectorMetric::Cosine => {
            let mut dot = 0.0f64;
            let mut na = 0.0f64;
            let mut nb = 0.0f64;
            for (&av, &bv) in a.iter().zip(b.iter()) {
                let af = av as f64;
                let bf = bv as f64;
                dot += af * bf;
                na += af * af;
                nb += bf * bf;
            }
            let denom = (na * nb).sqrt();
            if denom == 0.0 {
                1.0
            } else {
                (1.0 - dot / denom).max(0.0) as f32
            }
        }
        VectorMetric::L2 => {
            let mut sum = 0.0f64;
            for (&av, &bv) in a.iter().zip(b.iter()) {
                let diff = (av as f64) - (bv as f64);
                sum += diff * diff;
            }
            sum.sqrt() as f32
        }
        VectorMetric::InnerProduct => {
            let mut dot = 0.0f64;
            for (&av, &bv) in a.iter().zip(b.iter()) {
                dot += (av as f64) * (bv as f64);
            }
            (-dot) as f32
        }
    }
}

/// Exact distance from a float32 query slice to packed little-endian float32 bytes.
pub fn exact_distance(a: &[f32], b_bytes: &[u8], metric: VectorMetric) -> f32 {
    if a.len() * 4 != b_bytes.len() {
        return f32::MAX;
    }
    match metric {
        VectorMetric::Cosine => {
            let mut dot = 0.0f64;
            let mut na = 0.0f64;
            let mut nb = 0.0f64;
            for (i, &av) in a.iter().enumerate() {
                let bv = f32::from_le_bytes(b_bytes[i * 4..i * 4 + 4].try_into().unwrap());
                let af = av as f64;
                let bf = bv as f64;
                dot += af * bf;
                na += af * af;
                nb += bf * bf;
            }
            let denom = (na * nb).sqrt();
            if denom == 0.0 {
                1.0
            } else {
                (1.0 - dot / denom).max(0.0) as f32
            }
        }
        VectorMetric::L2 => {
            let mut sum = 0.0f64;
            for (i, &av) in a.iter().enumerate() {
                let bv = f32::from_le_bytes(b_bytes[i * 4..i * 4 + 4].try_into().unwrap());
                let diff = (av as f64) - (bv as f64);
                sum += diff * diff;
            }
            sum.sqrt() as f32
        }
        VectorMetric::InnerProduct => {
            let mut dot = 0.0f64;
            for (i, &av) in a.iter().enumerate() {
                let bv = f32::from_le_bytes(b_bytes[i * 4..i * 4 + 4].try_into().unwrap());
                dot += (av as f64) * (bv as f64);
            }
            (-dot) as f32
        }
    }
}

/// Symmetric per-vector scalar int8 quantization (`scale = max(|v|) / 127.0`).
/// Shrinks 384-dim float32 vectors ~4x (1,536 B -> 388 B) with tiny cosine drift.
pub fn quantize_vec_int8(v: &[f32]) -> (f32, Vec<i8>) {
    let max_abs = v.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
    if max_abs == 0.0 || !max_abs.is_finite() {
        return (0.0, vec![0i8; v.len()]);
    }
    let scale = max_abs / 127.0;
    let inv = 127.0 / max_abs;
    let q = v
        .iter()
        .map(|&x| (x * inv).round().clamp(-127.0, 127.0) as i8)
        .collect();
    (scale, q)
}

/// Exact distance from a float32 query slice to a symmetric-int8 quantized vector
/// `(scale, q_bytes)` without allocating a temporary float32 vector.
pub fn exact_distance_int8(a: &[f32], q: &[i8], scale: f32, metric: VectorMetric) -> f32 {
    if a.len() != q.len() {
        return f32::MAX;
    }
    let sf = scale as f64;
    match metric {
        VectorMetric::Cosine => {
            if sf == 0.0 {
                return 1.0;
            }
            // Positive scalar `sf` cancels from dot / (||a|| * ||sf*q||).
            let mut dot = 0.0f64;
            let mut na = 0.0f64;
            let mut nq = 0.0f64;
            for (&av, &qv) in a.iter().zip(q.iter()) {
                let af = av as f64;
                let qf = qv as f64;
                dot += af * qf;
                na += af * af;
                nq += qf * qf;
            }
            let denom = (na * nq).sqrt();
            if denom == 0.0 {
                1.0
            } else {
                (1.0 - dot / denom).max(0.0) as f32
            }
        }
        VectorMetric::L2 => {
            let mut sum = 0.0f64;
            for (&av, &qv) in a.iter().zip(q.iter()) {
                let diff = (av as f64) - (qv as f64) * sf;
                sum += diff * diff;
            }
            sum.sqrt() as f32
        }
        VectorMetric::InnerProduct => {
            let mut dot = 0.0f64;
            for (&av, &qv) in a.iter().zip(q.iter()) {
                dot += (av as f64) * (qv as f64) * sf;
            }
            (-dot) as f32
        }
    }
}

/// Monotonic distance-to-score mapping shared across native `vec0` and WASM snapshots.
pub fn distance_to_score(distance: f64) -> f64 {
    1.0 / (1.0 + distance.max(0.0))
}

/// Evaluate optional `max_distance` and `min_similarity` cutoffs consistently across
/// native SQLite (`LocalShard`) and browser worker (`SnapshotReader`).
///
/// For `VectorMetric::Cosine`, `cosine_similarity = 1.0 - cosine_distance`, so
/// `min_similarity` enforces `1.0 - distance >= min_similarity` (with tiny f32 epsilon
/// tolerance `1e-6` so exact boundary ties behave identically across native & WASM).
pub fn passes_vector_cutoff(
    distance: f64,
    metric: VectorMetric,
    max_distance: Option<f64>,
    min_similarity: Option<f64>,
) -> bool {
    if !distance.is_finite() {
        return false;
    }
    const EPS: f64 = 1e-6;
    if let Some(max_d) = max_distance {
        if distance > max_d + EPS {
            return false;
        }
    }
    if let Some(min_sim) = min_similarity {
        let sim = match metric {
            VectorMetric::Cosine => 1.0 - distance,
            VectorMetric::InnerProduct => -distance,
            VectorMetric::L2 => distance_to_score(distance),
        };
        if sim + EPS < min_sim {
            return false;
        }
    }
    true
}

/// Canonical deterministic tie-breaking: `(score DESC, doc_id ASC)`.
pub fn sort_scored_ids(scored: &mut [(String, f64)]) {
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
}

/// Reciprocal Rank Fusion over document-ID ranked lists with canonical
/// `(score DESC, doc_id ASC)` tie-breaking.
pub fn fuse_rrf(
    branches: &[Vec<(String, f64)>],
    rrf_k: f64,
    weights: Option<&[f64]>,
) -> Vec<(String, f64)> {
    let mut fused: HashMap<String, f64> = HashMap::new();
    for (idx, rows) in branches.iter().enumerate() {
        let w = weights
            .and_then(|ws| ws.get(idx).copied())
            .unwrap_or(1.0);
        for (rank, (id, _)) in rows.iter().enumerate() {
            *fused.entry(id.clone()).or_insert(0.0) += w / (rrf_k + (rank as f64 + 1.0));
        }
    }
    let mut out: Vec<(String, f64)> = fused.into_iter().collect();
    sort_scored_ids(&mut out);
    out
}

/// Reciprocal Rank Fusion over SQLite rowid ranked lists (`(score DESC, rowid ASC)`),
/// keeping the exact RRF formula in one place.
pub fn fuse_rrf_i64(
    branches: &[Vec<(i64, f64)>],
    rrf_k: f64,
    weights: Option<&[f64]>,
) -> Vec<(i64, f64)> {
    let mut fused: HashMap<i64, f64> = HashMap::new();
    for (idx, rows) in branches.iter().enumerate() {
        let w = weights
            .and_then(|ws| ws.get(idx).copied())
            .unwrap_or(1.0);
        for (rank, (rid, _)) in rows.iter().enumerate() {
            *fused.entry(*rid).or_insert(0.0) += w / (rrf_k + (rank as f64 + 1.0));
        }
    }
    let mut out: Vec<(i64, f64)> = fused.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}
