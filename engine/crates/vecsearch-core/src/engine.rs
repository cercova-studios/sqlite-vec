use crate::models::{Embedder, ModelRegistry, Reranker};
use crate::shard::{LocalShard, UndoPlan};
use crate::transport::ShardTransport;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, atomic::AtomicBool};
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

pub struct Engine {
    data_dir: PathBuf,
    models: Arc<ModelRegistry>,
    indices: RwLock<BTreeMap<String, Arc<LocalShard>>>,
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
            if path.extension().and_then(|s| s.to_str()) == Some("db") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    if is_valid_identifier(stem) {
                        let shard = LocalShard::open(stem, &path, models.clone())?;
                        loaded.insert(stem.to_string(), Arc::new(shard));
                    }
                }
            }
        }

        Ok(Self {
            data_dir,
            models,
            indices: RwLock::new(loaded),
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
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

    fn shard(&self, index: &str) -> Result<Arc<LocalShard>, DslError> {
        let guard = self.indices.read().expect("indices lock");
        guard
            .get(index)
            .cloned()
            .ok_or_else(|| DslError::IndexNotFound {
                index: index.to_string(),
            })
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
        if req.settings.storage == vecsearch_dsl::StorageMode::Tiered {
            return Err(DslError::unsupported(
                "settings.storage=tiered",
                "tiered Lance storage requires Phase 5 (--features lance)",
                "use settings.storage=\"sqlite\" in Phase 1-4",
            ));
        }
        let mut guard = self.indices.write().expect("indices lock");
        if guard.contains_key(index) {
            return Err(DslError::IndexAlreadyExists {
                index: index.to_string(),
            });
        }
        let path = self.data_dir.join(format!("{index}.db"));
        if path.exists() {
            return Err(DslError::IndexAlreadyExists {
                index: index.to_string(),
            });
        }
        let shard = Arc::new(LocalShard::create(index, &path, req, self.models.clone())?);
        let info = shard.info()?;
        guard.insert(index.to_string(), shard);
        Ok(info)
    }

    pub fn delete_index(
        &self,
        index: &str,
        dry_run: bool,
    ) -> Result<DeleteIndexResult, DslError> {
        let shard = self.shard(index)?;
        let info = shard.info()?;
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
        drop(shard);
        for suffix in ["", "-wal", "-shm"] {
            let p = self.data_dir.join(format!("{index}.db{suffix}"));
            if p.exists() {
                let _ = fs::remove_file(p);
            }
        }
        Ok(DeleteIndexResult {
            acknowledged: true,
            dry_run: false,
            index: index.to_string(),
            docs_count: info.docs_count,
        })
    }

    pub fn list_indices(&self) -> Result<Vec<IndexInfo>, DslError> {
        let shards: Vec<Arc<LocalShard>> = {
            let guard = self.indices.read().expect("indices lock");
            guard.values().cloned().collect()
        };
        let mut out = Vec::with_capacity(shards.len());
        for shard in shards {
            out.push(shard.info()?);
        }
        Ok(out)
    }

    pub fn put_doc(
        &self,
        index: &str,
        id: &str,
        source: Value,
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        let op = BulkOp {
            action: BulkAction::Index,
            index: Some(index.to_string()),
            id: id.to_string(),
            source: Some(source),
        };
        self.bulk(index, &[op], request_id, dry_run)
    }

    pub fn delete_doc(
        &self,
        index: &str,
        id: &str,
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        let op = BulkOp {
            action: BulkAction::Delete,
            index: Some(index.to_string()),
            id: id.to_string(),
            source: None,
        };
        self.bulk(index, &[op], request_id, dry_run)
    }

    pub fn get_doc(&self, index: &str, id: &str) -> Result<Value, DslError> {
        self.shard(index)?.get_doc(id)
    }

    pub fn bulk(
        &self,
        index: &str,
        ops: &[BulkOp],
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        self.shard(index)?.bulk(ops, request_id, dry_run)
    }

    pub fn search(
        &self,
        index: &str,
        req: &SearchRequest,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<SearchResponse, DslError> {
        self.shard(index)?.search(req, cancelled)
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
        } = self.shard(index)?.undo(request_id, dry_run)?;
        Ok(UndoResult {
            acknowledged: !dry_run,
            dry_run,
            index: index.to_string(),
            undo_of: request_id.to_string(),
            affected_ids,
            revision,
        })
    }
}
