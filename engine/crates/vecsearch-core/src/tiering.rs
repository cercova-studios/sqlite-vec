//! Hot/Cold Tiered Storage (`storage: "tiered"`):
//! - Hot mutable writes live in SQLite WAL (`_docs`, `_vec`, `_fts`, `_facet_*`).
//! - `_optimize` seals immutable hot chunks into binary `.vseg` cold segments via
//!   `ColdSegmentStore` (atomic temp-file + rename) and records the committed
//!   segment ID + zone-map stats inside SQLite's `_cold_segments` table in one
//!   `BEGIN IMMEDIATE` transaction.
//! - Readers inspect `_cold_segments` in their snapshot, prune cold segments via
//!   `ColdSegmentStats`, and merge Hot + Cold top-k results deterministically.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use vecsearch_dsl::{DslError, VectorMetric};

const MAGIC: &[u8; 5] = b"VSEG\x01";
const DEFAULT_CACHE_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Local cold segment scans for one search, including its parallel shard workers.
#[derive(Default)]
pub struct QueryScanRows {
    pub(crate) scanned: AtomicU64,
    pub(crate) known_sparse: AtomicU64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ColdSegmentStats {
    pub segment_id: u64,
    pub row_count: u64,
    pub bytes: u64,
    /// Per-numeric-field `(min, max)` bounds (mirrors C ABI v3 `xStats`).
    pub num_bounds: BTreeMap<String, (f64, f64)>,
    /// Per-keyword-field distinct values (capped at 256 for compact metadata).
    pub kw_values: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct ColdSegmentDoc {
    pub rowid: i64,
    pub doc_id: String,
    pub source_json: Vec<u8>,
    pub vectors: BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OptimizeResult {
    pub acknowledged: bool,
    pub dry_run: bool,
    pub index: String,
    pub sealed_docs: u64,
    pub new_segments: u64,
    pub total_cold_segments: u64,
    pub total_cold_docs: u64,
    pub remaining_hot_docs: u64,
}

pub trait ColdSegmentStore: Send + Sync {
    fn uri(&self) -> &str;
    fn write_segment(
        &self,
        segment_id: u64,
        docs: &[ColdSegmentDoc],
        num_fields: &[String],
        kw_fields: &[String],
    ) -> Result<ColdSegmentStats, DslError>;
    fn read_doc(&self, segment_id: u64, rowid: i64) -> Result<Option<ColdSegmentDoc>, DslError>;
    fn search_knn(
        &self,
        segment_id: u64,
        field: &str,
        query: &[f32],
        metric: VectorMetric,
        k: usize,
        allow_rowids: Option<&HashSet<i64>>,
        tombstones: &HashSet<i64>,
    ) -> Result<Vec<(i64, f64)>, DslError>;
}

struct CachedSegment {
    docs: Vec<ColdSegmentDoc>,
    by_rowid: HashMap<i64, usize>,
    sparse_fields: Vec<String>,
    approx_bytes: usize,
}

impl CachedSegment {
    fn decode(raw: &[u8]) -> Result<Self, DslError> {
        let docs = decode_vseg(raw)?;
        let by_rowid: HashMap<_, _> = docs
            .iter()
            .enumerate()
            .map(|(idx, doc)| (doc.rowid, idx))
            .collect();
        let approx_bytes = size_of::<Self>()
            + size_of::<u64>() * 2 // Cache key and eviction queue entry.
            + docs.capacity() * size_of::<ColdSegmentDoc>()
            + by_rowid.capacity() * (size_of::<(i64, usize)>() + 1)
            + docs.iter().map(decoded_doc_bytes).sum::<usize>();
        Ok(Self {
            docs,
            by_rowid,
            sparse_fields: Vec::new(),
            approx_bytes,
        })
    }

    fn try_l2_top_k(
        &mut self,
        field: &str,
        query: &[f32],
        k: usize,
        counts: Option<&QueryScanRows>,
    ) -> Option<Vec<(i64, f64)>> {
        if k == 0 || k > self.docs.len() / 32 {
            return None;
        }
        if self.sparse_fields.iter().any(|s| s == field) {
            if let Some(counts) = counts {
                counts
                    .known_sparse
                    .fetch_add(self.docs.len() as u64, Ordering::Relaxed);
            }
            return None;
        }
        let mut best = BinaryHeap::with_capacity(k);
        let mut present = 0;
        for doc in &self.docs {
            let Some(vector) = doc.vectors.get(field) else {
                continue;
            };
            present += 1;
            let distance = exact_dist(query, vector, VectorMetric::L2);
            if distance.is_finite() {
                // Nonnegative L2 distances sort by their bits, with row ID breaking ties.
                let key = (distance.to_bits(), doc.rowid);
                if best.len() < k {
                    best.push(key);
                } else if key < *best.peek().unwrap() {
                    *best.peek_mut().unwrap() = key;
                }
            }
        }
        // Cache only fields that occur in the segment; arbitrary absent names cost no space.
        if present > 0 && present < self.docs.len() {
            let old_capacity = self.sparse_fields.capacity();
            let marker = field.to_owned();
            self.approx_bytes += marker.capacity();
            self.sparse_fields.push(marker);
            self.approx_bytes +=
                (self.sparse_fields.capacity() - old_capacity) * size_of::<String>();
        }
        Some(
            best.into_sorted_vec()
                .into_iter()
                .map(|(bits, rowid)| (rowid, 1.0 / (1.0 + f64::from(f32::from_bits(bits)))))
                .collect(),
        )
    }
}

fn decoded_doc_bytes(doc: &ColdSegmentDoc) -> usize {
    // B-tree nodes and hash-table buckets do not expose their allocation
    // sizes. Charge an estimate for tree slots and links in addition to
    // the known capacities of every owned string and payload.
    let tree_bytes = if doc.vectors.is_empty() {
        0
    } else {
        11.max(doc.vectors.len() * 2) * (size_of::<(String, Vec<u8>)>() + size_of::<usize>())
    };
    doc.doc_id.capacity()
        + doc.source_json.capacity()
        + tree_bytes
        + doc
            .vectors
            .iter()
            .map(|(field, bytes)| field.capacity() + bytes.capacity())
            .sum::<usize>()
}

struct SegmentLru {
    entries: HashMap<u64, CachedSegment>,
    order: VecDeque<u64>,
    used_bytes: usize,
    budget_bytes: usize,
}

impl SegmentLru {
    fn new(budget_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            used_bytes: 0,
            budget_bytes,
        }
    }

    fn insert(&mut self, id: u64, seg: CachedSegment) {
        self.make_room(seg.approx_bytes);
        self.used_bytes += seg.approx_bytes;
        self.entries.insert(id, seg);
        self.order.push_back(id);
    }

    fn make_room(&mut self, bytes: usize) {
        while self.used_bytes > self.budget_bytes - bytes {
            let id = self.order.pop_front().expect("charged cache entry");
            self.used_bytes -= self
                .entries
                .remove(&id)
                .expect("queued cache entry")
                .approx_bytes;
        }
    }

    fn access<T>(&mut self, id: u64, use_segment: impl FnOnce(&mut CachedSegment) -> T) -> T {
        let seg = self.entries.get_mut(&id).expect("resident cold segment");
        let before = seg.approx_bytes;
        let result = use_segment(seg);
        if seg.approx_bytes != before {
            let seg = self.entries.remove(&id).expect("resident cold segment");
            self.order.retain(|&entry| entry != id);
            self.used_bytes -= before;
            if seg.approx_bytes <= self.budget_bytes {
                self.insert(id, seg);
            }
        }
        result
    }
}

/// Zero-`protoc` local immutable binary segment store (`.vseg` files with
/// atomic write-and-rename and bounded LRU memory cache).
pub struct LocalColdStore {
    dir: PathBuf,
    uri_str: String,
    cache: Mutex<SegmentLru>,
}

impl LocalColdStore {
    pub fn open(
        dir: impl AsRef<Path>,
        cache_budget_bytes: Option<usize>,
    ) -> Result<Self, DslError> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir).map_err(|e| DslError::Storage {
            reason: format!("create cold store dir {}: {e}", dir.display()),
        })?;
        let uri_str = dir.to_string_lossy().to_string();
        Ok(Self {
            dir,
            uri_str,
            cache: Mutex::new(SegmentLru::new(
                cache_budget_bytes.unwrap_or(DEFAULT_CACHE_BUDGET_BYTES),
            )),
        })
    }

    pub fn segment_path(&self, segment_id: u64) -> PathBuf {
        self.dir.join(format!("seg-{segment_id:08}.vseg"))
    }

    pub fn cached_bytes(&self) -> usize {
        self.cache.lock().expect("cold cache lock").used_bytes
    }

    fn with_segment<T>(
        &self,
        segment_id: u64,
        use_segment: impl FnOnce(&mut CachedSegment) -> T,
    ) -> Result<T, DslError> {
        {
            let mut guard = self.cache.lock().expect("cold cache lock");
            if guard.entries.contains_key(&segment_id) {
                return Ok(guard.access(segment_id, use_segment));
            }
        }
        let path = self.segment_path(segment_id);
        let raw = fs::read(&path).map_err(|e| DslError::Storage {
            reason: format!("read cold segment {}: {e}", path.display()),
        })?;
        let mut segment = CachedSegment::decode(&raw)?;
        drop(raw);
        let mut guard = self.cache.lock().expect("cold cache lock");
        // Recheck after I/O. A concurrent reader may already have admitted it.
        if guard.entries.contains_key(&segment_id) {
            return Ok(guard.access(segment_id, use_segment));
        }
        // Run against an oversized segment without displacing resident entries.
        if segment.approx_bytes > guard.budget_bytes {
            drop(guard);
            return Ok(use_segment(&mut segment));
        }
        let result = use_segment(&mut segment);
        if segment.approx_bytes <= guard.budget_bytes {
            guard.insert(segment_id, segment);
        }
        Ok(result)
    }
}

fn encode_vseg(stats: &ColdSegmentStats, docs: &[ColdSegmentDoc]) -> Vec<u8> {
    let stats_bytes = serde_json::to_vec(stats).expect("serialize ColdSegmentStats");
    let mut buf = Vec::with_capacity(stats_bytes.len() + docs.len() * 128 + 32);
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&(stats_bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(&stats_bytes);
    buf.extend_from_slice(&(docs.len() as u32).to_le_bytes());
    for d in docs {
        buf.extend_from_slice(&d.rowid.to_le_bytes());
        let id_bytes = d.doc_id.as_bytes();
        buf.extend_from_slice(&(id_bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(id_bytes);
        buf.extend_from_slice(&(d.source_json.len() as u32).to_le_bytes());
        buf.extend_from_slice(&d.source_json);
        buf.extend_from_slice(&(d.vectors.len() as u16).to_le_bytes());
        for (field, vbytes) in &d.vectors {
            let fb = field.as_bytes();
            buf.extend_from_slice(&(fb.len() as u16).to_le_bytes());
            buf.extend_from_slice(fb);
            buf.extend_from_slice(&(vbytes.len() as u32).to_le_bytes());
            buf.extend_from_slice(vbytes);
        }
    }
    buf
}

fn read_array<const N: usize>(
    raw: &[u8],
    pos: &mut usize,
    label: &str,
) -> Result<[u8; N], DslError> {
    if *pos + N > raw.len() {
        return Err(DslError::Storage {
            reason: format!("truncated cold segment ({label})"),
        });
    }
    let arr: [u8; N] = raw[*pos..*pos + N].try_into().unwrap();
    *pos += N;
    Ok(arr)
}

fn read_u16(raw: &[u8], pos: &mut usize) -> Result<u16, DslError> {
    Ok(u16::from_le_bytes(read_array(raw, pos, "u16")?))
}

fn read_u32(raw: &[u8], pos: &mut usize) -> Result<u32, DslError> {
    Ok(u32::from_le_bytes(read_array(raw, pos, "u32")?))
}

fn read_i64(raw: &[u8], pos: &mut usize) -> Result<i64, DslError> {
    Ok(i64::from_le_bytes(read_array(raw, pos, "i64")?))
}

fn read_slice<'a>(raw: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8], DslError> {
    if *pos + len > raw.len() {
        return Err(DslError::Storage {
            reason: "truncated cold segment payload".into(),
        });
    }
    let s = &raw[*pos..*pos + len];
    *pos += len;
    Ok(s)
}

fn decode_vseg(raw: &[u8]) -> Result<Vec<ColdSegmentDoc>, DslError> {
    if raw.len() < MAGIC.len() || &raw[..MAGIC.len()] != MAGIC {
        return Err(DslError::Storage {
            reason: "invalid cold segment magic header".into(),
        });
    }
    let mut pos = MAGIC.len();
    let stats_len = read_u32(raw, &mut pos)? as usize;
    let _stats_slice = read_slice(raw, &mut pos, stats_len)?;
    let n_docs = read_u32(raw, &mut pos)? as usize;
    let mut docs = Vec::with_capacity(n_docs);
    for _ in 0..n_docs {
        let rowid = read_i64(raw, &mut pos)?;
        let id_len = read_u32(raw, &mut pos)? as usize;
        let doc_id =
            String::from_utf8(read_slice(raw, &mut pos, id_len)?.to_vec()).map_err(|e| {
                DslError::Storage {
                    reason: format!("corrupt cold doc_id UTF-8: {e}"),
                }
            })?;
        let src_len = read_u32(raw, &mut pos)? as usize;
        let source_json = read_slice(raw, &mut pos, src_len)?.to_vec();
        let n_vecs = read_u16(raw, &mut pos)? as usize;
        let mut vectors = BTreeMap::new();
        for _ in 0..n_vecs {
            let flen = read_u16(raw, &mut pos)? as usize;
            let field =
                String::from_utf8(read_slice(raw, &mut pos, flen)?.to_vec()).map_err(|e| {
                    DslError::Storage {
                        reason: format!("corrupt cold field UTF-8: {e}"),
                    }
                })?;
            let vlen = read_u32(raw, &mut pos)? as usize;
            let vbytes = read_slice(raw, &mut pos, vlen)?.to_vec();
            vectors.insert(field, vbytes);
        }
        docs.push(ColdSegmentDoc {
            rowid,
            doc_id,
            source_json,
            vectors,
        });
    }
    Ok(docs)
}

fn exact_dist(a: &[f32], b_bytes: &[u8], metric: VectorMetric) -> f32 {
    if a.len() * 4 != b_bytes.len() {
        return f32::MAX;
    }
    match metric {
        VectorMetric::Cosine => {
            let mut dot = 0.0f32;
            let mut na = 0.0f32;
            let mut nb = 0.0f32;
            for (i, &av) in a.iter().enumerate() {
                let bv = f32::from_le_bytes(b_bytes[i * 4..i * 4 + 4].try_into().unwrap());
                dot += av * bv;
                na += av * av;
                nb += bv * bv;
            }
            let denom = (na * nb).sqrt();
            if denom == 0.0 {
                1.0
            } else {
                (1.0 - dot / denom).max(0.0)
            }
        }
        VectorMetric::L2 | VectorMetric::InnerProduct => {
            let mut sum = 0.0f32;
            for (i, &av) in a.iter().enumerate() {
                let bv = f32::from_le_bytes(b_bytes[i * 4..i * 4 + 4].try_into().unwrap());
                let diff = av - bv;
                sum += diff * diff;
            }
            sum.sqrt()
        }
    }
}

impl ColdSegmentStore for LocalColdStore {
    fn uri(&self) -> &str {
        &self.uri_str
    }

    fn write_segment(
        &self,
        segment_id: u64,
        docs: &[ColdSegmentDoc],
        num_fields: &[String],
        kw_fields: &[String],
    ) -> Result<ColdSegmentStats, DslError> {
        let mut num_bounds: BTreeMap<String, (f64, f64)> = BTreeMap::new();
        let mut kw_sets: BTreeMap<String, HashSet<String>> = BTreeMap::new();

        for d in docs {
            if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&d.source_json) {
                for nf in num_fields {
                    if let Some(v) = obj.get(nf).and_then(Value::as_f64) {
                        if v.is_finite() {
                            num_bounds
                                .entry(nf.clone())
                                .and_modify(|(mn, mx)| {
                                    *mn = mn.min(v);
                                    *mx = mx.max(v);
                                })
                                .or_insert((v, v));
                        }
                    }
                }
                for kf in kw_fields {
                    if let Some(val) = obj.get(kf) {
                        let s = match val {
                            Value::String(st) => Some(st.clone()),
                            Value::Bool(b) => Some(b.to_string()),
                            _ => None,
                        };
                        if let Some(term) = s {
                            let set = kw_sets.entry(kf.clone()).or_default();
                            if set.len() < 256 {
                                set.insert(term);
                            }
                        }
                    }
                }
            }
        }

        let kw_values: BTreeMap<String, Vec<String>> = kw_sets
            .into_iter()
            .map(|(k, set)| {
                let mut v: Vec<String> = set.into_iter().collect();
                v.sort();
                (k, v)
            })
            .collect();

        let mut stats = ColdSegmentStats {
            segment_id,
            row_count: docs.len() as u64,
            bytes: 0,
            num_bounds,
            kw_values,
        };
        let encoded = encode_vseg(&stats, docs);
        stats.bytes = encoded.len() as u64;
        // Re-encode with exact byte count recorded in header.
        let final_bytes = encode_vseg(&stats, docs);

        // Atomic write via temp file + rename so crash never produces partial segment.
        let final_path = self.segment_path(segment_id);
        let tmp_path = self.dir.join(format!("seg-{segment_id:08}.vseg.tmp"));
        {
            let mut f = fs::File::create(&tmp_path).map_err(|e| DslError::Storage {
                reason: format!("create temp segment {}: {e}", tmp_path.display()),
            })?;
            f.write_all(&final_bytes).map_err(|e| DslError::Storage {
                reason: format!("write temp segment: {e}"),
            })?;
            f.sync_all().map_err(|e| DslError::Storage {
                reason: format!("fsync temp segment: {e}"),
            })?;
        }
        fs::rename(&tmp_path, &final_path).map_err(|e| DslError::Storage {
            reason: format!("rename cold segment {}: {e}", final_path.display()),
        })?;
        Ok(stats)
    }

    fn read_doc(&self, segment_id: u64, rowid: i64) -> Result<Option<ColdSegmentDoc>, DslError> {
        self.with_segment(segment_id, |seg| {
            seg.by_rowid.get(&rowid).map(|&idx| seg.docs[idx].clone())
        })
    }

    fn search_knn(
        &self,
        segment_id: u64,
        field: &str,
        query: &[f32],
        metric: VectorMetric,
        k: usize,
        allow_rowids: Option<&HashSet<i64>>,
        tombstones: &HashSet<i64>,
    ) -> Result<Vec<(i64, f64)>, DslError> {
        self.search_knn_counted(
            segment_id,
            field,
            query,
            metric,
            k,
            allow_rowids,
            tombstones,
            None,
        )
    }
}

impl LocalColdStore {
    pub(crate) fn search_knn_counted(
        &self,
        segment_id: u64,
        field: &str,
        query: &[f32],
        metric: VectorMetric,
        k: usize,
        allow_rowids: Option<&HashSet<i64>>,
        tombstones: &HashSet<i64>,
        counts: Option<&QueryScanRows>,
    ) -> Result<Vec<(i64, f64)>, DslError> {
        self.with_segment(segment_id, |seg| {
            if let Some(counts) = counts {
                counts
                    .scanned
                    .fetch_add(seg.docs.len() as u64, Ordering::Relaxed);
            }
            if metric == VectorMetric::L2 && allow_rowids.is_none() && tombstones.is_empty() {
                if let Some(hits) = seg.try_l2_top_k(field, query, k, counts) {
                    return hits;
                }
            }
            let mut scored: Vec<(i64, f32)> = Vec::new();
            for doc in &seg.docs {
                if tombstones.contains(&doc.rowid) {
                    continue;
                }
                if allow_rowids.is_some_and(|a| !a.contains(&doc.rowid)) {
                    continue;
                }
                if let Some(vbytes) = doc.vectors.get(field) {
                    let d = exact_dist(query, vbytes, metric);
                    if d.is_finite() {
                        scored.push((doc.rowid, d));
                    }
                }
            }
            scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            scored.truncate(k);
            scored
                .into_iter()
                .map(|(rid, d)| (rid, 1.0 / (1.0 + (d as f64).max(0.0))))
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn vec_bytes(vals: &[f32]) -> Vec<u8> {
        vals.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn cold_l2_heap_preserves_ties_and_only_checks_density_for_small_unfiltered_k() {
        let dir = tempdir().unwrap();
        let store = LocalColdStore::open(dir.path(), None).unwrap();
        for (id, n) in [(1, 96), (2, 128)] {
            let docs: Vec<_> = (0..n)
                .rev()
                .map(|rowid| {
                    let mut vectors =
                        BTreeMap::from([("dense".into(), vec_bytes(&[(rowid % 2) as f32]))]);
                    if rowid != 0 && rowid != n - 3 && !(id == 1 && rowid == n - 1) {
                        vectors.insert("partial".into(), vec_bytes(&[1.0]));
                    }
                    ColdSegmentDoc {
                        rowid,
                        doc_id: rowid.to_string(),
                        source_json: b"{}".to_vec(),
                        vectors,
                    }
                })
                .collect();
            store.write_segment(id, &docs, &[], &[]).unwrap();
            let all = (0..n).collect();
            let empty = HashSet::new();
            let search = |field, metric, k, filter, deleted| {
                store
                    .search_knn(id, field, &[0.0], metric, k, filter, deleted)
                    .unwrap()
            };
            let cutoff = n as usize / 32;
            for k in [0, 1, cutoff, cutoff + 1] {
                let hits = search("dense", VectorMetric::L2, k, None, &empty);
                assert_eq!(
                    hits,
                    (0..k as i64).map(|i| (2 * i, 1.0)).collect::<Vec<_>>()
                );
                let mut cache = store.cache.lock().unwrap();
                assert_eq!(
                    cache
                        .entries
                        .get_mut(&id)
                        .unwrap()
                        .try_l2_top_k("dense", &[0.0], k, None)
                        .is_some(),
                    k > 0 && k <= cutoff
                );
            }
            let deleted = HashSet::from([2]);
            for (metric, k, filter, tombstones) in [
                (VectorMetric::L2, cutoff + 1, None, &empty),
                (VectorMetric::Cosine, 1, None, &empty),
                (VectorMetric::InnerProduct, 1, None, &empty),
                (VectorMetric::L2, 1, Some(&all), &empty),
                (VectorMetric::L2, 1, None, &deleted),
            ] {
                search("partial", metric, k, filter, tombstones);
            }
            assert!(search("absent", VectorMetric::L2, 1, None, &empty).is_empty());
            assert!(
                store.cache.lock().unwrap().entries[&id]
                    .sparse_fields
                    .is_empty()
            );
            let expected = vec![(1, 0.5), (2, 0.5)];
            let before_marker = store.cached_bytes();
            assert_eq!(
                search("partial", VectorMetric::L2, 2, None, &empty),
                expected
            );
            let after_marker = store.cached_bytes();
            assert!(after_marker > before_marker);
            {
                let cache = store.cache.lock().unwrap();
                assert_eq!(cache.entries[&id].sparse_fields, ["partial"]);
            }
            assert_eq!(
                search("partial", VectorMetric::L2, 2, None, &empty),
                expected
            );
            assert_eq!(store.cached_bytes(), after_marker);
        }
    }

    #[test]
    fn concurrent_reads_and_searches_survive_segment_eviction() {
        let dir = tempdir().unwrap();
        let store = LocalColdStore::open(dir.path(), None).unwrap();
        for id in 1..=2 {
            let docs = (0..64)
                .map(|i| {
                    let rowid = id as i64 * 100 + i;
                    ColdSegmentDoc {
                        rowid,
                        doc_id: rowid.to_string(),
                        source_json: b"{}".to_vec(),
                        vectors: BTreeMap::from([("v".into(), vec_bytes(&[i as f32]))]),
                    }
                })
                .collect::<Vec<_>>();
            store.write_segment(id, &docs, &[], &[]).unwrap();
        }
        // Fit either decoded segment, but force eviction when switching.
        let first = CachedSegment::decode(&fs::read(store.segment_path(1)).unwrap()).unwrap();
        let second = CachedSegment::decode(&fs::read(store.segment_path(2)).unwrap()).unwrap();
        let budget = first.approx_bytes.max(second.approx_bytes);
        let store = LocalColdStore::open(dir.path(), Some(budget)).unwrap();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let (store, start) = (&store, &start);
                scope.spawn(move || {
                    start.wait();
                    for step in 0..64 {
                        let id = 1 + (step + worker) % 2;
                        let rowid = id as i64 * 100;
                        let doc = store.read_doc(id, rowid).unwrap().unwrap();
                        assert_eq!(doc.rowid, rowid);
                        let hits = store
                            .search_knn(id, "v", &[0.0], VectorMetric::L2, 1, None, &HashSet::new())
                            .unwrap();
                        assert_eq!(hits, [(rowid, 1.0)]);
                    }
                });
            }
        });
        assert_eq!(store.cache.lock().unwrap().entries.len(), 1);
    }

    #[test]
    fn oversized_decoded_segment_serves_reads_without_evicting_resident_segment() {
        let dir = tempdir().unwrap();
        let writer = LocalColdStore::open(dir.path(), None).unwrap();
        let doc = |rowid| ColdSegmentDoc {
            rowid,
            doc_id: rowid.to_string(),
            source_json: b"{}".to_vec(),
            vectors: BTreeMap::from([("v".into(), vec_bytes(&[rowid as f32]))]),
        };
        writer.write_segment(1, &[doc(1)], &[], &[]).unwrap();
        let docs: Vec<_> = (2..66).map(doc).collect();
        let stats = writer.write_segment(2, &docs, &[], &[]).unwrap();
        // The larger segment fits as encoded bytes, but its decoded layout
        // and lookup index exceed the same budget.
        let store = LocalColdStore::open(dir.path(), Some(stats.bytes as usize)).unwrap();
        assert!(store.read_doc(1, 1).unwrap().is_some());
        let resident = store.cached_bytes();
        assert!(resident > fs::metadata(store.segment_path(1)).unwrap().len() as usize);
        assert_eq!(store.read_doc(2, 2).unwrap().unwrap().doc_id, "2");
        assert_eq!(
            store
                .search_knn(2, "v", &[2.0], VectorMetric::L2, 1, None, &HashSet::new())
                .unwrap(),
            [(2, 1.0)]
        );
        assert_eq!(store.cached_bytes(), resident);
        let cache = store.cache.lock().unwrap();
        assert!(cache.entries.contains_key(&1));
        assert!(!cache.entries.contains_key(&2));
    }

    #[test]
    fn local_cold_store_lru_eviction_and_tombstone_filtering() {
        let dir = tempdir().unwrap();
        // Tiny budget so only ~1 segment fits in cache at a time.
        let store = LocalColdStore::open(dir.path(), Some(2_000)).unwrap();

        let make_doc = |rowid: i64, tag: &str, price: f64, v: [f32; 4]| {
            let mut vectors = BTreeMap::new();
            vectors.insert("emb".to_string(), vec_bytes(&v));
            ColdSegmentDoc {
                rowid,
                doc_id: format!("doc-{rowid}"),
                source_json: format!(
                    r#"{{"tag":"{tag}","price":{price},"pad":"{}"}}"#,
                    "x".repeat(120)
                )
                .into_bytes(),
                vectors,
            }
        };

        let s1 = store
            .write_segment(
                1,
                &[
                    make_doc(1, "books", 12.5, [1.0, 0.0, 0.0, 0.0]),
                    make_doc(2, "books", 25.0, [0.8, 0.2, 0.0, 0.0]),
                ],
                &["price".to_string()],
                &["tag".to_string()],
            )
            .unwrap();
        assert_eq!(s1.row_count, 2);
        assert_eq!(s1.num_bounds.get("price"), Some(&(12.5, 25.0)));
        assert_eq!(s1.kw_values.get("tag"), Some(&vec!["books".to_string()]));

        let s2 = store
            .write_segment(
                2,
                &[
                    make_doc(3, "essays", 50.0, [0.0, 1.0, 0.0, 0.0]),
                    make_doc(4, "essays", 75.0, [0.0, 0.9, 0.1, 0.0]),
                ],
                &["price".to_string()],
                &["tag".to_string()],
            )
            .unwrap();
        assert_eq!(s2.row_count, 2);

        // Loading segment 2 evicts segment 1 to honor the decoded budget.
        assert!(store.read_doc(1, 1).unwrap().is_some());
        let after_s1 = store.cached_bytes();
        assert!(after_s1 > 0);
        assert!(store.read_doc(2, 3).unwrap().is_some());
        assert!(store.cached_bytes() <= 2_000);
        assert!(!store.cache.lock().unwrap().entries.contains_key(&1));
        assert!(store.cache.lock().unwrap().entries.contains_key(&2));

        // Tombstone doc 1 and verify search_knn skips it and honors allowlist.
        let mut tombstones = HashSet::new();
        tombstones.insert(1);
        let hits = store
            .search_knn(
                1,
                "emb",
                &[1.0, 0.0, 0.0, 0.0],
                VectorMetric::L2,
                5,
                None,
                &tombstones,
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, 2);

        let mut allow = HashSet::new();
        allow.insert(4);
        let filtered = store
            .search_knn(
                2,
                "emb",
                &[0.0, 1.0, 0.0, 0.0],
                VectorMetric::L2,
                5,
                Some(&allow),
                &HashSet::new(),
            )
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].0, 4);
    }
}
