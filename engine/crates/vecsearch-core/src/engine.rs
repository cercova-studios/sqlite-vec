use crate::models::{Embedder, ModelRegistry, Reranker};
use crate::router::ShardRouter;
use crate::shard::UndoPlan;
use crate::tiering::{OptimizeResult, QueryScanRows};
use crate::transport::BinaryDocOp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, atomic::AtomicBool};
use vecsearch_dsl::{
    BulkAction, BulkOp, BulkResponse, CreateIndexRequest, DslError, IndexInfo, SearchRequest,
    SearchResponse, is_valid_identifier,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeleteIndexResult {
    pub acknowledged: bool,
    pub dry_run: bool,
    pub index: String,
    pub docs_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UndoResult {
    pub acknowledged: bool,
    pub dry_run: bool,
    pub index: String,
    pub undo_of: String,
    pub affected_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
}

/// Cumulative counts for successful searches on this engine instance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ColdSearchCounters {
    pub queries: u64,
    pub known_sparse_queries: u64,
    pub cold_rows_scanned: u64,
    pub known_sparse_rows_scanned: u64,
}

pub struct Engine {
    data_dir: PathBuf,
    models: Arc<ModelRegistry>,
    indices: RwLock<BTreeMap<String, Arc<ShardRouter>>>,
    cold_counts: Option<Mutex<ColdSearchCounters>>,
}

impl Engine {
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self, DslError> {
        Self::open_with_models(data_dir, Arc::new(ModelRegistry::new()))
    }

    pub fn open_with_models(
        data_dir: impl AsRef<Path>,
        models: Arc<ModelRegistry>,
    ) -> Result<Self, DslError> {
        let data_dir = data_dir.as_ref().to_path_buf();
        fs::create_dir_all(&data_dir).map_err(|e| DslError::Storage {
            reason: format!("create data dir {}: {e}", data_dir.display()),
        })?;

        let mut loaded = BTreeMap::new();
        let entries = fs::read_dir(&data_dir).map_err(|e| DslError::Storage {
            reason: format!("read data dir {}: {e}", data_dir.display()),
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| DslError::Storage {
                reason: e.to_string(),
            })?;
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("db") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    if is_valid_identifier(stem) {
                        let router = ShardRouter::open_single(stem, &path, models.clone())?;
                        loaded.insert(stem.to_string(), Arc::new(router));
                    }
                }
            } else if path.is_dir() && path.join("_router.json").is_file() {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    if is_valid_identifier(name) {
                        let router = ShardRouter::open_sharded(name, &path, models.clone())?;
                        loaded.insert(name.to_string(), Arc::new(router));
                    }
                }
            }
        }

        Ok(Self {
            data_dir,
            models,
            indices: RwLock::new(loaded),
            cold_counts: None,
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Enable counters before sharing the engine with search workers.
    pub fn enable_cold_search_counters(&mut self) {
        self.cold_counts.get_or_insert_with(Mutex::default);
    }

    pub fn cold_search_counters(&self) -> Option<ColdSearchCounters> {
        self.cold_counts
            .as_ref()
            .map(|c| *c.lock().expect("cold search counters"))
    }

    pub fn models(&self) -> &Arc<ModelRegistry> {
        &self.models
    }

    pub fn register_embedder(&self, name: impl Into<String>, embedder: Arc<dyn Embedder>) {
        self.models.register_embedder(name, embedder);
    }

    pub fn register_reranker(&self, name: impl Into<String>, reranker: Arc<dyn Reranker>) {
        self.models.register_reranker(name, reranker);
    }

    fn router(&self, index: &str) -> Result<Arc<ShardRouter>, DslError> {
        let guard = self.indices.read().expect("indices lock");
        guard
            .get(index)
            .cloned()
            .ok_or_else(|| DslError::IndexNotFound {
                index: index.to_string(),
            })
    }

    pub fn shard_keys(&self, index: &str) -> Result<Vec<String>, DslError> {
        Ok(self.router(index)?.shard_keys())
    }

    pub fn create_index(
        &self,
        index: &str,
        req: &CreateIndexRequest,
    ) -> Result<IndexInfo, DslError> {
        if !is_valid_identifier(index) {
            return Err(DslError::invalid(
                format!("invalid index name '{index}'"),
                "use ASCII identifier [a-zA-Z][a-zA-Z0-9_-]* not starting with '_'",
            ));
        }
        req.validate()?;
        let mut guard = self.indices.write().expect("indices lock");
        if guard.contains_key(index) {
            return Err(DslError::IndexAlreadyExists {
                index: index.to_string(),
            });
        }
        let router = Arc::new(ShardRouter::create(
            index,
            &self.data_dir,
            req,
            self.models.clone(),
        )?);
        let info = router.info()?;
        guard.insert(index.to_string(), router);
        Ok(info)
    }

    pub fn delete_index(
        &self,
        index: &str,
        dry_run: bool,
    ) -> Result<DeleteIndexResult, DslError> {
        let router = self.router(index)?;
        let info = router.info()?;
        if dry_run {
            return Ok(DeleteIndexResult {
                acknowledged: false,
                dry_run: true,
                index: index.to_string(),
                docs_count: info.docs_count,
            });
        }
        let mut guard = self.indices.write().expect("indices lock");
        guard.remove(index);
        router.remove_files(&self.data_dir);
        drop(router);
        Ok(DeleteIndexResult {
            acknowledged: true,
            dry_run: false,
            index: index.to_string(),
            docs_count: info.docs_count,
        })
    }

    pub fn list_indices(&self) -> Result<Vec<IndexInfo>, DslError> {
        let routers: Vec<Arc<ShardRouter>> = {
            let guard = self.indices.read().expect("indices lock");
            guard.values().cloned().collect()
        };
        let mut out = Vec::with_capacity(routers.len());
        for router in routers {
            out.push(router.info()?);
        }
        Ok(out)
    }

    fn single_doc_op(
        &self,
        index: &str,
        action: BulkAction,
        id: &str,
        source: Option<Value>,
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        let op = BulkOp {
            action,
            index: Some(index.to_string()),
            id: id.to_string(),
            source,
        };
        self.bulk(index, &[op], request_id, dry_run)
    }

    pub fn put_doc(
        &self,
        index: &str,
        id: &str,
        source: Value,
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        self.single_doc_op(index, BulkAction::Index, id, Some(source), request_id, dry_run)
    }

    pub fn delete_doc(
        &self,
        index: &str,
        id: &str,
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        self.single_doc_op(index, BulkAction::Delete, id, None, request_id, dry_run)
    }

    pub fn get_doc(&self, index: &str, id: &str) -> Result<Value, DslError> {
        self.router(index)?.get_doc(id)
    }

    pub fn bulk(
        &self,
        index: &str,
        ops: &[BulkOp],
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        self.router(index)?.bulk(ops, request_id, dry_run)
    }

    /// Visit live document IDs and JSON sources from one local read snapshot.
    /// The visitor holds the reader lock and must not reenter the engine.
    pub fn visit_sources(
        &self,
        index: &str,
        visitor: impl FnMut(String, String) -> Result<(), DslError>,
    ) -> Result<(), DslError> {
        self.router(index)?.single()?.visit_sources(visitor)
    }

    /// Replace a single local index atomically, only if its schema still matches.
    pub fn replace_documents(
        &self,
        index: &str,
        expected: &CreateIndexRequest,
        documents: &BTreeMap<String, Value>,
    ) -> Result<BulkResponse, DslError> {
        self.router(index)?.single()?.replace_documents(expected, documents)
    }

    pub fn bulk_binary(
        &self,
        index: &str,
        ops: &[BinaryDocOp],
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        self.router(index)?.bulk_binary(ops, request_id, dry_run)
    }

    /// Open an engine for one search. Unlike `search`, this scores vectors
    /// exactly when an eligible HNSW query's filter matches 4,097-8,192 rows.
    pub fn search_one_shot(
        data_dir: &Path,
        index: &str,
        req: &SearchRequest,
    ) -> Result<SearchResponse, DslError> {
        Self::open(data_dir)?.router(index)?.search_one_shot(req)
    }

    pub fn search(
        &self,
        index: &str,
        req: &SearchRequest,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<SearchResponse, DslError> {
        let router = self.router(index)?;
        let Some(totals) = &self.cold_counts else {
            return router.search(req, cancelled);
        };
        let mut rows = QueryScanRows::default();
        let response = router.search_with_scan_rows(req, cancelled, Some(&rows))?;
        let known = *rows.known_sparse.get_mut();
        let mut c = totals.lock().expect("cold search counters");
        c.queries += 1;
        c.known_sparse_queries += u64::from(known > 0);
        c.cold_rows_scanned += *rows.scanned.get_mut();
        c.known_sparse_rows_scanned += known;
        Ok(response)
    }

    pub fn undo(
        &self,
        index: &str,
        request_id: &str,
        dry_run: bool,
    ) -> Result<UndoResult, DslError> {
        let UndoPlan {
            affected_ids,
            revision,
        } = self.router(index)?.undo(request_id, dry_run)?;
        Ok(UndoResult {
            acknowledged: !dry_run,
            dry_run,
            index: index.to_string(),
            undo_of: request_id.to_string(),
            affected_ids,
            revision,
        })
    }

    pub fn optimize(&self, index: &str, dry_run: bool) -> Result<OptimizeResult, DslError> {
        self.router(index)?.optimize(dry_run)
    }

    pub fn export_public_snapshot(
        &self,
        index: &str,
        opts: &crate::shard::PublicSnapshotOptions,
    ) -> Result<vecsearch_query::PublicSnapshot, DslError> {
        self.router(index)?.export_public_snapshot(opts)
    }
}
