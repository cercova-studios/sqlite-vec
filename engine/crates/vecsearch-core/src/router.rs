use crate::models::ModelRegistry;
use crate::shard::{LocalShard, UndoPlan};
use crate::tiering::OptimizeResult;
use crate::transport::{BinaryDocOp, ShardTransport};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, atomic::AtomicBool};
use std::time::Instant;
use vecsearch_dsl::{
    AggBucket, AggResult, AggSpec, BulkAction, BulkItemResult, BulkOp, BulkResponse,
    CreateIndexRequest, DslError, Hit, HitsMeta, IndexInfo, Query, RangeBound, RoutingPolicy,
    SearchRequest, SearchResponse, ShardStats, SortOrder, SortSpec, StrategyMeta, TotalHits,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RouterManifest {
    index: String,
    request: CreateIndexRequest,
}

enum ShardBackend {
    Single(Arc<LocalShard>),
    Sharded {
        dir: PathBuf,
        request: CreateIndexRequest,
        models: Arc<ModelRegistry>,
        shards: RwLock<BTreeMap<String, Arc<dyn ShardTransport>>>,
        local_shards: RwLock<BTreeMap<String, Arc<LocalShard>>>,
    },
}

pub struct ShardRouter {
    index: String,
    backend: ShardBackend,
}

fn fnv1a64(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn sanitize_shard_key(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "default".to_string()
    } else if out.len() > 48 {
        format!("{}_{:016x}", &out[..31], fnv1a64(raw))
    } else {
        out
    }
}

fn effective_routing_field(req: &CreateIndexRequest) -> &str {
    req.settings
        .routing_field
        .as_deref()
        .unwrap_or(match req.settings.routing {
            RoutingPolicy::Tenant => "tenant",
            RoutingPolicy::Time => "timestamp",
            RoutingPolicy::Hash => "_id",
        })
}

fn effective_bucket_secs(req: &CreateIndexRequest) -> i64 {
    req.settings.time_bucket_secs.unwrap_or(86_400).max(1)
}

impl ShardRouter {
    pub fn create(
        index: &str,
        data_dir: &Path,
        req: &CreateIndexRequest,
        models: Arc<ModelRegistry>,
    ) -> Result<Self, DslError> {
        let is_multi = req.settings.number_of_shards > 1
            || req.settings.routing != RoutingPolicy::Hash;

        if !is_multi {
            let path = data_dir.join(format!("{index}.db"));
            if path.exists() {
                return Err(DslError::IndexAlreadyExists {
                    index: index.to_string(),
                });
            }
            let shard = Arc::new(LocalShard::create(index, &path, req, models)?);
            return Ok(Self {
                index: index.to_string(),
                backend: ShardBackend::Single(shard),
            });
        }

        let dir = data_dir.join(index);
        if dir.exists() {
            return Err(DslError::IndexAlreadyExists {
                index: index.to_string(),
            });
        }
        fs::create_dir_all(&dir).map_err(|e| DslError::Storage {
            reason: format!("create shard dir {}: {e}", dir.display()),
        })?;

        let manifest = RouterManifest {
            index: index.to_string(),
            request: req.clone(),
        };
        fs::write(
            dir.join("_router.json"),
            serde_json::to_string_pretty(&manifest).expect("serialize manifest"),
        )
        .map_err(|e| DslError::Storage {
            reason: format!("write _router.json: {e}"),
        })?;

        let mut map: BTreeMap<String, Arc<dyn ShardTransport>> = BTreeMap::new();
        let mut locals: BTreeMap<String, Arc<LocalShard>> = BTreeMap::new();

        // Hash routing pre-creates fixed shards 0..N; Tenant/Time create shards lazily on write.
        if req.settings.routing == RoutingPolicy::Hash {
            for i in 0..req.settings.number_of_shards {
                let key = format!("shard-{i}");
                let path = dir.join(format!("{key}.db"));
                let mut shard_req = req.clone();
                shard_req.settings.number_of_shards = 1;
                let s = Arc::new(LocalShard::create(index, &path, &shard_req, models.clone())?);
                locals.insert(key.clone(), s.clone());
                map.insert(key, s);
            }
        }

        Ok(Self {
            index: index.to_string(),
            backend: ShardBackend::Sharded {
                dir,
                request: req.clone(),
                models,
                shards: RwLock::new(map),
                local_shards: RwLock::new(locals),
            },
        })
    }

    pub fn open_single(
        index: &str,
        db_path: &Path,
        models: Arc<ModelRegistry>,
    ) -> Result<Self, DslError> {
        let shard = Arc::new(LocalShard::open(index, db_path, models)?);
        Ok(Self {
            index: index.to_string(),
            backend: ShardBackend::Single(shard),
        })
    }

    pub fn open_sharded(
        index: &str,
        dir: &Path,
        models: Arc<ModelRegistry>,
    ) -> Result<Self, DslError> {
        let raw = fs::read_to_string(dir.join("_router.json")).map_err(|e| DslError::Storage {
            reason: format!("read _router.json: {e}"),
        })?;
        let manifest: RouterManifest = serde_json::from_str(&raw).map_err(|e| DslError::Storage {
            reason: format!("parse _router.json: {e}"),
        })?;

        let mut map: BTreeMap<String, Arc<dyn ShardTransport>> = BTreeMap::new();
        let mut locals: BTreeMap<String, Arc<LocalShard>> = BTreeMap::new();
        let entries = fs::read_dir(dir).map_err(|e| DslError::Storage {
            reason: e.to_string(),
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| DslError::Storage {
                reason: e.to_string(),
            })?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("db") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let s = Arc::new(LocalShard::open(index, &path, models.clone())?);
                    locals.insert(stem.to_string(), s.clone());
                    map.insert(stem.to_string(), s);
                }
            }
        }

        Ok(Self {
            index: index.to_string(),
            backend: ShardBackend::Sharded {
                dir: dir.to_path_buf(),
                request: manifest.request,
                models,
                shards: RwLock::new(map),
                local_shards: RwLock::new(locals),
            },
        })
    }

    /// Construct an in-memory router over arbitrary `ShardTransport`s (local or remote gRPC).
    pub fn from_transports(
        index: impl Into<String>,
        request: CreateIndexRequest,
        transports: BTreeMap<String, Arc<dyn ShardTransport>>,
    ) -> Self {
        Self {
            index: index.into(),
            backend: ShardBackend::Sharded {
                dir: PathBuf::new(),
                request,
                models: Arc::new(ModelRegistry::new()),
                shards: RwLock::new(transports),
                local_shards: RwLock::new(BTreeMap::new()),
            },
        }
    }

    pub fn remove_files(&self, data_dir: &Path) {
        match &self.backend {
            ShardBackend::Single(_) => {
                for suffix in ["", "-wal", "-shm"] {
                    let p = data_dir.join(format!("{}.db{suffix}", self.index));
                    if p.exists() {
                        let _ = fs::remove_file(p);
                    }
                }
                let cold = data_dir.join(format!("{}.db.cold", self.index));
                if cold.exists() {
                    let _ = fs::remove_dir_all(cold);
                }
            }
            ShardBackend::Sharded { dir, .. } => {
                if !dir.as_os_str().is_empty() && dir.exists() {
                    let _ = fs::remove_dir_all(dir);
                }
            }
        }
    }

    pub fn shard_keys(&self) -> Vec<String> {
        match &self.backend {
            ShardBackend::Single(_) => vec!["shard-0".to_string()],
            ShardBackend::Sharded { shards, .. } => {
                shards.read().expect("shards lock").keys().cloned().collect()
            }
        }
    }

    fn route_doc_key(
        request: &CreateIndexRequest,
        doc_id: &str,
        source: Option<&Value>,
    ) -> Result<String, DslError> {
        match request.settings.routing {
            RoutingPolicy::Hash => {
                let n = request.settings.number_of_shards.max(1) as u64;
                let idx = fnv1a64(doc_id) % n;
                Ok(format!("shard-{idx}"))
            }
            RoutingPolicy::Tenant => {
                let field = effective_routing_field(request);
                let tenant = source
                    .and_then(|s| s.get(field))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        DslError::invalid(
                            format!("tenant-routed document '{doc_id}' missing string field '{field}'"),
                            format!("include \"{field}\": \"<tenant-id>\" in the document"),
                        )
                    })?;
                Ok(format!("tenant-{}", sanitize_shard_key(tenant)))
            }
            RoutingPolicy::Time => {
                let field = effective_routing_field(request);
                let ts = source
                    .and_then(|s| s.get(field))
                    .and_then(Value::as_i64)
                    .ok_or_else(|| {
                        DslError::invalid(
                            format!("time-routed document '{doc_id}' missing integer field '{field}'"),
                            format!("include integer epoch \"{field}\" in the document"),
                        )
                    })?;
                let bucket = ts.div_euclid(effective_bucket_secs(request))
                    * effective_bucket_secs(request);
                Ok(format!("bucket-{bucket}"))
            }
        }
    }

    fn get_or_create_shard(
        &self,
        key: &str,
        create_if_missing: bool,
    ) -> Result<Option<Arc<dyn ShardTransport>>, DslError> {
        let ShardBackend::Sharded {
            dir,
            request,
            models,
            shards,
            local_shards,
        } = &self.backend
        else {
            unreachable!()
        };
        if let Some(existing) = shards.read().expect("shards lock").get(key).cloned() {
            return Ok(Some(existing));
        }
        if !create_if_missing || dir.as_os_str().is_empty() {
            return Ok(None);
        }
        let mut w = shards.write().expect("shards lock");
        if let Some(existing) = w.get(key).cloned() {
            return Ok(Some(existing));
        }
        let path = dir.join(format!("{key}.db"));
        let mut shard_req = request.clone();
        shard_req.settings.number_of_shards = 1;
        let s = Arc::new(LocalShard::create(&self.index, &path, &shard_req, models.clone())?);
        local_shards
            .write()
            .expect("local shards lock")
            .insert(key.to_string(), s.clone());
        let trait_obj: Arc<dyn ShardTransport> = s;
        w.insert(key.to_string(), trait_obj.clone());
        Ok(Some(trait_obj))
    }

    pub fn info(&self) -> Result<IndexInfo, DslError> {
        match &self.backend {
            ShardBackend::Single(s) => s.info(),
            ShardBackend::Sharded {
                request, shards, ..
            } => {
                let list: Vec<Arc<dyn ShardTransport>> =
                    shards.read().expect("shards lock").values().cloned().collect();
                let mut docs = 0u64;
                let mut deleted = 0u64;
                for s in &list {
                    let i = s.info()?;
                    docs += i.docs_count;
                    deleted += i.deleted_count;
                }
                Ok(IndexInfo {
                    index: self.index.clone(),
                    docs_count: docs,
                    deleted_count: deleted,
                    shards: list.len().max(request.settings.number_of_shards as usize) as u32,
                    versioned: request.settings.versioned,
                    storage: request.settings.storage,
                    fields: request.mappings.properties.len(),
                })
            }
        }
    }

    pub fn get_doc(&self, id: &str) -> Result<Value, DslError> {
        match &self.backend {
            ShardBackend::Single(s) => s.get_doc(id),
            ShardBackend::Sharded {
                request, shards, ..
            } => {
                if request.settings.routing == RoutingPolicy::Hash {
                    let key = Self::route_doc_key(request, id, None)?;
                    if let Some(s) = shards.read().expect("shards lock").get(&key).cloned() {
                        return s.get_doc(id);
                    }
                    return Err(DslError::DocNotFound {
                        index: self.index.clone(),
                        id: id.to_string(),
                    });
                }
                let list: Vec<Arc<dyn ShardTransport>> =
                    shards.read().expect("shards lock").values().cloned().collect();
                for s in list {
                    match s.get_doc(id) {
                        Ok(v) => return Ok(v),
                        Err(DslError::DocNotFound { .. }) => continue,
                        Err(e) => return Err(e),
                    }
                }
                Err(DslError::DocNotFound {
                    index: self.index.clone(),
                    id: id.to_string(),
                })
            }
        }
    }

    pub fn bulk(
        &self,
        ops: &[BulkOp],
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        match &self.backend {
            ShardBackend::Single(s) => s.bulk(ops, request_id, dry_run),
            ShardBackend::Sharded {
                request, shards, ..
            } => {
                let start = Instant::now();
                // Group operations by target shard key, preserving original indices.
                let mut grouped: BTreeMap<String, Vec<(usize, BulkOp)>> = BTreeMap::new();
                let mut broadcast_deletes: Vec<(usize, BulkOp)> = Vec::new();
                for (pos, op) in ops.iter().enumerate() {
                    if op.action == BulkAction::Delete && request.settings.routing != RoutingPolicy::Hash {
                        broadcast_deletes.push((pos, op.clone()));
                        continue;
                    }
                    let key = Self::route_doc_key(request, &op.id, op.source.as_ref())?;
                    grouped.entry(key).or_default().push((pos, op.clone()));
                }

                // Ensure all target shards exist before spawning parallel writers.
                let mut tasks: Vec<(Arc<dyn ShardTransport>, Vec<(usize, BulkOp)>, Option<String>)> =
                    Vec::new();
                for (key, chunk) in grouped {
                    let create = !dry_run;
                    if let Some(shard) = self.get_or_create_shard(&key, create)? {
                        let sub_req = request_id.map(|r| format!("{r}:{key}"));
                        tasks.push((shard, chunk, sub_req));
                    } else {
                        // dry_run on a not-yet-created dynamic tenant/time shard: synthesize preview.
                        let mut preview_items = Vec::new();
                        for (pos, op) in chunk {
                            let (status, result) = match op.action {
                                BulkAction::Create | BulkAction::Index => (201, "would_create"),
                                BulkAction::Delete => (404, "not_found"),
                            };
                            preview_items.push((
                                pos,
                                BulkItemResult {
                                    action: op.action,
                                    id: op.id,
                                    status,
                                    result: result.to_string(),
                                    error: None,
                                },
                            ));
                        }
                        // Fold later by pushing directly below via empty-task merge? Simpler: handle inline.
                        let mut out_items = vec![None; ops.len()];
                        for (pos, item) in preview_items {
                            out_items[pos] = Some(item);
                        }
                        let items: Vec<BulkItemResult> = out_items.into_iter().flatten().collect();
                        return Ok(BulkResponse {
                            took: start.elapsed().as_millis() as u64,
                            errors: false,
                            dry_run: true,
                            request_id: request_id.map(ToOwned::to_owned),
                            revision: None,
                            items,
                        });
                    }
                }

                let mut ordered: Vec<Option<BulkItemResult>> = vec![None; ops.len()];
                let mut any_error = false;
                let mut max_rev: Option<i64> = None;

                // Execute per-shard writes in parallel across independent SQLite WAL files!
                let results: Vec<Result<(Vec<usize>, BulkResponse), DslError>> =
                    std::thread::scope(|scope| {
                        let handles: Vec<_> = tasks
                            .into_iter()
                            .map(|(shard, chunk, sub_req)| {
                                scope.spawn(move || {
                                    let positions: Vec<usize> =
                                        chunk.iter().map(|(p, _)| *p).collect();
                                    let sub_ops: Vec<BulkOp> =
                                        chunk.into_iter().map(|(_, o)| o).collect();
                                    let resp = shard.bulk(&sub_ops, sub_req.as_deref(), dry_run)?;
                                    Ok((positions, resp))
                                })
                            })
                            .collect();
                        handles
                            .into_iter()
                            .map(|h| {
                                h.join().unwrap_or_else(|_| {
                                    Err(DslError::Storage {
                                        reason: "shard writer thread panicked".into(),
                                    })
                                })
                            })
                            .collect()
                    });

                for res in results {
                    let (positions, resp) = res?;
                    any_error |= resp.errors;
                    if let Some(r) = resp.revision {
                        max_rev = Some(max_rev.map_or(r, |m| m.max(r)));
                    }
                    for (pos, item) in positions.into_iter().zip(resp.items) {
                        ordered[pos] = Some(item);
                    }
                }

                // Broadcast deletes for Tenant/Time routing across existing shards.
                if !broadcast_deletes.is_empty() {
                    let existing: Vec<Arc<dyn ShardTransport>> =
                        shards.read().expect("shards lock").values().cloned().collect();
                    for (pos, op) in broadcast_deletes {
                        let mut found = None;
                        for s in &existing {
                            let r = s.bulk(std::slice::from_ref(&op), None, dry_run)?;
                            if let Some(item) = r.items.into_iter().next() {
                                if item.status == 200 {
                                    found = Some(item);
                                    break;
                                }
                            }
                        }
                        ordered[pos] = Some(found.unwrap_or(BulkItemResult {
                            action: BulkAction::Delete,
                            id: op.id,
                            status: 404,
                            result: "not_found".to_string(),
                            error: None,
                        }));
                    }
                }

                Ok(BulkResponse {
                    took: start.elapsed().as_millis() as u64,
                    errors: any_error,
                    dry_run,
                    request_id: request_id.map(ToOwned::to_owned),
                    revision: max_rev,
                    items: ordered.into_iter().flatten().collect(),
                })
            }
        }
    }

    pub fn bulk_binary(
        &self,
        ops: &[BinaryDocOp],
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        match &self.backend {
            ShardBackend::Single(s) => s.bulk_binary(ops, request_id, dry_run),
            ShardBackend::Sharded { request, .. } => {
                let start = Instant::now();
                let mut grouped: BTreeMap<String, Vec<(usize, BinaryDocOp)>> = BTreeMap::new();
                for (pos, op) in ops.iter().enumerate() {
                    let key = Self::route_doc_key(request, &op.id, op.source.as_ref())?;
                    grouped.entry(key).or_default().push((pos, op.clone()));
                }

                let mut tasks = Vec::new();
                for (key, chunk) in grouped {
                    if let Some(shard) = self.get_or_create_shard(&key, !dry_run)? {
                        let sub_req = request_id.map(|r| format!("{r}:{key}"));
                        tasks.push((shard, chunk, sub_req));
                    }
                }

                let mut ordered: Vec<Option<BulkItemResult>> = vec![None; ops.len()];
                let mut any_error = false;
                let mut max_rev: Option<i64> = None;

                let results: Vec<Result<(Vec<usize>, BulkResponse), DslError>> =
                    std::thread::scope(|scope| {
                        let handles: Vec<_> = tasks
                            .into_iter()
                            .map(|(shard, chunk, sub_req)| {
                                scope.spawn(move || {
                                    let positions: Vec<usize> =
                                        chunk.iter().map(|(p, _)| *p).collect();
                                    let sub_ops: Vec<BinaryDocOp> =
                                        chunk.into_iter().map(|(_, o)| o).collect();
                                    let resp =
                                        shard.bulk_binary(&sub_ops, sub_req.as_deref(), dry_run)?;
                                    Ok((positions, resp))
                                })
                            })
                            .collect();
                        handles
                            .into_iter()
                            .map(|h| {
                                h.join().unwrap_or_else(|_| {
                                    Err(DslError::Storage {
                                        reason: "shard binary writer thread panicked".into(),
                                    })
                                })
                            })
                            .collect()
                    });

                for res in results {
                    let (positions, resp) = res?;
                    any_error |= resp.errors;
                    if let Some(r) = resp.revision {
                        max_rev = Some(max_rev.map_or(r, |m| m.max(r)));
                    }
                    for (pos, item) in positions.into_iter().zip(resp.items) {
                        ordered[pos] = Some(item);
                    }
                }

                Ok(BulkResponse {
                    took: start.elapsed().as_millis() as u64,
                    errors: any_error,
                    dry_run,
                    request_id: request_id.map(ToOwned::to_owned),
                    revision: max_rev,
                    items: ordered.into_iter().flatten().collect(),
                })
            }
        }
    }

    pub fn undo(&self, request_id: &str, dry_run: bool) -> Result<UndoPlan, DslError> {
        match &self.backend {
            ShardBackend::Single(s) => s.undo(request_id, dry_run),
            ShardBackend::Sharded { local_shards, .. } => {
                let locals: Vec<(String, Arc<LocalShard>)> = local_shards
                    .read()
                    .expect("local shards lock")
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let mut affected = Vec::new();
                let mut max_rev: Option<i64> = None;
                let mut matched_any = false;
                for (key, shard) in locals {
                    let sub_req = format!("{request_id}:{key}");
                    match shard.undo(&sub_req, dry_run) {
                        Ok(plan) => {
                            matched_any = true;
                            affected.extend(plan.affected_ids);
                            if let Some(r) = plan.revision {
                                max_rev = Some(max_rev.map_or(r, |m| m.max(r)));
                            }
                        }
                        Err(DslError::InvalidInput { .. }) => continue,
                        Err(e) => return Err(e),
                    }
                }
                if !matched_any {
                    return Err(DslError::invalid(
                        format!("unknown request_id '{request_id}' across shards"),
                        "pass a request_id returned from an earlier versioned _bulk write",
                    ));
                }
                Ok(UndoPlan {
                    affected_ids: affected,
                    revision: max_rev,
                })
            }
        }
    }

    pub fn optimize(&self, dry_run: bool) -> Result<OptimizeResult, DslError> {
        match &self.backend {
            ShardBackend::Single(s) => s.optimize(dry_run),
            ShardBackend::Sharded { local_shards, .. } => {
                let locals: Vec<Arc<LocalShard>> = local_shards
                    .read()
                    .expect("local shards lock")
                    .values()
                    .cloned()
                    .collect();
                let mut sealed_docs = 0u64;
                let mut new_segments = 0u64;
                let mut total_cold_segments = 0u64;
                let mut total_cold_docs = 0u64;
                let mut remaining_hot_docs = 0u64;
                for s in locals {
                    let r = s.optimize(dry_run)?;
                    sealed_docs += r.sealed_docs;
                    new_segments += r.new_segments;
                    total_cold_segments += r.total_cold_segments;
                    total_cold_docs += r.total_cold_docs;
                    remaining_hot_docs += r.remaining_hot_docs;
                }
                Ok(OptimizeResult {
                    acknowledged: !dry_run,
                    dry_run,
                    index: self.index.clone(),
                    sealed_docs,
                    new_segments,
                    total_cold_segments,
                    total_cold_docs,
                    remaining_hot_docs,
                })
            }
        }
    }

    pub fn export_public_snapshot(
        &self,
        opts: &crate::shard::PublicSnapshotOptions,
    ) -> Result<vecsearch_query::PublicSnapshot, DslError> {
        match &self.backend {
            ShardBackend::Single(s) => s.export_public_snapshot(opts),
            ShardBackend::Sharded { local_shards, .. } => {
                let locals: Vec<Arc<LocalShard>> = local_shards
                    .read()
                    .expect("local shards lock")
                    .values()
                    .cloned()
                    .collect();
                let Some(first) = locals.first() else {
                    return Err(DslError::invalid(
                        "cannot export public snapshot from empty sharded index",
                        "ingest documents into at least one local shard first",
                    ));
                };
                let mut merged = first.export_public_snapshot(opts)?;
                for shard in locals.iter().skip(1) {
                    let part = shard.export_public_snapshot(opts)?;
                    merged.docs.extend(part.docs);
                }
                merged.docs.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
                Ok(merged)
            }
        }
    }

    pub fn search(
        &self,
        req: &SearchRequest,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<SearchResponse, DslError> {
        req.validate()?;
        match &self.backend {
            ShardBackend::Single(s) => s.search(req, cancelled),
            ShardBackend::Sharded {
                request, shards, ..
            } => {
                let start = Instant::now();
                let all_shards: Vec<(String, Arc<dyn ShardTransport>)> = shards
                    .read()
                    .expect("shards lock")
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let total_shards = all_shards.len() as u32;

                let selected = select_shards_for_query(request, req, &all_shards);
                let skipped = total_shards.saturating_sub(selected.len() as u32);

                if selected.is_empty() {
                    return Ok(SearchResponse {
                        took: start.elapsed().as_millis() as u64,
                        timed_out: false,
                        shards: ShardStats {
                            total: total_shards,
                            successful: 0,
                            skipped,
                            failed: 0,
                        },
                        hits: HitsMeta {
                            total: TotalHits {
                                value: 0,
                                relation: "eq".to_string(),
                            },
                            max_score: None,
                            hits: Vec::new(),
                        },
                        aggregations: BTreeMap::new(),
                        strategy: StrategyMeta {
                            mode: "scatter_gather_empty".to_string(),
                            approximate: false,
                            candidates_evaluated: 0,
                        },
                    });
                }

                // Each shard returns from=0, size=(from+size) so global pagination is exact.
                let mut sub_req = req.clone();
                sub_req.from = 0;
                sub_req.size = (req.from + req.size).min(1000);
                // If sorting globally by a source field, ensure _source is included for comparison.
                let need_strip_source = !req.sort.is_empty()
                    && matches!(req.source, Some(vecsearch_dsl::SourceFilter::Enabled(false)));
                if need_strip_source {
                    sub_req.source = None;
                }

                let responses: Vec<Result<SearchResponse, DslError>> =
                    std::thread::scope(|scope| {
                        let handles: Vec<_> = selected
                            .into_iter()
                            .map(|(_, shard)| {
                                let sr = sub_req.clone();
                                let c = cancelled.clone();
                                scope.spawn(move || shard.search(&sr, c))
                            })
                            .collect();
                        handles
                            .into_iter()
                            .map(|h| {
                                h.join().unwrap_or_else(|_| {
                                    Err(DslError::Storage {
                                        reason: "shard search thread panicked".into(),
                                    })
                                })
                            })
                            .collect()
                    });

                let mut shard_resps = Vec::with_capacity(responses.len());
                for r in responses {
                    shard_resps.push(r?);
                }

                let merged = merge_search_responses(
                    req,
                    shard_resps,
                    total_shards,
                    skipped,
                    need_strip_source,
                    start.elapsed().as_millis() as u64,
                );
                Ok(merged)
            }
        }
    }
}

fn extract_term_filter(query: Option<&Query>, field: &str) -> Option<String> {
    let q = query?;
    match q {
        Query::Term(m) => m
            .get(field)
            .and_then(|t| t.value().as_str())
            .map(ToOwned::to_owned),
        Query::Bool(b) => b
            .filter
            .iter()
            .chain(&b.must)
            .find_map(|sub| extract_term_filter(Some(sub), field)),
        Query::Knn(k) => extract_term_filter(k.filter.as_deref(), field),
        Query::Neural(n) => extract_term_filter(n.filter.as_deref(), field),
        Query::SparseVector(s) => extract_term_filter(s.filter.as_deref(), field),
        _ => None,
    }
}

fn extract_range_filter(query: Option<&Query>, field: &str) -> Option<RangeBound> {
    let q = query?;
    match q {
        Query::Range(r) => r.0.get(field).cloned(),
        Query::Bool(b) => b
            .filter
            .iter()
            .chain(&b.must)
            .find_map(|sub| extract_range_filter(Some(sub), field)),
        Query::Knn(k) => extract_range_filter(k.filter.as_deref(), field),
        Query::Neural(n) => extract_range_filter(n.filter.as_deref(), field),
        Query::SparseVector(s) => extract_range_filter(s.filter.as_deref(), field),
        _ => None,
    }
}

fn select_shards_for_query(
    index_req: &CreateIndexRequest,
    search_req: &SearchRequest,
    all_shards: &[(String, Arc<dyn ShardTransport>)],
) -> Vec<(String, Arc<dyn ShardTransport>)> {
    match index_req.settings.routing {
        RoutingPolicy::Hash => {
            if let Some(ref routing_val) = search_req.routing {
                let n = index_req.settings.number_of_shards.max(1) as u64;
                let key = format!("shard-{}", fnv1a64(routing_val) % n);
                return all_shards
                    .iter()
                    .filter(|(k, _)| k == &key)
                    .cloned()
                    .collect();
            }
            all_shards.to_vec()
        }
        RoutingPolicy::Tenant => {
            let field = effective_routing_field(index_req);
            let tenant = search_req
                .routing
                .clone()
                .or_else(|| extract_term_filter(search_req.query.as_ref(), field))
                .or_else(|| {
                    search_req
                        .knn
                        .as_ref()
                        .and_then(|k| extract_term_filter(k.filter.as_deref(), field))
                });
            if let Some(t) = tenant {
                let key = format!("tenant-{}", sanitize_shard_key(&t));
                return all_shards
                    .iter()
                    .filter(|(k, _)| k == &key)
                    .cloned()
                    .collect();
            }
            all_shards.to_vec()
        }
        RoutingPolicy::Time => {
            let field = effective_routing_field(index_req);
            let step = effective_bucket_secs(index_req);
            let bound = extract_range_filter(search_req.query.as_ref(), field).or_else(|| {
                search_req
                    .knn
                    .as_ref()
                    .and_then(|k| extract_range_filter(k.filter.as_deref(), field))
            });
            if let Some(b) = bound {
                let min_ts = b
                    .gte
                    .as_ref()
                    .and_then(Value::as_i64)
                    .or_else(|| b.gt.as_ref().and_then(Value::as_i64).map(|x| x + 1));
                let max_ts = b
                    .lte
                    .as_ref()
                    .and_then(Value::as_i64)
                    .or_else(|| b.lt.as_ref().and_then(Value::as_i64).map(|x| x - 1));
                return all_shards
                    .iter()
                    .filter(|(k, _)| {
                        let Some(raw) = k.strip_prefix("bucket-") else {
                            return true;
                        };
                        let Ok(bucket_start) = raw.parse::<i64>() else {
                            return true;
                        };
                        let bucket_end = bucket_start.saturating_add(step - 1);
                        let ge_ok = min_ts.is_none_or(|lo| bucket_end >= lo);
                        let le_ok = max_ts.is_none_or(|hi| bucket_start <= hi);
                        ge_ok && le_ok
                    })
                    .cloned()
                    .collect();
            }
            all_shards.to_vec()
        }
    }
}

fn compare_hit_sort(a: &Hit, b: &Hit, sort: &[SortSpec]) -> std::cmp::Ordering {
    for spec in sort {
        if let Some((field, order)) = spec.0.iter().next() {
            let va = a.source.as_ref().and_then(|s| s.get(field));
            let vb = b.source.as_ref().and_then(|s| s.get(field));
            let ord = match (va, vb) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(x), Some(y)) => match (x.as_f64(), y.as_f64()) {
                    (Some(fx), Some(fy)) => fx.total_cmp(&fy),
                    _ => x.to_string().cmp(&y.to_string()),
                },
            };
            let ord = match order {
                SortOrder::Asc => ord,
                SortOrder::Desc => ord.reverse(),
            };
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
    }
    b.score
        .unwrap_or(0.0)
        .total_cmp(&a.score.unwrap_or(0.0))
        .then_with(|| a.id.cmp(&b.id))
}

fn merge_search_responses(
    req: &SearchRequest,
    shard_resps: Vec<SearchResponse>,
    total_shards: u32,
    skipped: u32,
    strip_source: bool,
    took_ms: u64,
) -> SearchResponse {
    let successful = shard_resps.len() as u32;
    let mut total_hits = 0u64;
    let mut all_hits: Vec<Hit> = Vec::new();
    let mut approx = false;
    let mut candidates = 0u64;
    let mut base_mode = String::from("scatter_gather");

    for r in &shard_resps {
        total_hits += r.hits.total.value;
        approx |= r.strategy.approximate;
        candidates += r.strategy.candidates_evaluated;
        if base_mode == "scatter_gather" && !r.strategy.mode.is_empty() {
            base_mode = format!("scatter_gather({})", r.strategy.mode);
        }
    }

    for r in &shard_resps {
        all_hits.extend(r.hits.hits.iter().cloned());
    }

    if !req.sort.is_empty() {
        all_hits.sort_by(|a, b| compare_hit_sort(a, b, &req.sort));
    } else {
        all_hits.sort_by(|a, b| {
            b.score
                .unwrap_or(0.0)
                .total_cmp(&a.score.unwrap_or(0.0))
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    let max_score = all_hits.iter().filter_map(|h| h.score).reduce(f64::max);
    let mut paged: Vec<Hit> = all_hits
        .into_iter()
        .skip(req.from)
        .take(req.size)
        .collect();
    if strip_source {
        for h in &mut paged {
            h.source = None;
        }
    }

    let aggregations = merge_aggs(&req.aggs, &shard_resps);

    SearchResponse {
        took: took_ms,
        timed_out: false,
        shards: ShardStats {
            total: total_shards,
            successful,
            skipped,
            failed: 0,
        },
        hits: HitsMeta {
            total: TotalHits {
                value: total_hits,
                relation: "eq".to_string(),
            },
            max_score,
            hits: paged,
        },
        aggregations,
        strategy: StrategyMeta {
            mode: base_mode,
            approximate: approx,
            candidates_evaluated: candidates,
        },
    }
}

fn merge_aggs(
    specs: &BTreeMap<String, AggSpec>,
    resps: &[SearchResponse],
) -> BTreeMap<String, AggResult> {
    let mut out = BTreeMap::new();
    for (name, spec) in specs {
        match spec {
            AggSpec::Terms(t) => {
                let mut counts: HashMap<String, (Value, u64)> = HashMap::new();
                for r in resps {
                    if let Some(AggResult::Buckets { buckets }) = r.aggregations.get(name) {
                        for b in buckets {
                            let k = b.key.to_string();
                            let entry = counts.entry(k).or_insert_with(|| (b.key.clone(), 0));
                            entry.1 += b.doc_count;
                        }
                    }
                }
                let mut buckets: Vec<AggBucket> = counts
                    .into_values()
                    .map(|(key, doc_count)| AggBucket { key, doc_count })
                    .collect();
                buckets.sort_by(|a, b| {
                    b.doc_count
                        .cmp(&a.doc_count)
                        .then_with(|| a.key.to_string().cmp(&b.key.to_string()))
                });
                buckets.truncate(t.size);
                out.insert(name.clone(), AggResult::Buckets { buckets });
            }
            AggSpec::Range(range_spec) => {
                let mut sums: Vec<(String, u64)> = range_spec
                    .ranges
                    .iter()
                    .map(|def| {
                        let key = def.key.clone().unwrap_or_else(|| {
                            format!(
                                "{}-{}",
                                def.from.map(|v| v.to_string()).unwrap_or_else(|| "*".into()),
                                def.to.map(|v| v.to_string()).unwrap_or_else(|| "*".into())
                            )
                        });
                        (key, 0u64)
                    })
                    .collect();
                for r in resps {
                    if let Some(AggResult::Buckets { buckets }) = r.aggregations.get(name) {
                        for (idx, b) in buckets.iter().enumerate() {
                            if let Some(slot) = sums.get_mut(idx) {
                                slot.1 += b.doc_count;
                            }
                        }
                    }
                }
                let buckets = sums
                    .into_iter()
                    .map(|(k, c)| AggBucket {
                        key: Value::String(k),
                        doc_count: c,
                    })
                    .collect();
                out.insert(name.clone(), AggResult::Buckets { buckets });
            }
            AggSpec::DateHistogram(_) => {
                let mut counts: BTreeMap<i64, u64> = BTreeMap::new();
                for r in resps {
                    if let Some(AggResult::Buckets { buckets }) = r.aggregations.get(name) {
                        for b in buckets {
                            if let Some(ts) = b.key.as_i64() {
                                *counts.entry(ts).or_insert(0) += b.doc_count;
                            }
                        }
                    }
                }
                let buckets = counts
                    .into_iter()
                    .map(|(k, c)| AggBucket {
                        key: json!(k),
                        doc_count: c,
                    })
                    .collect();
                out.insert(name.clone(), AggResult::Buckets { buckets });
            }
            AggSpec::Stats(_) => {
                let mut count = 0u64;
                let mut sum = 0.0f64;
                let mut min: Option<f64> = None;
                let mut max: Option<f64> = None;
                for r in resps {
                    if let Some(AggResult::Stats {
                        count: c,
                        min: mn,
                        max: mx,
                        sum: s,
                        ..
                    }) = r.aggregations.get(name)
                    {
                        count += *c;
                        sum += *s;
                        if let Some(v) = mn {
                            min = Some(min.map_or(*v, |cur| cur.min(*v)));
                        }
                        if let Some(v) = mx {
                            max = Some(max.map_or(*v, |cur| cur.max(*v)));
                        }
                    }
                }
                let avg = if count > 0 {
                    Some(sum / count as f64)
                } else {
                    None
                };
                out.insert(
                    name.clone(),
                    AggResult::Stats {
                        count,
                        min,
                        max,
                        avg,
                        sum,
                    },
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use tempfile::tempdir;
    use vecsearch_dsl::parse_bulk_ndjson;

    #[test]
    fn hash_sharding_matches_single_shard_oracle_on_hits_pagination_sort_and_aggs() {
        let dir = tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();

        let single_map = CreateIndexRequest::parse_json(
            r#"{
                "settings": { "number_of_shards": 1, "routing": "hash" },
                "mappings": {
                    "properties": {
                        "title": { "type": "text" },
                        "cat": { "type": "keyword" },
                        "price": { "type": "double" },
                        "emb": { "type": "knn_vector", "dimension": 8, "index_kind": "flat" }
                    }
                }
            }"#,
        )
        .unwrap();
        let mut sharded_map = single_map.clone();
        sharded_map.settings.number_of_shards = 4;

        engine.create_index("oracle1", &single_map).unwrap();
        engine.create_index("sharded4", &sharded_map).unwrap();
        assert_eq!(engine.shard_keys("sharded4").unwrap().len(), 4);

        let cats = ["alpha", "beta", "gamma", "delta"];
        let mut ndjson = String::new();
        for i in 0..80usize {
            let mut vec = vec![-0.2f32; 8];
            vec[i % 8] = 1.0 + (i as f32) * 0.01;
            ndjson.push_str(&format!("{{\"index\":{{\"_id\":\"doc-{i:03}\"}}}}\n"));
            ndjson.push_str(&format!(
                "{{\"title\":\"distributed search doc {i}\",\"cat\":\"{}\",\"price\":{}.0,\"emb\":{}}}\n",
                cats[i % cats.len()],
                10 + (i * 3) % 90,
                serde_json::to_string(&vec).unwrap()
            ));
        }

        let ops1 = parse_bulk_ndjson(&ndjson, Some("oracle1")).unwrap();
        let ops4 = parse_bulk_ndjson(&ndjson, Some("sharded4")).unwrap();
        engine.bulk("oracle1", &ops1, None, false).unwrap();
        engine.bulk("sharded4", &ops4, None, false).unwrap();

        // 1. Exact KNN + pagination (from=2, size=5) + global terms/range/stats aggs parity.
        let req = SearchRequest::parse_json(
            r#"{
                "knn": { "field": "emb", "vector": [-0.2, -0.2, 1.12, -0.2, -0.2, -0.2, -0.2, -0.2], "k": 10 },
                "from": 2,
                "size": 5,
                "aggs": {
                    "cats": { "terms": { "field": "cat", "size": 10 } },
                    "prices": { "stats": { "field": "price" } }
                }
            }"#,
        )
        .unwrap();
        let r1 = engine.search("oracle1", &req, None).unwrap();
        let r4 = engine.search("sharded4", &req, None).unwrap();
        assert_eq!(r4.shards.total, 4);
        assert_eq!(r4.shards.successful, 4);
        assert_eq!(r4.shards.skipped, 0);
        let ids1: Vec<&str> = r1.hits.hits.iter().map(|h| h.id.as_str()).collect();
        let ids4: Vec<&str> = r4.hits.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids4, ids1);

        // 2. Global sort + full-corpus aggs parity against single-shard oracle.
        let agg_req = SearchRequest::parse_json(
            r#"{
                "query": { "range": { "price": { "gte": 20, "lte": 70 } } },
                "sort": [{ "price": "desc" }],
                "from": 1,
                "size": 6,
                "aggs": {
                    "cats": { "terms": { "field": "cat", "size": 10 } },
                    "bands": { "range": { "field": "price", "ranges": [ { "to": 40 }, { "from": 40 } ] } },
                    "prices": { "stats": { "field": "price" } }
                }
            }"#,
        )
        .unwrap();
        let a1 = engine.search("oracle1", &agg_req, None).unwrap();
        let a4 = engine.search("sharded4", &agg_req, None).unwrap();
        assert_eq!(a4.hits.total.value, a1.hits.total.value);
        assert_eq!(a4.aggregations, a1.aggregations);
        let p1: Vec<f64> = a1
            .hits
            .hits
            .iter()
            .map(|h| h.source.as_ref().unwrap()["price"].as_f64().unwrap())
            .collect();
        let p4: Vec<f64> = a4
            .hits
            .hits
            .iter()
            .map(|h| h.source.as_ref().unwrap()["price"].as_f64().unwrap())
            .collect();
        assert_eq!(p4, p1);
    }

    #[test]
    fn tenant_and_time_sharding_prune_ineligible_shards_and_reopen() {
        let dir = tempdir().unwrap();
        {
            let engine = Engine::open(dir.path()).unwrap();

            // Tenant-routed index
            let tenant_map = CreateIndexRequest::parse_json(
                r#"{
                    "settings": { "routing": "tenant", "routing_field": "org", "versioned": true },
                    "mappings": {
                        "properties": {
                            "org": { "type": "keyword" },
                            "title": { "type": "text" },
                            "emb": { "type": "knn_vector", "dimension": 2 }
                        }
                    }
                }"#,
            )
            .unwrap();
            engine.create_index("saas", &tenant_map).unwrap();
            let ops = parse_bulk_ndjson(
                concat!(
                    "{\"index\":{\"_id\":\"t1\"}}\n",
                    "{\"org\":\"acme\",\"title\":\"acme roadmap\",\"emb\":[1,0]}\n",
                    "{\"index\":{\"_id\":\"t2\"}}\n",
                    "{\"org\":\"beta\",\"title\":\"beta billing\",\"emb\":[0,1]}\n",
                    "{\"index\":{\"_id\":\"t3\"}}\n",
                    "{\"org\":\"gamma\",\"title\":\"gamma roadmap\",\"emb\":[0.9,0.1]}\n"
                ),
                Some("saas"),
            )
            .unwrap();
            engine.bulk("saas", &ops, Some("req-t1"), false).unwrap();
            assert_eq!(engine.shard_keys("saas").unwrap().len(), 3);

            // Term filter on routing_field ("org": "acme") prunes 2 of 3 shards!
            let q = SearchRequest::parse_json(
                r#"{"query":{"bool":{"must":[{"match":{"title":"roadmap"}}],"filter":[{"term":{"org":"acme"}}]}}}"#,
            )
            .unwrap();
            let resp = engine.search("saas", &q, None).unwrap();
            assert_eq!(resp.shards.total, 3);
            assert_eq!(resp.shards.successful, 1);
            assert_eq!(resp.shards.skipped, 2);
            assert_eq!(resp.hits.hits.len(), 1);
            assert_eq!(resp.hits.hits[0].id, "t1");

            // Time-routed index (1-day buckets)
            let time_map = CreateIndexRequest::parse_json(
                r#"{
                    "settings": { "routing": "time", "routing_field": "ts", "time_bucket_secs": 86400 },
                    "mappings": {
                        "properties": {
                            "ts": { "type": "date" },
                            "msg": { "type": "text" }
                        }
                    }
                }"#,
            )
            .unwrap();
            engine.create_index("logs", &time_map).unwrap();
            let log_ops = parse_bulk_ndjson(
                concat!(
                    "{\"index\":{\"_id\":\"e1\"}}\n",
                    "{\"ts\":86400,\"msg\":\"day 1 boot\"}\n",
                    "{\"index\":{\"_id\":\"e2\"}}\n",
                    "{\"ts\":172800,\"msg\":\"day 2 error\"}\n",
                    "{\"index\":{\"_id\":\"e3\"}}\n",
                    "{\"ts\":259200,\"msg\":\"day 3 error\"}\n"
                ),
                Some("logs"),
            )
            .unwrap();
            engine.bulk("logs", &log_ops, None, false).unwrap();
            assert_eq!(engine.shard_keys("logs").unwrap().len(), 3);

            // Range query covering only day 2 prunes day 1 and day 3 buckets!
            let day2 = SearchRequest::parse_json(
                r#"{"query":{"range":{"ts":{"gte":172800,"lt":259200}}},"aggs":{"per_day":{"date_histogram":{"field":"ts","fixed_interval":"1d"}}}}"#,
            )
            .unwrap();
            let lr = engine.search("logs", &day2, None).unwrap();
            assert_eq!(lr.shards.total, 3);
            assert_eq!(lr.shards.successful, 1);
            assert_eq!(lr.shards.skipped, 2);
            assert_eq!(lr.hits.hits[0].id, "e2");

            // Multi-shard Session undo reverts across all 3 tenant shards cleanly.
            engine.undo("saas", "req-t1", false).unwrap();
            assert_eq!(engine.list_indices().unwrap().into_iter().find(|i| i.index == "saas").unwrap().docs_count, 0);
        }

        // Verify sharded directories reopen cleanly from disk.
        let reopened = Engine::open(dir.path()).unwrap();
        assert_eq!(reopened.shard_keys("logs").unwrap().len(), 3);
        let all_logs = reopened.search("logs", &SearchRequest::default(), None).unwrap();
        assert_eq!(all_logs.hits.total.value, 3);
    }
}
