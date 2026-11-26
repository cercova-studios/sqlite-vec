use crate::models::ModelRegistry;
use crate::transport::ShardTransport;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::session::{ConflictAction, Session, invert_strm};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, TransactionBehavior, params,
    types::Value as SqlValue,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use vecsearch_dsl::{
    AggBucket, AggResult, AggSpec, BulkAction, BulkItemResult, BulkOp, BulkResponse,
    CreateIndexRequest, DslError, FieldKind, FieldMapping, Fuzziness, Hit, HitsMeta, IndexInfo,
    IndexSettings, KnnQuery, Mappings, NeuralQuery, Query, RangeBound, SearchRequest,
    SearchResponse, ShardStats, SortOrder, SourceFilter, SparseVectorQuery, StrategyMeta,
    TotalHits, VectorIndexKind, VectorIndexOptions, VectorMetric,
};

const SCHEMA_VERSION: i64 = 1;

pub struct UndoPlan {
    pub affected_ids: Vec<String>,
    pub revision: Option<i64>,
}

#[derive(Clone)]
struct DenseFieldMeta {
    name: String,
    dim: usize,
    metric: VectorMetric,
    index_kind: VectorIndexKind,
    index_options: VectorIndexOptions,
    model_id: Option<String>,
    model_rev: Option<String>,
    source_field: Option<String>,
}

struct ShardSchema {
    settings: IndexSettings,
    mappings: Mappings,
    text_fields: Vec<String>,
    dense_fields: Vec<DenseFieldMeta>,
    sparse_fields: Vec<String>,
}

impl ShardSchema {
    fn from_parts(settings: IndexSettings, mappings: Mappings) -> Self {
        let mut text_fields = Vec::new();
        let mut dense_fields = Vec::new();
        let mut sparse_fields = Vec::new();
        for (name, field) in &mappings.properties {
            match field.kind {
                FieldKind::Text => text_fields.push(name.clone()),
                FieldKind::KnnVector => {
                    dense_fields.push(DenseFieldMeta {
                        name: name.clone(),
                        dim: field.dimension.unwrap_or(0),
                        metric: field.space_type.unwrap_or(VectorMetric::L2),
                        index_kind: field.index_kind.unwrap_or(VectorIndexKind::Flat),
                        index_options: field.index_options.clone().unwrap_or_default(),
                        model_id: field.model_id.clone(),
                        model_rev: field.model_rev.clone(),
                        source_field: field.source_field.clone(),
                    });
                }
                FieldKind::SparseVector => sparse_fields.push(name.clone()),
                _ => {}
            }
        }
        Self {
            settings,
            mappings,
            text_fields,
            dense_fields,
            sparse_fields,
        }
    }

    fn default_dense_dim(&self) -> Option<usize> {
        self.dense_fields.first().map(|d| d.dim)
    }

    fn dense_field(&self, name: &str) -> Option<&DenseFieldMeta> {
        self.dense_fields.iter().find(|f| f.name == name)
    }
}

fn build_vec0_column_ddl(f: &DenseFieldMeta) -> String {
    let base = format!(
        "{} float[{}] distance_metric={}",
        f.name,
        f.dim,
        f.metric.vec0_metric_name()
    );
    let o = &f.index_options;
    match f.index_kind {
        VectorIndexKind::Flat => base,
        VectorIndexKind::Hnsw => {
            let mut parts = vec![
                format!("m={}", o.m.unwrap_or(16)),
                format!("ef_construction={}", o.ef_construction.unwrap_or(64)),
            ];
            if let Some(ef_s) = o.ef_search {
                parts.push(format!("ef_search={ef_s}"));
            }
            if let Some(mb) = o.cache_mb {
                parts.push(format!("cache_mb={mb}"));
            }
            format!("{base} indexed by hnsw({})", parts.join(", "))
        }
        VectorIndexKind::Rescore => {
            let q = o.quantizer.as_deref().unwrap_or("int8");
            let oversample = o.oversample.unwrap_or(8);
            format!("{base} indexed by rescore(quantizer={q}, oversample={oversample})")
        }
        VectorIndexKind::Diskann => {
            let q = o.neighbor_quantizer.as_deref().unwrap_or("int8");
            let n = o.n_neighbors.unwrap_or(8);
            format!("{base} indexed by diskann(neighbor_quantizer={q}, n_neighbors={n})")
        }
        VectorIndexKind::Ivf => {
            let nlist = o.nlist.unwrap_or(16);
            let nprobe = o.nprobe.unwrap_or(4);
            format!("{base} indexed by ivf(nlist={nlist}, nprobe={nprobe})")
        }
    }
}

pub struct LocalShard {
    index: String,
    #[allow(dead_code)]
    path: PathBuf,
    schema: ShardSchema,
    models: Arc<ModelRegistry>,
    writer: Mutex<Connection>,
    reader: Mutex<Connection>,
    vocab_cache: Mutex<(i64, Vec<String>)>,
}

fn register_sqlite_vec(conn: &Connection) -> Result<(), DslError> {
    let rc = unsafe {
        sqlite_vec::sqlite3_vec_init(conn.handle().cast(), std::ptr::null_mut(), std::ptr::null())
    };
    if rc != rusqlite::ffi::SQLITE_OK {
        return Err(DslError::Storage {
            reason: format!("failed to register sqlite-vec statically (rc={rc})"),
        });
    }
    Ok(())
}

fn read_only_authorizer(ctx: AuthContext<'_>) -> Authorization {
    use AuthAction::*;
    match ctx.action {
        Select | Read { .. } | Transaction { .. } | Recursive => Authorization::Allow,
        Function { function_name }
            if !["load_extension", "readfile", "writefile"]
                .iter()
                .any(|n| function_name.eq_ignore_ascii_case(n)) =>
        {
            Authorization::Allow
        }
        Pragma { pragma_name, .. }
            if ["table_xinfo", "table_info", "data_version", "page_count", "page_size"]
                .contains(&pragma_name) =>
        {
            Authorization::Allow
        }
        _ => Authorization::Deny,
    }
}

fn map_sqlite_err(e: rusqlite::Error) -> DslError {
    if e.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) {
        DslError::Cancelled
    } else {
        DslError::Storage {
            reason: e.to_string(),
        }
    }
}

fn open_read_only(path: &Path) -> Result<Connection, DslError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(map_sqlite_err)?;
    conn.busy_timeout(Duration::from_millis(2000))
        .map_err(map_sqlite_err)?;
    register_sqlite_vec(&conn)?;
    conn.execute_batch("PRAGMA query_only=ON;")
        .map_err(map_sqlite_err)?;
    conn.authorizer(Some(read_only_authorizer))
        .map_err(map_sqlite_err)?;
    Ok(conn)
}

fn pack_sparse_blob(tokens: &BTreeMap<u32, f32>) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(tokens.len() * 8);
    for (&idx, &val) in tokens {
        if val != 0.0 {
            bytes.extend_from_slice(&idx.to_le_bytes());
            bytes.extend_from_slice(&val.to_le_bytes());
        }
    }
    bytes
}

fn parse_sparse_json_value(field: &str, val: &Value) -> Result<Vec<u8>, DslError> {
    let map = val.as_object().ok_or_else(|| {
        DslError::invalid(
            format!("sparse_vector '{field}' expects JSON object {{\"term_id\": weight}}"),
            "provide non-negative integer string keys mapped to finite float weights",
        )
    })?;
    let mut sorted = BTreeMap::new();
    for (k, v) in map {
        let idx: u32 = k.parse().map_err(|_| {
            DslError::invalid(
                format!("sparse_vector '{field}' key '{k}' is not a valid u32 term id"),
                "use unsigned 32-bit integer string keys like \"42\": 1.5",
            )
        })?;
        let w = v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
            DslError::invalid(
                format!("sparse_vector '{field}' weight for '{k}' must be finite float"),
                "use finite numeric weights",
            )
        })?;
        if w != 0.0 {
            sorted.insert(idx, w as f32);
        }
    }
    Ok(pack_sparse_blob(&sorted))
}

impl LocalShard {
    pub fn create(
        index: &str,
        path: &Path,
        req: &CreateIndexRequest,
        models: Arc<ModelRegistry>,
    ) -> Result<Self, DslError> {
        let schema = ShardSchema::from_parts(req.settings.clone(), req.mappings.clone());
        models.register_from_settings(
            &req.settings.embedders,
            &req.settings.rerankers,
            schema.default_dense_dim(),
        )?;

        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(map_sqlite_err)?;
        conn.busy_timeout(Duration::from_millis(5000))
            .map_err(map_sqlite_err)?;
        register_sqlite_vec(&conn)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
        )
        .map_err(map_sqlite_err)?;

        let init_result = (|| -> Result<(), DslError> {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sqlite_err)?;
            tx.execute_batch(
                "CREATE TABLE _meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE _mappings(field TEXT PRIMARY KEY, kind TEXT NOT NULL, options_json TEXT NOT NULL);
                 CREATE TABLE _vector_spaces(field TEXT PRIMARY KEY, model_id TEXT, model_rev TEXT, dims INTEGER NOT NULL, metric TEXT NOT NULL, index_kind TEXT NOT NULL);
                 CREATE TABLE _docs(rowid INTEGER PRIMARY KEY, doc_id TEXT UNIQUE NOT NULL, rev INTEGER NOT NULL, deleted INTEGER NOT NULL DEFAULT 0, _source BLOB NOT NULL);
                 CREATE INDEX _docs_live ON _docs(deleted, rowid);
                 CREATE TABLE _source_vectors(rowid INTEGER NOT NULL REFERENCES _docs(rowid) DEFERRABLE INITIALLY DEFERRED, field TEXT NOT NULL, model_id TEXT, vector BLOB NOT NULL, PRIMARY KEY(rowid, field));",
            )
            .map_err(map_sqlite_err)?;

            if schema.settings.versioned {
                tx.execute_batch(
                    "CREATE TABLE _requests(id TEXT PRIMARY KEY NOT NULL, revision INTEGER NOT NULL UNIQUE, receipt TEXT NOT NULL, capture BLOB NOT NULL, undo_of TEXT REFERENCES _requests(id));
                     CREATE TABLE _changes(request TEXT NOT NULL REFERENCES _requests(id), rowid INTEGER NOT NULL, PRIMARY KEY(request, rowid)) WITHOUT ROWID;
                     CREATE INDEX _changes_by_rowid ON _changes(rowid, request);",
                )
                .map_err(map_sqlite_err)?;
            }

            if !schema.sparse_fields.is_empty() {
                tx.execute_batch(
                    "CREATE TABLE _sparse_postings(field TEXT NOT NULL, term INTEGER NOT NULL, rowid INTEGER NOT NULL, weight REAL NOT NULL, PRIMARY KEY(field, term, rowid)) WITHOUT ROWID;
                     CREATE INDEX _sparse_by_rowid ON _sparse_postings(rowid, field);",
                )
                .map_err(map_sqlite_err)?;
            }

            let settings_json =
                serde_json::to_string(&schema.settings).expect("serialize settings");
            tx.execute(
                "INSERT INTO _meta(key,value) VALUES('schema_version',?1),('index',?2),('settings',?3),('sequence','0')",
                params![SCHEMA_VERSION.to_string(), index, settings_json],
            )
            .map_err(map_sqlite_err)?;

            for (field, mapping) in &schema.mappings.properties {
                let kind_str = serde_json::to_string(&mapping.kind).expect("serialize kind");
                let opts_json = serde_json::to_string(mapping).expect("serialize mapping");
                tx.execute(
                    "INSERT INTO _mappings(field,kind,options_json) VALUES(?1,?2,?3)",
                    params![field, kind_str, opts_json],
                )
                .map_err(map_sqlite_err)?;
                if mapping.kind == FieldKind::KnnVector {
                    let dim = mapping.dimension.unwrap_or(0) as i64;
                    let metric = mapping.space_type.unwrap_or(VectorMetric::L2);
                    let idx_kind = mapping.index_kind.unwrap_or(VectorIndexKind::Flat);
                    tx.execute(
                        "INSERT INTO _vector_spaces(field,model_id,model_rev,dims,metric,index_kind) VALUES(?1,?2,?3,?4,?5,?6)",
                        params![
                            field,
                            mapping.model_id,
                            mapping.model_rev,
                            dim,
                            serde_json::to_string(&metric).expect("metric"),
                            serde_json::to_string(&idx_kind).expect("index_kind"),
                        ],
                    )
                    .map_err(map_sqlite_err)?;
                }
            }

            if !schema.text_fields.is_empty() {
                let cols = schema
                    .text_fields
                    .iter()
                    .map(|f| format!("\"{f}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                tx.execute_batch(&format!(
                    "CREATE VIRTUAL TABLE _fts USING fts5({cols});
                     CREATE VIRTUAL TABLE _fts_vocab USING fts5vocab(_fts, row);"
                ))
                .map_err(map_sqlite_err)?;
            }

            if !schema.dense_fields.is_empty() {
                let cols = schema
                    .dense_fields
                    .iter()
                    .map(build_vec0_column_ddl)
                    .collect::<Vec<_>>()
                    .join(", ");
                let ddl = format!("CREATE VIRTUAL TABLE _vec USING vec0({cols});");
                if let Err(e) = tx.execute_batch(&ddl) {
                    let msg = e.to_string();
                    if schema
                        .dense_fields
                        .iter()
                        .any(|f| f.index_kind == VectorIndexKind::Ivf)
                        && (msg.contains("ivf") || msg.contains("IVF") || msg.contains("Could not parse"))
                    {
                        return Err(DslError::unsupported(
                            "index_kind=ivf",
                            format!("linked sqlite-vec build does not have experimental IVF enabled ({msg})"),
                            "use index_kind \"hnsw\", \"rescore\", \"diskann\", or \"flat\", or build bindings/rust with SQLITE_VEC_ENABLE_IVF",
                        ));
                    }
                    return Err(map_sqlite_err(e));
                }
            }

            tx.commit().map_err(map_sqlite_err)?;
            Ok(())
        })();

        if let Err(e) = init_result {
            drop(conn);
            for suffix in ["", "-wal", "-shm"] {
                let p = PathBuf::from(format!("{}{suffix}", path.display()));
                let _ = std::fs::remove_file(p);
            }
            return Err(e);
        }

        let reader = open_read_only(path)?;
        Ok(Self {
            index: index.to_string(),
            path: path.to_path_buf(),
            schema,
            models,
            writer: Mutex::new(conn),
            reader: Mutex::new(reader),
            vocab_cache: Mutex::new((-1, Vec::new())),
        })
    }

    pub fn open(
        index: &str,
        path: &Path,
        models: Arc<ModelRegistry>,
    ) -> Result<Self, DslError> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(map_sqlite_err)?;
        conn.busy_timeout(Duration::from_millis(5000))
            .map_err(map_sqlite_err)?;
        register_sqlite_vec(&conn)?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")
            .map_err(map_sqlite_err)?;

        let settings_json: String = conn
            .query_row("SELECT value FROM _meta WHERE key='settings'", [], |r| {
                r.get(0)
            })
            .map_err(map_sqlite_err)?;
        let settings: IndexSettings =
            serde_json::from_str(&settings_json).map_err(|e| DslError::Storage {
                reason: format!("corrupt _meta settings: {e}"),
            })?;

        let mut stmt = conn
            .prepare("SELECT field, options_json FROM _mappings ORDER BY field")
            .map_err(map_sqlite_err)?;
        let mut properties = BTreeMap::new();
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(map_sqlite_err)?;
        for row in rows {
            let (field, opts_json) = row.map_err(map_sqlite_err)?;
            let mapping: FieldMapping =
                serde_json::from_str(&opts_json).map_err(|e| DslError::Storage {
                    reason: format!("corrupt mapping for '{field}': {e}"),
                })?;
            properties.insert(field, mapping);
        }
        drop(stmt);

        let schema = ShardSchema::from_parts(settings, Mappings { properties });
        models.register_from_settings(
            &schema.settings.embedders,
            &schema.settings.rerankers,
            schema.default_dense_dim(),
        )?;

        let reader = open_read_only(path)?;
        Ok(Self {
            index: index.to_string(),
            path: path.to_path_buf(),
            schema,
            models,
            writer: Mutex::new(conn),
            reader: Mutex::new(reader),
            vocab_cache: Mutex::new((-1, Vec::new())),
        })
    }

    /// Validates a document and computes any auto-embeddings OUTSIDE the SQLite write lock.
    fn prepare_doc(&self, source: &Value) -> Result<Vec<(String, Option<String>, Vec<u8>)>, DslError> {
        let obj = source.as_object().ok_or_else(|| {
            DslError::invalid(
                "document source must be a JSON object",
                "pass a JSON object matching the index mapping",
            )
        })?;
        let mut vectors = Vec::new();
        for (field, mapping) in &self.schema.mappings.properties {
            match mapping.kind {
                FieldKind::KnnVector => {
                    let dim = mapping.dimension.unwrap_or(0);
                    if let Some(val) = obj.get(field).filter(|v| !v.is_null()) {
                        let arr = val.as_array().ok_or_else(|| {
                            DslError::invalid(
                                format!("knn_vector '{field}' expects float array"),
                                format!("provide an array of {dim} finite floats"),
                            )
                        })?;
                        if arr.len() != dim {
                            return Err(DslError::SpaceMismatch {
                                reason: format!(
                                    "field '{field}' expects {dim} dimensions, got {}",
                                    arr.len()
                                ),
                                hint: format!("supply a {dim}-dim vector matching the mapping"),
                            });
                        }
                        let mut bytes = Vec::with_capacity(dim * 4);
                        for item in arr {
                            let f = item.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
                                DslError::invalid(
                                    format!("knn_vector '{field}' contains non-finite value"),
                                    "ensure all vector elements are finite floats",
                                )
                            })?;
                            bytes.extend_from_slice(&(f as f32).to_le_bytes());
                        }
                        vectors.push((field.clone(), mapping.model_id.clone(), bytes));
                    } else if let (Some(src_field), Some(model_id)) =
                        (&mapping.source_field, &mapping.model_id)
                    {
                        if let Some(text) = obj.get(src_field).and_then(Value::as_str) {
                            let embedder = self.models.get_embedder(model_id).ok_or_else(|| {
                                DslError::SpaceMismatch {
                                    reason: format!(
                                        "auto-embed for '{field}' requires registered embedder '{model_id}'"
                                    ),
                                    hint: format!(
                                        "register embedder '{model_id}' in settings.embedders or supply '{field}' explicitly"
                                    ),
                                }
                            })?;
                            if embedder.dimensions() != dim {
                                return Err(DslError::SpaceMismatch {
                                    reason: format!(
                                        "embedder '{model_id}' produces {} dims, field '{field}' expects {dim}",
                                        embedder.dimensions()
                                    ),
                                    hint: "match embedder dimensions to mapping.dimension".into(),
                                });
                            }
                            let embedded = embedder.embed(&[text], None)?;
                            let vec_f32 = &embedded[0];
                            if vec_f32.len() != dim {
                                return Err(DslError::SpaceMismatch {
                                    reason: format!(
                                        "embedder '{model_id}' returned {} dims, expected {dim}",
                                        vec_f32.len()
                                    ),
                                    hint: "fix embedder output dimensions".into(),
                                });
                            }
                            let bytes: Vec<u8> =
                                vec_f32.iter().flat_map(|v| v.to_le_bytes()).collect();
                            vectors.push((field.clone(), Some(model_id.clone()), bytes));
                        }
                    }
                }
                FieldKind::SparseVector => {
                    if let Some(val) = obj.get(field).filter(|v| !v.is_null()) {
                        let blob = parse_sparse_json_value(field, val)?;
                        vectors.push((field.clone(), mapping.model_id.clone(), blob));
                    }
                }
                _ => {
                    let Some(val) = obj.get(field).filter(|v| !v.is_null()) else {
                        continue;
                    };
                    match mapping.kind {
                        FieldKind::Text | FieldKind::Keyword | FieldKind::Date => {
                            if !val.is_string() {
                                return Err(DslError::invalid(
                                    format!("field '{field}' expects string"),
                                    format!("provide a JSON string for '{field}'"),
                                ));
                            }
                        }
                        FieldKind::Long | FieldKind::Integer => {
                            if !val.is_i64() {
                                return Err(DslError::invalid(
                                    format!("field '{field}' expects integer"),
                                    format!("provide an integer for '{field}'"),
                                ));
                            }
                        }
                        FieldKind::Double | FieldKind::Float => {
                            if !val.is_f64() && !val.is_i64() {
                                return Err(DslError::invalid(
                                    format!("field '{field}' expects number"),
                                    format!("provide a numeric value for '{field}'"),
                                ));
                            }
                        }
                        FieldKind::Boolean => {
                            if !val.is_boolean() {
                                return Err(DslError::invalid(
                                    format!("field '{field}' expects boolean"),
                                    format!("provide true or false for '{field}'"),
                                ));
                            }
                        }
                        FieldKind::KnnVector | FieldKind::SparseVector => unreachable!(),
                    }
                }
            }
        }
        Ok(vectors)
    }

    fn sync_derived_row(&self, tx: &Connection, rowid: i64) -> Result<(), DslError> {
        let doc_row: Option<(i64, String)> = tx
            .query_row(
                "SELECT deleted, json(_source) FROM _docs WHERE rowid=?1",
                [rowid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(map_sqlite_err)?;

        let live_source: Option<Value> = match doc_row {
            Some((0, json_text)) => Some(serde_json::from_str(&json_text).map_err(|e| {
                DslError::Storage {
                    reason: format!("corrupt _source JSONB on rowid {rowid}: {e}"),
                }
            })?),
            _ => None,
        };

        if !self.schema.text_fields.is_empty() {
            tx.execute("DELETE FROM _fts WHERE rowid=?1", [rowid])
                .map_err(map_sqlite_err)?;
            if let Some(ref src) = live_source {
                let obj = src.as_object();
                let col_list = self
                    .schema
                    .text_fields
                    .iter()
                    .map(|f| format!("\"{f}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                let placeholders = (0..self.schema.text_fields.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!("INSERT INTO _fts(rowid, {col_list}) VALUES(?1, {placeholders})");
                let mut bind: Vec<SqlValue> = Vec::with_capacity(self.schema.text_fields.len() + 1);
                bind.push(SqlValue::Integer(rowid));
                for f in &self.schema.text_fields {
                    let text = obj
                        .and_then(|m| m.get(f))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    bind.push(SqlValue::Text(text));
                }
                tx.execute(&sql, rusqlite::params_from_iter(bind))
                    .map_err(map_sqlite_err)?;
            }
        }

        if !self.schema.dense_fields.is_empty() {
            tx.execute("DELETE FROM _vec WHERE rowid=?1", [rowid])
                .map_err(map_sqlite_err)?;
            if live_source.is_some() {
                let mut vec_blobs: Vec<(String, Vec<u8>)> = Vec::new();
                for meta in &self.schema.dense_fields {
                    let stored: Option<Vec<u8>> = tx
                        .query_row(
                            "SELECT vector FROM _source_vectors WHERE rowid=?1 AND field=?2",
                            params![rowid, meta.name],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(map_sqlite_err)?;
                    if let Some(b) = stored {
                        if b.len() != meta.dim * 4 {
                            return Err(DslError::Storage {
                                reason: format!(
                                    "stored vector '{}' has wrong byte length",
                                    meta.name
                                ),
                            });
                        }
                        vec_blobs.push((meta.name.clone(), b));
                    }
                }
                if vec_blobs.len() == self.schema.dense_fields.len() {
                    let col_list = vec_blobs
                        .iter()
                        .map(|(f, _)| format!("\"{f}\""))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let placeholders = (0..vec_blobs.len())
                        .map(|i| format!("?{}", i + 2))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sql =
                        format!("INSERT INTO _vec(rowid, {col_list}) VALUES(?1, {placeholders})");
                    let mut bind: Vec<SqlValue> = Vec::with_capacity(vec_blobs.len() + 1);
                    bind.push(SqlValue::Integer(rowid));
                    for (_, bytes) in vec_blobs {
                        bind.push(SqlValue::Blob(bytes));
                    }
                    tx.execute(&sql, rusqlite::params_from_iter(bind))
                        .map_err(map_sqlite_err)?;
                }
            }
        }

        if !self.schema.sparse_fields.is_empty() {
            tx.execute("DELETE FROM _sparse_postings WHERE rowid=?1", [rowid])
                .map_err(map_sqlite_err)?;
            if live_source.is_some() {
                for field in &self.schema.sparse_fields {
                    let stored: Option<Vec<u8>> = tx
                        .query_row(
                            "SELECT vector FROM _source_vectors WHERE rowid=?1 AND field=?2",
                            params![rowid, field],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(map_sqlite_err)?;
                    if let Some(blob) = stored {
                        // Use native sqlite-vec-sparse.c `vec_sparse_each()` to expand postings.
                        tx.execute(
                            "INSERT INTO _sparse_postings(field, term, rowid, weight) SELECT ?1, idx, ?2, value FROM vec_sparse_each(?3)",
                            params![field, rowid, blob],
                        )
                        .map_err(map_sqlite_err)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn undo(&self, target_request: &str, dry_run: bool) -> Result<UndoPlan, DslError> {
        if !self.schema.settings.versioned {
            return Err(DslError::unsupported(
                "_undo",
                "index was created with versioned=false",
                "re-create the index with settings.versioned=true to enable Session undo",
            ));
        }

        let mut conn = self.writer.lock().expect("writer lock");
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite_err)?;

        let row: Option<(i64, Vec<u8>)> = tx
            .query_row(
                "SELECT revision, capture FROM _requests WHERE id=?1",
                [target_request],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(map_sqlite_err)?;
        let (target_rev, capture) = row.ok_or_else(|| {
            DslError::invalid(
                format!("unknown request_id '{target_request}'"),
                "pass a request_id returned from an earlier versioned _bulk write",
            )
        })?;

        let already_undone: Option<String> = tx
            .query_row(
                "SELECT id FROM _requests WHERE undo_of=?1",
                [target_request],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sqlite_err)?;
        if already_undone.is_some() {
            return Err(DslError::Conflict {
                reason: format!("request '{target_request}' was already undone"),
                hint: "undo is single-use; submit a new write if you want to re-apply".into(),
            });
        }

        let mut stmt = tx
            .prepare("SELECT rowid FROM _changes WHERE request=?1 ORDER BY rowid")
            .map_err(map_sqlite_err)?;
        let rowids: Vec<i64> = stmt
            .query_map([target_request], |r| r.get(0))
            .map_err(map_sqlite_err)?
            .collect::<Result<_, _>>()
            .map_err(map_sqlite_err)?;
        drop(stmt);

        for &rid in &rowids {
            let later: Option<String> = tx
                .query_row(
                    "SELECT r.id FROM _changes c JOIN _requests r ON r.id=c.request WHERE c.rowid=?1 AND r.revision>?2 LIMIT 1",
                    params![rid, target_rev],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sqlite_err)?;
            if let Some(other) = later {
                return Err(DslError::Conflict {
                    reason: format!(
                        "cannot undo '{target_request}': later request '{other}' modified rowid {rid}"
                    ),
                    hint: format!("undo '{other}' first before undoing '{target_request}'"),
                });
            }
        }

        let mut affected_ids = Vec::with_capacity(rowids.len());
        for &rid in &rowids {
            if let Some(doc_id) = tx
                .query_row("SELECT doc_id FROM _docs WHERE rowid=?1", [rid], |r| {
                    r.get::<_, String>(0)
                })
                .optional()
                .map_err(map_sqlite_err)?
            {
                affected_ids.push(doc_id);
            }
        }

        if dry_run {
            tx.rollback().map_err(map_sqlite_err)?;
            return Ok(UndoPlan {
                affected_ids,
                revision: None,
            });
        }

        let mut inverted = Vec::new();
        invert_strm(&mut capture.as_slice(), &mut inverted).map_err(map_sqlite_err)?;

        let seq: i64 = tx
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM _meta WHERE key='sequence'",
                [],
                |r| r.get(0),
            )
            .map_err(map_sqlite_err)?;
        let new_rev = seq + 1;

        let undo_capture = {
            let mut session = Session::new(&tx).map_err(map_sqlite_err)?;
            session.attach(Some("_docs")).map_err(map_sqlite_err)?;
            session
                .attach(Some("_source_vectors"))
                .map_err(map_sqlite_err)?;
            tx.apply_strm(
                &mut inverted.as_slice(),
                None::<fn(&str) -> bool>,
                |_, _| ConflictAction::SQLITE_CHANGESET_ABORT,
            )
            .map_err(map_sqlite_err)?;
            let mut buf = Vec::new();
            session.changeset_strm(&mut buf).map_err(map_sqlite_err)?;
            buf
        };

        for &rid in &rowids {
            self.sync_derived_row(&tx, rid)?;
        }

        let undo_req_id = format!("undo:{target_request}:{new_rev}");
        tx.execute(
            "UPDATE _meta SET value=?1 WHERE key='sequence'",
            [new_rev.to_string()],
        )
        .map_err(map_sqlite_err)?;
        tx.execute(
            "INSERT INTO _requests(id,revision,receipt,capture,undo_of) VALUES(?1,?2,?3,?4,?5)",
            params![
                undo_req_id,
                new_rev,
                json!({"undo_of": target_request, "revision": new_rev}).to_string(),
                undo_capture,
                target_request,
            ],
        )
        .map_err(map_sqlite_err)?;
        for &rid in &rowids {
            tx.execute(
                "INSERT INTO _changes(request,rowid) VALUES(?1,?2)",
                params![undo_req_id, rid],
            )
            .map_err(map_sqlite_err)?;
        }
        tx.commit().map_err(map_sqlite_err)?;

        Ok(UndoPlan {
            affected_ids,
            revision: Some(new_rev),
        })
    }

    /// Recursively resolves `Query::Neural` into `Query::Knn` OUTSIDE any SQLite read transaction.
    fn resolve_neural_queries(
        &self,
        q: &Query,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Query, DslError> {
        match q {
            Query::Neural(n) => Ok(Query::Knn(self.resolve_neural(n, cancelled)?)),
            Query::Bool(b) => Ok(Query::Bool(vecsearch_dsl::BoolQuery {
                must: b
                    .must
                    .iter()
                    .map(|x| self.resolve_neural_queries(x, cancelled))
                    .collect::<Result<_, _>>()?,
                filter: b
                    .filter
                    .iter()
                    .map(|x| self.resolve_neural_queries(x, cancelled))
                    .collect::<Result<_, _>>()?,
                should: b
                    .should
                    .iter()
                    .map(|x| self.resolve_neural_queries(x, cancelled))
                    .collect::<Result<_, _>>()?,
                must_not: b
                    .must_not
                    .iter()
                    .map(|x| self.resolve_neural_queries(x, cancelled))
                    .collect::<Result<_, _>>()?,
            })),
            Query::Hybrid(h) => Ok(Query::Hybrid(vecsearch_dsl::HybridQuery {
                queries: h
                    .queries
                    .iter()
                    .map(|x| self.resolve_neural_queries(x, cancelled))
                    .collect::<Result<_, _>>()?,
                rrf_k: h.rrf_k,
                weights: h.weights.clone(),
            })),
            other => Ok(other.clone()),
        }
    }

    fn resolve_neural(
        &self,
        n: &NeuralQuery,
        cancelled: Option<&AtomicBool>,
    ) -> Result<KnnQuery, DslError> {
        let meta = self.schema.dense_field(&n.field).ok_or_else(|| {
            DslError::invalid(
                format!("field '{}' is not mapped as knn_vector", n.field),
                "declare the field as type \"knn_vector\" in PUT /{index}",
            )
        })?;
        let model_id = n
            .model_id
            .as_deref()
            .or(meta.model_id.as_deref())
            .ok_or_else(|| {
                DslError::SpaceMismatch {
                    reason: format!("neural query on '{}' has no configured model_id", n.field),
                    hint: "set model_id on the knn_vector mapping or neural query".into(),
                }
            })?;
        if let Some(ref mapped_id) = meta.model_id {
            if mapped_id != model_id {
                return Err(DslError::SpaceMismatch {
                    reason: format!(
                        "neural model_id '{model_id}' does not match field '{}' space '{mapped_id}'",
                        n.field
                    ),
                    hint: "never mix incompatible embedding models; query with the mapped model_id"
                        .into(),
                });
            }
        }
        if let (Some(req_rev), Some(mapped_rev)) = (&n.model_rev, &meta.model_rev) {
            if req_rev != mapped_rev {
                return Err(DslError::SpaceMismatch {
                    reason: format!(
                        "neural model_rev '{req_rev}' does not match field '{}' revision '{mapped_rev}'",
                        n.field
                    ),
                    hint: "re-index or query with the matching model_rev".into(),
                });
            }
        }
        let embedder = self.models.get_embedder(model_id).ok_or_else(|| {
            DslError::SpaceMismatch {
                reason: format!("embedder '{model_id}' is not registered"),
                hint: format!("configure settings.embedders.{model_id} or register it in Engine"),
            }
        })?;
        if embedder.dimensions() != meta.dim {
            return Err(DslError::SpaceMismatch {
                reason: format!(
                    "embedder '{model_id}' dims {} != mapped '{}' dims {}",
                    embedder.dimensions(),
                    n.field,
                    meta.dim
                ),
                hint: "align embedder dimensions with the knn_vector mapping".into(),
            });
        }
        let vecs = embedder.embed(&[&n.query_text], cancelled)?;
        let filter = match &n.filter {
            Some(f) => Some(Box::new(self.resolve_neural_queries(f, cancelled)?)),
            None => None,
        };
        Ok(KnnQuery {
            field: n.field.clone(),
            vector: vecs.into_iter().next().unwrap_or_default(),
            k: n.k,
            filter,
            model_id: Some(model_id.to_string()),
            model_rev: n.model_rev.clone().or_else(|| meta.model_rev.clone()),
        })
    }

    fn load_vocab(&self, conn: &Connection) -> Result<Vec<String>, DslError> {
        if self.schema.text_fields.is_empty() {
            return Ok(Vec::new());
        }
        let data_ver: i64 = conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .map_err(map_sqlite_err)?;
        let mut cache = self.vocab_cache.lock().expect("vocab cache");
        if cache.0 == data_ver {
            return Ok(cache.1.clone());
        }
        let mut stmt = conn
            .prepare("SELECT DISTINCT term FROM _fts_vocab ORDER BY term")
            .map_err(map_sqlite_err)?;
        let terms: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .map_err(map_sqlite_err)?
            .collect::<Result<_, _>>()
            .map_err(map_sqlite_err)?;
        *cache = (data_ver, terms.clone());
        Ok(terms)
    }

    fn expand_fts_query(
        &self,
        conn: &Connection,
        raw_text: &str,
        fields: Option<&[String]>,
        fuzziness: Option<&Fuzziness>,
    ) -> Result<String, DslError> {
        let tokens: Vec<String> = raw_text
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
            .collect();
        if tokens.is_empty() {
            return Ok(String::new());
        }

        let vocab = if fuzziness.is_some() {
            self.load_vocab(conn)?
        } else {
            Vec::new()
        };

        let mut parts = Vec::with_capacity(tokens.len());
        for tok in tokens {
            let max_dist = match fuzziness {
                None => 0,
                Some(Fuzziness::Distance(d)) => *d as usize,
                Some(Fuzziness::Auto(_)) => {
                    let len = tok.chars().count();
                    if len <= 2 {
                        0
                    } else if len <= 5 {
                        1
                    } else {
                        2
                    }
                }
            };

            let mut alts = vec![format!("\"{tok}\"*")];
            if max_dist > 0 {
                for term in &vocab {
                    if term != &tok && levenshtein(&tok, term, max_dist) <= max_dist {
                        alts.push(format!("\"{term}\""));
                        if alts.len() >= 12 {
                            break;
                        }
                    }
                }
            }
            let group = if alts.len() == 1 {
                alts.pop().unwrap()
            } else {
                format!("({})", alts.join(" OR "))
            };
            parts.push(group);
        }

        let expr = parts.join(" ");
        if let Some(cols) = fields {
            let valid: Vec<String> = cols
                .iter()
                .filter(|c| self.schema.text_fields.contains(*c))
                .map(|c| format!("\"{c}\""))
                .collect();
            if valid.is_empty() {
                return Err(DslError::invalid(
                    "none of the requested match fields are mapped as type 'text'",
                    "map text fields as type \"text\" in PUT /{index}",
                ));
            }
            Ok(format!("{{{}}} : ({expr})", valid.join(" ")))
        } else {
            Ok(expr)
        }
    }

    fn eval_query(
        &self,
        conn: &Connection,
        query: &Query,
        candidate_filter: Option<&HashSet<i64>>,
        cap: usize,
    ) -> Result<(Vec<(i64, f64)>, String, bool, u64), DslError> {
        match query {
            Query::MatchAll(_) => {
                let mut stmt = conn
                    .prepare("SELECT rowid FROM _docs WHERE deleted=0 ORDER BY rowid")
                    .map_err(map_sqlite_err)?;
                let mut out = Vec::new();
                let rows = stmt
                    .query_map([], |r| r.get::<_, i64>(0))
                    .map_err(map_sqlite_err)?;
                for row in rows {
                    let rid = row.map_err(map_sqlite_err)?;
                    if candidate_filter.is_none_or(|f| f.contains(&rid)) {
                        out.push((rid, 1.0));
                    }
                }
                let eval = out.len() as u64;
                Ok((out, "match_all".to_string(), false, eval))
            }
            Query::Match(map) => {
                let (field, mq) = map.iter().next().expect("validated match");
                let fts_expr = self.expand_fts_query(
                    conn,
                    mq.text(),
                    Some(std::slice::from_ref(field)),
                    mq.fuzziness(),
                )?;
                if fts_expr.is_empty() {
                    return Ok((Vec::new(), "fts5_bm25".to_string(), false, 0));
                }
                let mut stmt = conn
                    .prepare("SELECT rowid, -bm25(_fts) AS score FROM _fts WHERE _fts MATCH ?1 ORDER BY bm25(_fts), rowid LIMIT ?2")
                    .map_err(map_sqlite_err)?;
                let rows = stmt
                    .query_map(params![fts_expr, cap as i64], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
                    })
                    .map_err(map_sqlite_err)?;
                let mut out = Vec::new();
                for row in rows {
                    let (rid, score) = row.map_err(map_sqlite_err)?;
                    if candidate_filter.is_none_or(|f| f.contains(&rid)) {
                        out.push((rid, score.max(0.0001)));
                    }
                }
                let eval = out.len() as u64;
                let mode = if mq.fuzziness().is_some() {
                    "fts5_fuzzy_bm25"
                } else {
                    "fts5_bm25"
                };
                Ok((out, mode.to_string(), false, eval))
            }
            Query::MultiMatch(mm) => {
                let fts_expr = self.expand_fts_query(
                    conn,
                    &mm.query,
                    Some(&mm.fields),
                    mm.fuzziness.as_ref(),
                )?;
                if fts_expr.is_empty() {
                    return Ok((Vec::new(), "fts5_bm25".to_string(), false, 0));
                }
                let mut stmt = conn
                    .prepare("SELECT rowid, -bm25(_fts) AS score FROM _fts WHERE _fts MATCH ?1 ORDER BY bm25(_fts), rowid LIMIT ?2")
                    .map_err(map_sqlite_err)?;
                let rows = stmt
                    .query_map(params![fts_expr, cap as i64], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
                    })
                    .map_err(map_sqlite_err)?;
                let mut out = Vec::new();
                for row in rows {
                    let (rid, score) = row.map_err(map_sqlite_err)?;
                    if candidate_filter.is_none_or(|f| f.contains(&rid)) {
                        out.push((rid, score.max(0.0001)));
                    }
                }
                let eval = out.len() as u64;
                Ok((out, "fts5_multi_match".to_string(), false, eval))
            }
            Query::Term(map) => {
                let (field, tq) = map.iter().next().expect("validated term");
                let ids = self.eval_filter_field(conn, field, |val| val == Some(tq.value()))?;
                let out: Vec<(i64, f64)> = ids
                    .into_iter()
                    .filter(|r| candidate_filter.is_none_or(|f| f.contains(r)))
                    .map(|r| (r, 1.0))
                    .collect();
                let eval = out.len() as u64;
                Ok((out, "filter_term".to_string(), false, eval))
            }
            Query::Terms(tq) => {
                let (field, vals) = tq.0.iter().next().expect("validated terms");
                let ids = self.eval_filter_field(conn, field, |val| {
                    val.is_some_and(|v| vals.iter().any(|cand| cand == v))
                })?;
                let out: Vec<(i64, f64)> = ids
                    .into_iter()
                    .filter(|r| candidate_filter.is_none_or(|f| f.contains(r)))
                    .map(|r| (r, 1.0))
                    .collect();
                let eval = out.len() as u64;
                Ok((out, "filter_terms".to_string(), false, eval))
            }
            Query::Range(rq) => {
                let (field, bound) = rq.0.iter().next().expect("validated range");
                let ids = self.eval_filter_field(conn, field, |val| match_range(val, bound))?;
                let out: Vec<(i64, f64)> = ids
                    .into_iter()
                    .filter(|r| candidate_filter.is_none_or(|f| f.contains(r)))
                    .map(|r| (r, 1.0))
                    .collect();
                let eval = out.len() as u64;
                Ok((out, "filter_range".to_string(), false, eval))
            }
            Query::Exists(eq) => {
                let ids = self.eval_filter_field(conn, &eq.field, |val| {
                    val.is_some_and(|v| !v.is_null())
                })?;
                let out: Vec<(i64, f64)> = ids
                    .into_iter()
                    .filter(|r| candidate_filter.is_none_or(|f| f.contains(r)))
                    .map(|r| (r, 1.0))
                    .collect();
                let eval = out.len() as u64;
                Ok((out, "filter_exists".to_string(), false, eval))
            }
            Query::Knn(knn) => self.eval_knn(conn, knn, candidate_filter),
            Query::Neural(_) => unreachable!("resolved before opening read transaction"),
            Query::SparseVector(sv) => self.eval_sparse(conn, sv, candidate_filter),
            Query::Bool(b) => {
                let mut allowed: Option<HashSet<i64>> = candidate_filter.cloned();
                let mut total_eval = 0u64;

                for f in &b.filter {
                    let (rows, _, _, ev) = self.eval_query(conn, f, allowed.as_ref(), 100_000)?;
                    total_eval += ev;
                    let set: HashSet<i64> = rows.into_iter().map(|(r, _)| r).collect();
                    allowed = Some(match allowed {
                        Some(prev) => prev.intersection(&set).copied().collect(),
                        None => set,
                    });
                }

                let mut excluded: HashSet<i64> = HashSet::new();
                for mn in &b.must_not {
                    let (rows, _, _, ev) = self.eval_query(conn, mn, allowed.as_ref(), 100_000)?;
                    total_eval += ev;
                    excluded.extend(rows.into_iter().map(|(r, _)| r));
                }
                if !excluded.is_empty() {
                    if let Some(ref mut set) = allowed {
                        set.retain(|r| !excluded.contains(r));
                    }
                }

                let mut scores: HashMap<i64, f64> = HashMap::new();
                let mut approx = false;
                if !b.must.is_empty() {
                    let mut active_set: Option<HashSet<i64>> = allowed.clone();
                    for m in &b.must {
                        let (rows, _, a, ev) = self.eval_query(conn, m, active_set.as_ref(), cap)?;
                        approx |= a;
                        total_eval += ev;
                        let next_set: HashSet<i64> = rows.iter().map(|(r, _)| *r).collect();
                        for (r, s) in rows {
                            if !excluded.contains(&r) {
                                *scores.entry(r).or_insert(0.0) += s;
                            }
                        }
                        active_set = Some(match active_set {
                            Some(prev) => prev.intersection(&next_set).copied().collect(),
                            None => next_set,
                        });
                    }
                    if let Some(keep) = active_set {
                        scores.retain(|r, _| keep.contains(r) && !excluded.contains(r));
                    }
                } else if !b.should.is_empty() {
                    for sh in &b.should {
                        let (rows, _, a, ev) = self.eval_query(conn, sh, allowed.as_ref(), cap)?;
                        approx |= a;
                        total_eval += ev;
                        for (r, s) in rows {
                            if !excluded.contains(&r) {
                                *scores.entry(r).or_insert(0.0) += s;
                            }
                        }
                    }
                } else if let Some(set) = allowed {
                    for r in set {
                        if !excluded.contains(&r) {
                            scores.insert(r, 1.0);
                        }
                    }
                } else {
                    let (rows, _, _, ev) = self.eval_query(
                        conn,
                        &Query::MatchAll(vecsearch_dsl::query::MatchAllQuery {}),
                        None,
                        cap,
                    )?;
                    total_eval += ev;
                    for (r, s) in rows {
                        if !excluded.contains(&r) {
                            scores.insert(r, s);
                        }
                    }
                }

                if !b.must.is_empty() && !b.should.is_empty() {
                    let filter_keys: HashSet<i64> = scores.keys().copied().collect();
                    for sh in &b.should {
                        let (rows, _, a, ev) =
                            self.eval_query(conn, sh, Some(&filter_keys), cap)?;
                        approx |= a;
                        total_eval += ev;
                        for (r, s) in rows {
                            if let Some(slot) = scores.get_mut(&r) {
                                *slot += s;
                            }
                        }
                    }
                }

                let mut out: Vec<(i64, f64)> = scores.into_iter().collect();
                out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                Ok((out, "bool".to_string(), approx, total_eval))
            }
            Query::Hybrid(h) => {
                let mut fused: HashMap<i64, f64> = HashMap::new();
                let mut approx = false;
                let mut total_eval = 0u64;
                for (branch_idx, sub) in h.queries.iter().enumerate() {
                    let weight = h
                        .weights
                        .as_ref()
                        .and_then(|w| w.get(branch_idx).copied())
                        .unwrap_or(1.0);
                    let (rows, _, a, ev) = self.eval_query(conn, sub, candidate_filter, cap)?;
                    approx |= a;
                    total_eval += ev;
                    for (rank, (rid, _)) in rows.into_iter().enumerate() {
                        *fused.entry(rid).or_insert(0.0) +=
                            weight / (h.rrf_k + (rank as f64 + 1.0));
                    }
                }
                let mut out: Vec<(i64, f64)> = fused.into_iter().collect();
                out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                Ok((out, "hybrid_rrf".to_string(), approx, total_eval))
            }
        }
    }

    fn eval_sparse(
        &self,
        conn: &Connection,
        sv: &SparseVectorQuery,
        outer_filter: Option<&HashSet<i64>>,
    ) -> Result<(Vec<(i64, f64)>, String, bool, u64), DslError> {
        if !self.schema.sparse_fields.contains(&sv.field) {
            return Err(DslError::invalid(
                format!("field '{}' is not mapped as sparse_vector", sv.field),
                "declare the field as type \"sparse_vector\" in PUT /{index}",
            ));
        }

        let mut combined_filter = outer_filter.cloned();
        if let Some(inner_f) = &sv.filter {
            let (rows, _, _, _) =
                self.eval_query(conn, inner_f, combined_filter.as_ref(), 100_000)?;
            let set: HashSet<i64> = rows.into_iter().map(|(r, _)| r).collect();
            combined_filter = Some(match combined_filter {
                Some(prev) => prev.intersection(&set).copied().collect(),
                None => set,
            });
        }

        if combined_filter.as_ref().is_some_and(HashSet::is_empty) {
            return Ok((Vec::new(), "sparse_inverted_dot".to_string(), false, 0));
        }

        let qblob = pack_sparse_blob(&sv.tokens);
        if qblob.is_empty() {
            return Ok((Vec::new(), "sparse_inverted_dot".to_string(), false, 0));
        }

        let rows: Vec<(i64, f64)> = if let Some(allowed) = combined_filter {
            let placeholders = (0..allowed.len())
                .map(|i| format!("?{}", i + 4))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT p.rowid, SUM(p.weight * q.value) AS score
                 FROM vec_sparse_each(?1) q
                 JOIN _sparse_postings p ON p.field = ?2 AND p.term = q.idx
                 WHERE p.rowid IN ({placeholders})
                 GROUP BY p.rowid
                 ORDER BY score DESC, p.rowid ASC
                 LIMIT ?3"
            );
            let mut bind: Vec<SqlValue> = Vec::with_capacity(allowed.len() + 3);
            bind.push(SqlValue::Blob(qblob));
            bind.push(SqlValue::Text(sv.field.clone()));
            bind.push(SqlValue::Integer(sv.k as i64));
            let mut sorted: Vec<i64> = allowed.into_iter().collect();
            sorted.sort_unstable();
            for id in sorted {
                bind.push(SqlValue::Integer(id));
            }
            let mut stmt = conn.prepare(&sql).map_err(map_sqlite_err)?;
            let mapped = stmt
                .query_map(rusqlite::params_from_iter(bind), |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
                })
                .map_err(map_sqlite_err)?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sqlite_err)?
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT p.rowid, SUM(p.weight * q.value) AS score
                     FROM vec_sparse_each(?1) q
                     JOIN _sparse_postings p ON p.field = ?2 AND p.term = q.idx
                     GROUP BY p.rowid
                     ORDER BY score DESC, p.rowid ASC
                     LIMIT ?3",
                )
                .map_err(map_sqlite_err)?;
            let mapped = stmt
                .query_map(params![qblob, sv.field, sv.k as i64], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
                })
                .map_err(map_sqlite_err)?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sqlite_err)?
        };

        let eval = rows.len() as u64;
        Ok((rows, "sparse_inverted_dot".to_string(), false, eval))
    }

    fn eval_knn(
        &self,
        conn: &Connection,
        knn: &KnnQuery,
        outer_filter: Option<&HashSet<i64>>,
    ) -> Result<(Vec<(i64, f64)>, String, bool, u64), DslError> {
        let Some(meta) = self.schema.dense_field(&knn.field) else {
            return Err(DslError::invalid(
                format!("field '{}' is not mapped as knn_vector", knn.field),
                "declare the field as type \"knn_vector\" with dimension in PUT /{index}",
            ));
        };
        if knn.vector.len() != meta.dim {
            return Err(DslError::SpaceMismatch {
                reason: format!(
                    "knn query vector for '{}' has {} dims, expected {}",
                    knn.field,
                    knn.vector.len(),
                    meta.dim
                ),
                hint: format!("supply a {}-dim query vector", meta.dim),
            });
        }
        if let Some(ref expected_model) = knn.model_id {
            if meta.model_id.as_deref() != Some(expected_model.as_str()) {
                return Err(DslError::SpaceMismatch {
                    reason: format!(
                        "query model_id '{expected_model}' does not match field '{}' model {:?}",
                        knn.field, meta.model_id
                    ),
                    hint: "use the embedding model registered for this vector space".into(),
                });
            }
        }
        if let Some(ref expected_rev) = knn.model_rev {
            if meta.model_rev.as_deref() != Some(expected_rev.as_str()) {
                return Err(DslError::SpaceMismatch {
                    reason: format!(
                        "query model_rev '{expected_rev}' does not match field '{}' revision {:?}",
                        knn.field, meta.model_rev
                    ),
                    hint: "use the model revision registered for this vector space".into(),
                });
            }
        }

        let mut combined_filter = outer_filter.cloned();
        if let Some(inner_f) = &knn.filter {
            let (rows, _, _, _) =
                self.eval_query(conn, inner_f, combined_filter.as_ref(), 100_000)?;
            let set: HashSet<i64> = rows.into_iter().map(|(r, _)| r).collect();
            combined_filter = Some(match combined_filter {
                Some(prev) => prev.intersection(&set).copied().collect(),
                None => set,
            });
        }

        let mode = format!("vec0_knn_{:?}", meta.index_kind).to_lowercase();
        let approx = !matches!(meta.index_kind, VectorIndexKind::Flat);

        let qbytes: Vec<u8> = knn.vector.iter().flat_map(|v| v.to_le_bytes()).collect();
        let rows: Vec<(i64, f64)> = if let Some(allowed) = combined_filter {
            if allowed.is_empty() {
                return Ok((Vec::new(), mode, approx, 0));
            }
            let placeholders = (0..allowed.len())
                .map(|i| format!("?{}", i + 3))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT rowid, distance FROM _vec WHERE \"{}\" MATCH ?1 AND k = ?2 AND rowid IN ({placeholders})",
                knn.field
            );
            let mut bind: Vec<SqlValue> = Vec::with_capacity(allowed.len() + 2);
            bind.push(SqlValue::Blob(qbytes));
            bind.push(SqlValue::Integer(knn.k as i64));
            let mut sorted_ids: Vec<i64> = allowed.into_iter().collect();
            sorted_ids.sort_unstable();
            for id in sorted_ids {
                bind.push(SqlValue::Integer(id));
            }
            let mut stmt = conn.prepare(&sql).map_err(map_sqlite_err)?;
            let mapped = stmt
                .query_map(rusqlite::params_from_iter(bind), |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
                })
                .map_err(map_sqlite_err)?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sqlite_err)?
        } else {
            let sql = format!(
                "SELECT rowid, distance FROM _vec WHERE \"{}\" MATCH ?1 AND k = ?2",
                knn.field
            );
            let mut stmt = conn.prepare(&sql).map_err(map_sqlite_err)?;
            let mapped = stmt
                .query_map(params![qbytes, knn.k as i64], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
                })
                .map_err(map_sqlite_err)?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sqlite_err)?
        };

        let scored: Vec<(i64, f64)> = rows
            .into_iter()
            .map(|(rid, d)| (rid, 1.0 / (1.0 + d.max(0.0))))
            .collect();
        let eval = scored.len() as u64;
        Ok((scored, mode, approx, eval))
    }

    fn eval_filter_field<F>(
        &self,
        conn: &Connection,
        field: &str,
        pred: F,
    ) -> Result<Vec<i64>, DslError>
    where
        F: Fn(Option<&Value>) -> bool,
    {
        if !self.schema.mappings.properties.contains_key(field) {
            return Err(DslError::invalid(
                format!("unknown mapped field '{field}'"),
                "declare the field in PUT /{index} mappings.properties",
            ));
        }
        let path = format!("$.{field}");
        let mut stmt = conn
            .prepare("SELECT rowid, json_extract(_source, ?1) FROM _docs WHERE deleted=0")
            .map_err(map_sqlite_err)?;
        let rows = stmt
            .query_map([path], |r| {
                let rid: i64 = r.get(0)?;
                let raw: SqlValue = r.get(1)?;
                Ok((rid, sql_to_json(raw)))
            })
            .map_err(map_sqlite_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (rid, val) = row.map_err(map_sqlite_err)?;
            if pred(val.as_ref()) {
                out.push(rid);
            }
        }
        Ok(out)
    }

    fn compute_aggs(
        &self,
        conn: &Connection,
        aggs: &BTreeMap<String, AggSpec>,
        matched_rowids: &[i64],
    ) -> Result<BTreeMap<String, AggResult>, DslError> {
        let mut out = BTreeMap::new();
        if aggs.is_empty() {
            return Ok(out);
        }
        let mut docs: Vec<Value> = Vec::with_capacity(matched_rowids.len());
        if !matched_rowids.is_empty() {
            let mut stmt = conn
                .prepare("SELECT json(_source) FROM _docs WHERE rowid=?1 AND deleted=0")
                .map_err(map_sqlite_err)?;
            for &rid in matched_rowids {
                if let Some(txt) = stmt
                    .query_row([rid], |r| r.get::<_, String>(0))
                    .optional()
                    .map_err(map_sqlite_err)?
                {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        docs.push(v);
                    }
                }
            }
        }

        for (name, spec) in aggs {
            match spec {
                AggSpec::Terms(t) => {
                    let mut counts: BTreeMap<String, (Value, u64)> = BTreeMap::new();
                    for doc in &docs {
                        if let Some(val) = doc.get(&t.field).filter(|v| !v.is_null()) {
                            let k = val.to_string();
                            let entry = counts.entry(k).or_insert_with(|| (val.clone(), 0));
                            entry.1 += 1;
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
                AggSpec::Range(r) => {
                    let mut buckets = Vec::with_capacity(r.ranges.len());
                    for def in &r.ranges {
                        let mut count = 0u64;
                        for doc in &docs {
                            if let Some(num) = doc.get(&r.field).and_then(Value::as_f64) {
                                let ge = def.from.is_none_or(|f| num >= f);
                                let lt = def.to.is_none_or(|t| num < t);
                                if ge && lt {
                                    count += 1;
                                }
                            }
                        }
                        let key = def.key.clone().unwrap_or_else(|| {
                            format!(
                                "{}-{}",
                                def.from.map(|v| v.to_string()).unwrap_or_else(|| "*".into()),
                                def.to.map(|v| v.to_string()).unwrap_or_else(|| "*".into())
                            )
                        });
                        buckets.push(AggBucket {
                            key: Value::String(key),
                            doc_count: count,
                        });
                    }
                    out.insert(name.clone(), AggResult::Buckets { buckets });
                }
                AggSpec::DateHistogram(dh) => {
                    let step_secs = parse_interval_secs(&dh.fixed_interval)?;
                    let mut counts: BTreeMap<i64, u64> = BTreeMap::new();
                    for doc in &docs {
                        if let Some(ts) = doc.get(&dh.field).and_then(Value::as_i64) {
                            let bucket = ts.div_euclid(step_secs) * step_secs;
                            *counts.entry(bucket).or_insert(0) += 1;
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
                AggSpec::Stats(s) => {
                    let mut count = 0u64;
                    let mut sum = 0.0f64;
                    let mut min: Option<f64> = None;
                    let mut max: Option<f64> = None;
                    for doc in &docs {
                        if let Some(num) = doc.get(&s.field).and_then(Value::as_f64) {
                            count += 1;
                            sum += num;
                            min = Some(min.map_or(num, |m| m.min(num)));
                            max = Some(max.map_or(num, |m| m.max(num)));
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
        Ok(out)
    }
}

impl ShardTransport for LocalShard {
    fn info(&self) -> Result<IndexInfo, DslError> {
        let conn = self.reader.lock().expect("reader lock");
        let (live, deleted): (u64, u64) = conn
            .query_row(
                "SELECT coalesce(sum(CASE WHEN deleted=0 THEN 1 ELSE 0 END),0), coalesce(sum(CASE WHEN deleted=1 THEN 1 ELSE 0 END),0) FROM _docs",
                [],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
            .map_err(map_sqlite_err)?;
        Ok(IndexInfo {
            index: self.index.clone(),
            docs_count: live,
            deleted_count: deleted,
            shards: self.schema.settings.number_of_shards,
            versioned: self.schema.settings.versioned,
            storage: self.schema.settings.storage,
            fields: self.schema.mappings.properties.len(),
        })
    }

    fn get_doc(&self, id: &str) -> Result<Value, DslError> {
        let conn = self.reader.lock().expect("reader lock");
        let row: Option<(i64, String)> = conn
            .query_row(
                "SELECT rev, json(_source) FROM _docs WHERE doc_id=?1 AND deleted=0",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(map_sqlite_err)?;
        let Some((rev, json_text)) = row else {
            return Err(DslError::DocNotFound {
                index: self.index.clone(),
                id: id.to_string(),
            });
        };
        let source: Value = serde_json::from_str(&json_text).map_err(|e| DslError::Storage {
            reason: e.to_string(),
        })?;
        Ok(json!({
            "_index": self.index,
            "_id": id,
            "_version": rev,
            "found": true,
            "_source": source
        }))
    }

    fn bulk(
        &self,
        ops: &[BulkOp],
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        let start = Instant::now();
        // Prepare vectors and auto-embeddings outside the SQLite write lock.
        let mut prepared = Vec::with_capacity(ops.len());
        for op in ops {
            let vectors = match op.action {
                BulkAction::Index | BulkAction::Create => {
                    let src = op.source.as_ref().ok_or_else(|| {
                        DslError::invalid("missing document source", "provide a JSON object")
                    })?;
                    self.prepare_doc(src)?
                }
                BulkAction::Delete => Vec::new(),
            };
            prepared.push((op, vectors));
        }

        let mut conn = self.writer.lock().expect("writer lock");
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite_err)?;

        if self.schema.settings.versioned {
            if let Some(req_id) = request_id {
                if let Some(receipt) = tx
                    .query_row(
                        "SELECT receipt FROM _requests WHERE id=?1",
                        [req_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(map_sqlite_err)?
                {
                    let parsed: BulkResponse =
                        serde_json::from_str(&receipt).map_err(|e| DslError::Storage {
                            reason: e.to_string(),
                        })?;
                    return Ok(parsed);
                }
            }
        }

        let seq: i64 = tx
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM _meta WHERE key='sequence'",
                [],
                |r| r.get(0),
            )
            .map_err(map_sqlite_err)?;
        let next_rev = seq + 1;

        let mut items = Vec::with_capacity(prepared.len());
        let mut changed_rowids: Vec<i64> = Vec::new();
        let mut any_error = false;

        let capture_bytes = {
            let mut session = if self.schema.settings.versioned && !dry_run {
                let mut s = Session::new(&tx).map_err(map_sqlite_err)?;
                s.attach(Some("_docs")).map_err(map_sqlite_err)?;
                s.attach(Some("_source_vectors")).map_err(map_sqlite_err)?;
                Some(s)
            } else {
                None
            };

            for (op, vectors) in prepared {
                let existing: Option<(i64, i64)> = tx
                    .query_row(
                        "SELECT rowid, deleted FROM _docs WHERE doc_id=?1",
                        [&op.id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(map_sqlite_err)?;

                match op.action {
                    BulkAction::Create => {
                        if matches!(existing, Some((_, 0))) {
                            any_error = true;
                            items.push(BulkItemResult {
                                action: op.action,
                                id: op.id.clone(),
                                status: 409,
                                result: "conflict".to_string(),
                                error: Some("document already exists".to_string()),
                            });
                            continue;
                        }
                        if dry_run {
                            items.push(BulkItemResult {
                                action: op.action,
                                id: op.id.clone(),
                                status: 201,
                                result: "would_create".to_string(),
                                error: None,
                            });
                            continue;
                        }
                        let src_json = serde_json::to_string(op.source.as_ref().unwrap())
                            .expect("serialize source");
                        let rowid = if let Some((rid, _)) = existing {
                            tx.execute(
                                "UPDATE _docs SET rev=?1, deleted=0, _source=jsonb(?2) WHERE rowid=?3",
                                params![next_rev, src_json, rid],
                            )
                            .map_err(map_sqlite_err)?;
                            rid
                        } else {
                            tx.execute(
                                "INSERT INTO _docs(doc_id, rev, deleted, _source) VALUES(?1, ?2, 0, jsonb(?3))",
                                params![op.id, next_rev, src_json],
                            )
                            .map_err(map_sqlite_err)?;
                            tx.last_insert_rowid()
                        };
                        tx.execute("DELETE FROM _source_vectors WHERE rowid=?1", [rowid])
                            .map_err(map_sqlite_err)?;
                        for (field, model_id, bytes) in vectors {
                            tx.execute(
                                "INSERT INTO _source_vectors(rowid,field,model_id,vector) VALUES(?1,?2,?3,?4)",
                                params![rowid, field, model_id, bytes],
                            )
                            .map_err(map_sqlite_err)?;
                        }
                        changed_rowids.push(rowid);
                        items.push(BulkItemResult {
                            action: op.action,
                            id: op.id.clone(),
                            status: 201,
                            result: "created".to_string(),
                            error: None,
                        });
                    }
                    BulkAction::Index => {
                        let existed_live = matches!(existing, Some((_, 0)));
                        if dry_run {
                            items.push(BulkItemResult {
                                action: op.action,
                                id: op.id.clone(),
                                status: if existed_live { 200 } else { 201 },
                                result: if existed_live {
                                    "would_update"
                                } else {
                                    "would_create"
                                }
                                .to_string(),
                                error: None,
                            });
                            continue;
                        }
                        let src_json = serde_json::to_string(op.source.as_ref().unwrap())
                            .expect("serialize source");
                        let rowid = if let Some((rid, _)) = existing {
                            tx.execute(
                                "UPDATE _docs SET rev=?1, deleted=0, _source=jsonb(?2) WHERE rowid=?3",
                                params![next_rev, src_json, rid],
                            )
                            .map_err(map_sqlite_err)?;
                            rid
                        } else {
                            tx.execute(
                                "INSERT INTO _docs(doc_id, rev, deleted, _source) VALUES(?1, ?2, 0, jsonb(?3))",
                                params![op.id, next_rev, src_json],
                            )
                            .map_err(map_sqlite_err)?;
                            tx.last_insert_rowid()
                        };
                        tx.execute("DELETE FROM _source_vectors WHERE rowid=?1", [rowid])
                            .map_err(map_sqlite_err)?;
                        for (field, model_id, bytes) in vectors {
                            tx.execute(
                                "INSERT INTO _source_vectors(rowid,field,model_id,vector) VALUES(?1,?2,?3,?4)",
                                params![rowid, field, model_id, bytes],
                            )
                            .map_err(map_sqlite_err)?;
                        }
                        changed_rowids.push(rowid);
                        items.push(BulkItemResult {
                            action: op.action,
                            id: op.id.clone(),
                            status: if existed_live { 200 } else { 201 },
                            result: if existed_live { "updated" } else { "created" }.to_string(),
                            error: None,
                        });
                    }
                    BulkAction::Delete => {
                        let Some((rid, 0)) = existing else {
                            items.push(BulkItemResult {
                                action: op.action,
                                id: op.id.clone(),
                                status: 404,
                                result: "not_found".to_string(),
                                error: None,
                            });
                            continue;
                        };
                        if dry_run {
                            items.push(BulkItemResult {
                                action: op.action,
                                id: op.id.clone(),
                                status: 200,
                                result: "would_delete".to_string(),
                                error: None,
                            });
                            continue;
                        }
                        tx.execute(
                            "UPDATE _docs SET rev=?1, deleted=1 WHERE rowid=?2",
                            params![next_rev, rid],
                        )
                        .map_err(map_sqlite_err)?;
                        tx.execute("DELETE FROM _source_vectors WHERE rowid=?1", [rid])
                            .map_err(map_sqlite_err)?;
                        changed_rowids.push(rid);
                        items.push(BulkItemResult {
                            action: op.action,
                            id: op.id.clone(),
                            status: 200,
                            result: "deleted".to_string(),
                            error: None,
                        });
                    }
                }
            }

            if let Some(ref mut s) = session {
                let mut buf = Vec::new();
                s.changeset_strm(&mut buf).map_err(map_sqlite_err)?;
                Some(buf)
            } else {
                None
            }
        };

        if dry_run {
            tx.rollback().map_err(map_sqlite_err)?;
            return Ok(BulkResponse {
                took: start.elapsed().as_millis() as u64,
                errors: any_error,
                dry_run: true,
                request_id: request_id.map(ToOwned::to_owned),
                revision: None,
                items,
            });
        }

        let mut dedup_rowids = changed_rowids;
        dedup_rowids.sort_unstable();
        dedup_rowids.dedup();
        for &rid in &dedup_rowids {
            self.sync_derived_row(&tx, rid)?;
        }

        tx.execute(
            "UPDATE _meta SET value=?1 WHERE key='sequence'",
            [next_rev.to_string()],
        )
        .map_err(map_sqlite_err)?;

        let effective_req_id = if self.schema.settings.versioned {
            Some(
                request_id
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("rev-{next_rev}")),
            )
        } else {
            request_id.map(ToOwned::to_owned)
        };

        let response = BulkResponse {
            took: start.elapsed().as_millis() as u64,
            errors: any_error,
            dry_run: false,
            request_id: effective_req_id.clone(),
            revision: Some(next_rev),
            items,
        };

        if self.schema.settings.versioned {
            let req_id = effective_req_id.expect("versioned request_id");
            let receipt_json = serde_json::to_string(&response).expect("serialize BulkResponse");
            tx.execute(
                "INSERT INTO _requests(id,revision,receipt,capture,undo_of) VALUES(?1,?2,?3,?4,NULL)",
                params![
                    req_id,
                    next_rev,
                    receipt_json,
                    capture_bytes.unwrap_or_default()
                ],
            )
            .map_err(map_sqlite_err)?;
            for &rid in &dedup_rowids {
                tx.execute(
                    "INSERT INTO _changes(request,rowid) VALUES(?1,?2)",
                    params![req_id, rid],
                )
                .map_err(map_sqlite_err)?;
            }
        }

        tx.commit().map_err(map_sqlite_err)?;
        Ok(response)
    }

    fn search(
        &self,
        req: &SearchRequest,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<SearchResponse, DslError> {
        req.validate()?;
        let start = Instant::now();
        let cancel_ref = cancelled.as_deref();

        // 1. Resolve any Query::Neural embeddings OUTSIDE the SQLite read transaction.
        let effective_raw = match (&req.query, &req.knn) {
            (Some(q), Some(k)) => Query::Hybrid(vecsearch_dsl::HybridQuery {
                queries: vec![q.clone(), Query::Knn(k.clone())],
                rrf_k: 60.0,
                weights: None,
            }),
            (Some(q), None) => q.clone(),
            (None, Some(k)) => Query::Knn(k.clone()),
            (None, None) => Query::MatchAll(vecsearch_dsl::query::MatchAllQuery {}),
        };
        let effective_query = self.resolve_neural_queries(&effective_raw, cancel_ref)?;

        // 2. Execute SQLite read snapshot cleanly and release lock before any reranker runs.
        let (mut hits, total_matches, aggregations, mut mode, approximate, candidates_evaluated) = {
            let conn = self.reader.lock().expect("reader lock");
            if let Some(ref flag) = cancelled {
                if flag.load(Ordering::SeqCst) {
                    return Err(DslError::Cancelled);
                }
                let flag_clone = flag.clone();
                conn.progress_handler(128, Some(move || flag_clone.load(Ordering::SeqCst)))
                    .map_err(map_sqlite_err)?;
            }

            let res = (|| -> Result<_, DslError> {
                let tx = conn.unchecked_transaction().map_err(map_sqlite_err)?;
                let rerank_window = req
                    .rescore
                    .as_ref()
                    .map(|r| r.window_size)
                    .unwrap_or(0);
                let fetch_limit = (req.from + req.size).max(rerank_window).max(100);
                let (mut scored, mode, approximate, candidates_evaluated) =
                    self.eval_query(&tx, &effective_query, None, fetch_limit)?;

                let total_matches = scored.len() as u64;
                let matched_rowids: Vec<i64> = scored.iter().map(|(r, _)| *r).collect();
                let aggregations = self.compute_aggs(&tx, &req.aggs, &matched_rowids)?;

                if !req.sort.is_empty() {
                    let mut sort_vals: HashMap<i64, Vec<Option<Value>>> =
                        HashMap::with_capacity(scored.len());
                    for &(rid, _) in &scored {
                        let json_text: String = tx
                            .query_row(
                                "SELECT json(_source) FROM _docs WHERE rowid=?1",
                                [rid],
                                |r| r.get(0),
                            )
                            .map_err(map_sqlite_err)?;
                        let val: Value = serde_json::from_str(&json_text).unwrap_or(Value::Null);
                        let mut keys = Vec::with_capacity(req.sort.len());
                        for spec in &req.sort {
                            if let Some((field, _)) = spec.0.iter().next() {
                                keys.push(val.get(field).cloned());
                            }
                        }
                        sort_vals.insert(rid, keys);
                    }
                    scored.sort_by(|a, b| {
                        let ka = &sort_vals[&a.0];
                        let kb = &sort_vals[&b.0];
                        for (idx, spec) in req.sort.iter().enumerate() {
                            if let Some((_, order)) = spec.0.iter().next() {
                                let ord = compare_json_opt(ka[idx].as_ref(), kb[idx].as_ref());
                                let ord = match order {
                                    SortOrder::Asc => ord,
                                    SortOrder::Desc => ord.reverse(),
                                };
                                if ord != std::cmp::Ordering::Equal {
                                    return ord;
                                }
                            }
                        }
                        b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0))
                    });
                }

                let take_count = if req.rescore.is_some() {
                    (req.from + req.size).max(rerank_window)
                } else {
                    req.from + req.size
                };
                let page = scored.into_iter().take(take_count).collect::<Vec<_>>();

                let mut fetched = Vec::with_capacity(page.len());
                let mut stmt = tx
                    .prepare("SELECT doc_id, json(_source) FROM _docs WHERE rowid=?1")
                    .map_err(map_sqlite_err)?;
                for (rid, score) in page {
                    let (doc_id, json_text): (String, String) = stmt
                        .query_row([rid], |r| Ok((r.get(0)?, r.get(1)?)))
                        .map_err(map_sqlite_err)?;
                    let full_source: Value =
                        serde_json::from_str(&json_text).unwrap_or(Value::Null);
                    fetched.push((doc_id, score, full_source));
                }
                drop(stmt);
                tx.rollback().map_err(map_sqlite_err)?;

                Ok((
                    fetched,
                    total_matches,
                    aggregations,
                    mode,
                    approximate,
                    candidates_evaluated,
                ))
            })();

            if cancelled.is_some() {
                let _ = conn.progress_handler(0, None::<fn() -> bool>);
            }
            res?
        };

        // 3. Optional cross-encoder reranking AFTER releasing the SQLite read lock.
        if let Some(ref rescore) = req.rescore {
            if let Some(ref reranker_name) = rescore.reranker {
                let reranker = self.models.get_reranker(reranker_name).ok_or_else(|| {
                    DslError::invalid(
                        format!("reranker '{reranker_name}' is not registered"),
                        format!("configure settings.rerankers.{reranker_name} or register it in Engine"),
                    )
                })?;
                let text_field = rescore
                    .text_field
                    .as_deref()
                    .or_else(|| self.schema.text_fields.first().map(String::as_str))
                    .ok_or_else(|| {
                        DslError::invalid(
                            "rescore requires a text_field or at least one mapped text field",
                            "pass rescore.text_field",
                        )
                    })?;
                let query_text = rescore.query_text.as_deref().unwrap_or("");
                let window = rescore.window_size.min(hits.len());
                if window > 0 {
                    let docs: Vec<(String, String)> = hits[..window]
                        .iter()
                        .map(|(id, _, src)| {
                            let txt = src
                                .get(text_field)
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            (id.clone(), txt)
                        })
                        .collect();
                    let reranked = reranker.rerank(query_text, &docs, cancel_ref)?;
                    let score_map: HashMap<String, f64> = reranked.into_iter().collect();
                    for (id, score, _) in &mut hits[..window] {
                        if let Some(&new_score) = score_map.get(id) {
                            *score = new_score;
                        }
                    }
                    hits[..window]
                        .sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    mode = format!("{mode}+rerank({reranker_name})");
                }
            }
        }

        let max_score = hits.iter().map(|(_, s, _)| *s).reduce(f64::max);
        let final_hits: Vec<Hit> = hits
            .into_iter()
            .skip(req.from)
            .take(req.size)
            .map(|(doc_id, score, full_source)| {
                let source = match &req.source {
                    Some(SourceFilter::Enabled(false)) => None,
                    Some(SourceFilter::Fields(fields)) => {
                        let mut filtered = Map::new();
                        if let Some(obj) = full_source.as_object() {
                            for f in fields {
                                if let Some(v) = obj.get(f) {
                                    filtered.insert(f.clone(), v.clone());
                                }
                            }
                        }
                        Some(Value::Object(filtered))
                    }
                    _ => Some(full_source),
                };
                Hit {
                    index: self.index.clone(),
                    id: doc_id,
                    score: Some(score),
                    source,
                }
            })
            .collect();

        Ok(SearchResponse {
            took: start.elapsed().as_millis() as u64,
            timed_out: false,
            shards: ShardStats {
                total: 1,
                successful: 1,
                skipped: 0,
                failed: 0,
            },
            hits: HitsMeta {
                total: TotalHits {
                    value: total_matches,
                    relation: "eq".to_string(),
                },
                max_score,
                hits: final_hits,
            },
            aggregations,
            strategy: StrategyMeta {
                mode,
                approximate,
                candidates_evaluated,
            },
        })
    }
}

fn sql_to_json(v: SqlValue) -> Option<Value> {
    match v {
        SqlValue::Null => None,
        SqlValue::Integer(i) => Some(json!(i)),
        SqlValue::Real(f) => Some(json!(f)),
        SqlValue::Text(s) => Some(Value::String(s)),
        SqlValue::Blob(_) => None,
    }
}

fn compare_json_opt(a: Option<&Value>, b: Option<&Value>) -> std::cmp::Ordering {
    match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(va), Some(vb)) => match (va.as_f64(), vb.as_f64()) {
            (Some(fa), Some(fb)) => fa.total_cmp(&fb),
            _ => va.to_string().cmp(&vb.to_string()),
        },
    }
}

fn match_range(val: Option<&Value>, bound: &RangeBound) -> bool {
    let Some(v) = val else {
        return false;
    };
    if let Some(num) = v.as_f64() {
        if let Some(gt) = bound.gt.as_ref().and_then(Value::as_f64) {
            if !(num > gt) {
                return false;
            }
        }
        if let Some(gte) = bound.gte.as_ref().and_then(Value::as_f64) {
            if !(num >= gte) {
                return false;
            }
        }
        if let Some(lt) = bound.lt.as_ref().and_then(Value::as_f64) {
            if !(num < lt) {
                return false;
            }
        }
        if let Some(lte) = bound.lte.as_ref().and_then(Value::as_f64) {
            if !(num <= lte) {
                return false;
            }
        }
        return true;
    }
    if let Some(s) = v.as_str() {
        if let Some(gt) = bound.gt.as_ref().and_then(Value::as_str) {
            if !(s > gt) {
                return false;
            }
        }
        if let Some(gte) = bound.gte.as_ref().and_then(Value::as_str) {
            if !(s >= gte) {
                return false;
            }
        }
        if let Some(lt) = bound.lt.as_ref().and_then(Value::as_str) {
            if !(s < lt) {
                return false;
            }
        }
        if let Some(lte) = bound.lte.as_ref().and_then(Value::as_str) {
            if !(s <= lte) {
                return false;
            }
        }
        return true;
    }
    false
}

fn parse_interval_secs(interval: &str) -> Result<i64, DslError> {
    if interval.len() < 2 {
        return Err(DslError::invalid(
            format!("invalid fixed_interval '{interval}'"),
            "use intervals like 60s, 5m, 1h, 1d",
        ));
    }
    let (num_str, unit) = interval.split_at(interval.len() - 1);
    let n: i64 = num_str.parse().map_err(|_| {
        DslError::invalid(
            format!("invalid fixed_interval '{interval}'"),
            "use intervals like 60s, 5m, 1h, 1d",
        )
    })?;
    if n <= 0 {
        return Err(DslError::invalid(
            "fixed_interval must be positive",
            "use a positive interval like 1h or 1d",
        ));
    }
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => {
            return Err(DslError::unsupported(
                format!("date_histogram.fixed_interval={interval}"),
                "unsupported time unit",
                "v1 supports s, m, h, d units",
            ));
        }
    };
    Ok(n * mult)
}

fn levenshtein(a: &str, b: &str, max_dist: usize) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > max_dist {
        return max_dist + 1;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        let mut row_min = curr[0];
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1)
                .min(curr[j] + 1)
                .min(prev[j] + cost);
            row_min = row_min.min(curr[j + 1]);
        }
        if row_min > max_dist {
            return max_dist + 1;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Embedder, Engine};
    use tempfile::tempdir;
    use vecsearch_dsl::{OutputFormat, RenderOptions, parse_bulk_ndjson, render_search};

    struct ToyEmbedder;
    impl Embedder for ToyEmbedder {
        fn model_id(&self) -> &str {
            "toy-v1"
        }
        fn dimensions(&self) -> usize {
            4
        }
        fn embed(
            &self,
            texts: &[&str],
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Vec<Vec<f32>>, DslError> {
            Ok(texts
                .iter()
                .map(|t| {
                    let s = t.to_lowercase();
                    vec![
                        if s.contains("sqlite") || s.contains("database") {
                            1.0
                        } else {
                            0.0
                        },
                        if s.contains("vector") || s.contains("hnsw") {
                            1.0
                        } else {
                            0.0
                        },
                        if s.contains("shoe") || s.contains("run") {
                            1.0
                        } else {
                            0.0
                        },
                        0.1,
                    ]
                })
                .collect())
        }
    }

    fn sample_mapping(versioned: bool) -> CreateIndexRequest {
        CreateIndexRequest::parse_json(&format!(
            r#"{{
                "settings": {{ "versioned": {versioned} }},
                "mappings": {{
                    "properties": {{
                        "title": {{ "type": "text" }},
                        "category": {{ "type": "keyword" }},
                        "price": {{ "type": "double" }},
                        "embedding": {{ "type": "knn_vector", "dimension": 3, "space_type": "l2" }}
                    }}
                }}
            }}"#
        ))
        .unwrap()
    }

    #[test]
    fn bulk_hybrid_fuzzy_aggs_and_toon_render() {
        let dir = tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();
        engine.create_index("products", &sample_mapping(true)).unwrap();

        let ndjson = concat!(
            "{\"index\":{\"_id\":\"p1\"}}\n",
            "{\"title\":\"Lightweight running shoes\",\"category\":\"footwear\",\"price\":89.0,\"embedding\":[1.0,0.0,0.0]}\n",
            "{\"index\":{\"_id\":\"p2\"}}\n",
            "{\"title\":\"Mechanical keyboard switch\",\"category\":\"electronics\",\"price\":45.0,\"embedding\":[0.0,1.0,0.0]}\n",
            "{\"index\":{\"_id\":\"p3\"}}\n",
            "{\"title\":\"Trail running backpack\",\"category\":\"gear\",\"price\":120.0,\"embedding\":[0.9,0.1,0.0]}\n"
        );
        let ops = parse_bulk_ndjson(ndjson, Some("products")).unwrap();

        let dry = engine.bulk("products", &ops, Some("req-1"), true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(engine.list_indices().unwrap()[0].docs_count, 0);

        let res = engine.bulk("products", &ops, Some("req-1"), false).unwrap();
        assert!(!res.errors);
        assert_eq!(res.revision, Some(1));
        assert_eq!(engine.list_indices().unwrap()[0].docs_count, 3);

        let replay = engine.bulk("products", &ops, Some("req-1"), false).unwrap();
        assert_eq!(replay.revision, Some(1));

        let req = SearchRequest::parse_json(
            r#"{
                "query": {
                    "hybrid": {
                        "queries": [
                            { "match": { "title": { "query": "runing", "fuzziness": "AUTO" } } },
                            { "knn": { "field": "embedding", "vector": [1.0, 0.0, 0.0], "k": 2 } }
                        ]
                    }
                },
                "aggs": {
                    "by_cat": { "terms": { "field": "category", "size": 5 } },
                    "price_stats": { "stats": { "field": "price" } }
                },
                "size": 2
            }"#,
        )
        .unwrap();
        let resp = engine.search("products", &req, None).unwrap();
        assert_eq!(resp.hits.hits[0].id, "p1");
        assert_eq!(resp.strategy.mode, "hybrid_rrf");
        assert!(resp.aggregations.contains_key("by_cat"));
        assert!(resp.aggregations.contains_key("price_stats"));

        let toon = render_search(
            &resp,
            &RenderOptions {
                format: OutputFormat::Toon,
                index_hint: Some("products".into()),
                ..Default::default()
            },
        );
        assert!(toon.contains("hits[2]{id,score,"));
        assert!(toon.contains("agg_by_cat["));
        assert!(toon.contains("next[1]:"));

        let undo_dry = engine.undo("products", "req-1", true).unwrap();
        assert!(undo_dry.dry_run);
        assert_eq!(undo_dry.affected_ids.len(), 3);
        let undo_exec = engine.undo("products", "req-1", false).unwrap();
        assert!(undo_exec.acknowledged);
        assert_eq!(undo_exec.revision, Some(2));
        assert_eq!(engine.list_indices().unwrap()[0].docs_count, 0);
        let after_undo = engine.search("products", &req, None).unwrap();
        assert_eq!(after_undo.hits.total.value, 0);
    }

    #[test]
    fn fail_fast_unsupported_clause_and_cancellation() {
        let err = SearchRequest::parse_json(r#"{"query":{"script_score":{}}}"#).unwrap_err();
        assert_eq!(err.http_status(), 400);
        assert_eq!(err.exit_code(), 2);
        assert_eq!(err.envelope().error.error_type, "unsupported_clause");

        let dir = tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();
        engine.create_index("docs", &sample_mapping(false)).unwrap();
        let cancelled = Arc::new(AtomicBool::new(true));
        let res = engine.search("docs", &SearchRequest::default(), Some(cancelled));
        assert!(matches!(res, Err(DslError::Cancelled)));
    }

    #[test]
    fn reopen_and_filtered_knn() {
        let dir = tempdir().unwrap();
        {
            let engine = Engine::open(dir.path()).unwrap();
            engine.create_index("items", &sample_mapping(false)).unwrap();
            let ops = parse_bulk_ndjson(
                concat!(
                    "{\"index\":{\"_id\":\"a\"}}\n",
                    "{\"title\":\"alpha\",\"category\":\"x\",\"price\":10,\"embedding\":[1,0,0]}\n",
                    "{\"index\":{\"_id\":\"b\"}}\n",
                    "{\"title\":\"beta\",\"category\":\"y\",\"price\":20,\"embedding\":[0.95,0.05,0]}\n"
                ),
                Some("items"),
            )
            .unwrap();
            engine.bulk("items", &ops, None, false).unwrap();
        }
        let reopened = Engine::open(dir.path()).unwrap();
        let req = SearchRequest::parse_json(
            r#"{
                "knn": {
                    "field": "embedding",
                    "vector": [1, 0, 0],
                    "k": 2,
                    "filter": { "term": { "category": "y" } }
                }
            }"#,
        )
        .unwrap();
        let resp = reopened.search("items", &req, None).unwrap();
        assert_eq!(resp.hits.hits.len(), 1);
        assert_eq!(resp.hits.hits[0].id, "b");
    }

    #[test]
    fn oracle_parity_across_hnsw_rescore_diskann_and_ivf_gate() {
        let dir = tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();

        let configs = [
            ("idx_flat", r#""index_kind":"flat""#, false),
            (
                "idx_hnsw",
                r#""index_kind":"hnsw","index_options":{"m":8,"ef_construction":64}"#,
                true,
            ),
            (
                "idx_rescore_int8",
                r#""index_kind":"rescore","index_options":{"quantizer":"int8","oversample":8}"#,
                true,
            ),
            (
                "idx_rescore_bit",
                r#""index_kind":"rescore","index_options":{"quantizer":"bit","oversample":8}"#,
                true,
            ),
            (
                "idx_diskann_int8",
                r#""index_kind":"diskann","index_options":{"neighbor_quantizer":"int8","n_neighbors":8}"#,
                true,
            ),
            (
                "idx_diskann_bin",
                r#""index_kind":"diskann","index_options":{"neighbor_quantizer":"binary","n_neighbors":8}"#,
                true,
            ),
        ];

        // Deterministic 32-doc 16-dim zero-centered dataset (signed values so bit quantizers separate clusters).
        let mut ndjson = String::new();
        for i in 0..32usize {
            let mut vec = vec![-0.5f32; 16];
            vec[i % 16] = 1.0 + (i as f32) * 0.01;
            vec[(i + 1) % 16] = 0.2;
            let cat = if i % 2 == 0 { "even" } else { "odd" };
            ndjson.push_str(&format!("{{\"index\":{{\"_id\":\"d{i}\"}}}}\n"));
            ndjson.push_str(&format!(
                "{{\"cat\":\"{cat}\",\"emb\":{}}}\n",
                serde_json::to_string(&vec).unwrap()
            ));
        }

        let mut query_vec = vec![-0.5f32; 16];
        query_vec[5] = 1.05;
        query_vec[6] = 0.2;
        let query_json = format!(
            r#"{{"knn":{{"field":"emb","vector":{},"k":3}}}}"#,
            serde_json::to_string(&query_vec).unwrap()
        );
        let filtered_json = format!(
            r#"{{"knn":{{"field":"emb","vector":{},"k":3,"filter":{{"term":{{"cat":"even"}}}}}}}}"#,
            serde_json::to_string(&query_vec).unwrap()
        );

        let mut oracle_top1 = String::new();
        let mut oracle_filtered_top1 = String::new();

        for (name, extra, expect_approx) in configs {
            let mapping = CreateIndexRequest::parse_json(&format!(
                r#"{{
                    "mappings": {{
                        "properties": {{
                            "cat": {{ "type": "keyword" }},
                            "emb": {{ "type": "knn_vector", "dimension": 16, "space_type": "l2", {extra} }}
                        }}
                    }}
                }}"#
            ))
            .unwrap();
            engine.create_index(name, &mapping).unwrap();
            let ops = parse_bulk_ndjson(&ndjson, Some(name)).unwrap();
            engine.bulk(name, &ops, None, false).unwrap();

            let resp = engine
                .search(name, &SearchRequest::parse_json(&query_json).unwrap(), None)
                .unwrap();
            assert_eq!(resp.strategy.approximate, expect_approx, "index {name}");
            assert_eq!(resp.hits.hits.len(), 3, "index {name}");
            if name == "idx_flat" {
                oracle_top1 = resp.hits.hits[0].id.clone();
                assert_eq!(oracle_top1, "d5");
            } else {
                assert_eq!(
                    resp.hits.hits[0].id, oracle_top1,
                    "top-1 mismatch vs flat oracle for {name}"
                );
            }

            let f_resp = engine
                .search(
                    name,
                    &SearchRequest::parse_json(&filtered_json).unwrap(),
                    None,
                )
                .unwrap();
            assert_eq!(f_resp.hits.hits.len(), 3, "filtered {name}");
            for hit in &f_resp.hits.hits {
                assert_eq!(hit.source.as_ref().unwrap()["cat"], "even");
            }
            if name == "idx_flat" {
                oracle_filtered_top1 = f_resp.hits.hits[0].id.clone();
            } else {
                assert_eq!(
                    f_resp.hits.hits[0].id, oracle_filtered_top1,
                    "filtered top-1 mismatch vs flat oracle for {name}"
                );
            }
        }

        // Default bindings/rust build omits experimental IVF; verify clean fail-fast 400.
        let ivf_mapping = CreateIndexRequest::parse_json(
            r#"{
                "mappings": {
                    "properties": {
                        "emb": { "type": "knn_vector", "dimension": 16, "index_kind": "ivf" }
                    }
                }
            }"#,
        )
        .unwrap();
        let ivf_err = engine.create_index("idx_ivf", &ivf_mapping).unwrap_err();
        assert_eq!(ivf_err.http_status(), 400);
        assert_eq!(ivf_err.envelope().error.error_type, "unsupported_clause");
    }

    #[test]
    fn sparse_inverted_index_hybrid_and_undo() {
        let dir = tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();
        let mapping = CreateIndexRequest::parse_json(
            r#"{
                "settings": { "versioned": true },
                "mappings": {
                    "properties": {
                        "title": { "type": "text" },
                        "cat": { "type": "keyword" },
                        "dense": { "type": "knn_vector", "dimension": 2, "index_kind": "hnsw" },
                        "splade": { "type": "sparse_vector" }
                    }
                }
            }"#,
        )
        .unwrap();
        engine.create_index("hybrid3", &mapping).unwrap();

        let ndjson = concat!(
            "{\"index\":{\"_id\":\"s1\"}}\n",
            "{\"title\":\"sqlite embedded vector engine\",\"cat\":\"db\",\"dense\":[1.0,0.0],\"splade\":{\"10\":2.0,\"42\":3.0}}\n",
            "{\"index\":{\"_id\":\"s2\"}}\n",
            "{\"title\":\"cloud log aggregator\",\"cat\":\"ops\",\"dense\":[0.0,1.0],\"splade\":{\"10\":0.5,\"99\":4.0}}\n"
        );
        let ops = parse_bulk_ndjson(ndjson, Some("hybrid3")).unwrap();
        engine.bulk("hybrid3", &ops, Some("sp-1"), false).unwrap();

        // Exact sparse inverted dot-product: s1 = 2*1 + 3*2 = 8.0, s2 = 0.5*1 = 0.5
        let sp_req = SearchRequest::parse_json(
            r#"{"query":{"sparse_vector":{"field":"splade","tokens":{"10":1.0,"42":2.0},"k":2}}}"#,
        )
        .unwrap();
        let sp_resp = engine.search("hybrid3", &sp_req, None).unwrap();
        assert_eq!(sp_resp.strategy.mode, "sparse_inverted_dot");
        assert!(!sp_resp.strategy.approximate);
        assert_eq!(sp_resp.hits.hits[0].id, "s1");
        assert!((sp_resp.hits.hits[0].score.unwrap() - 8.0).abs() < 1e-5);

        // 3-way hybrid (FTS5 + HNSW dense + Sparse inverted)
        let tri_req = SearchRequest::parse_json(
            r#"{
                "query": {
                    "hybrid": {
                        "queries": [
                            { "match": { "title": "sqlite" } },
                            { "knn": { "field": "dense", "vector": [1.0, 0.0], "k": 2 } },
                            { "sparse_vector": { "field": "splade", "tokens": { "42": 1.0 }, "k": 2 } }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();
        let tri_resp = engine.search("hybrid3", &tri_req, None).unwrap();
        assert_eq!(tri_resp.hits.hits[0].id, "s1");
        assert!(tri_resp.strategy.approximate);

        // Undo clears _sparse_postings atomically too.
        engine.undo("hybrid3", "sp-1", false).unwrap();
        let after = engine.search("hybrid3", &sp_req, None).unwrap();
        assert_eq!(after.hits.total.value, 0);
    }

    #[test]
    fn pluggable_embedder_neural_auto_embed_space_guard_and_subprocess_reranker() {
        let dir = tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();
        engine.register_embedder("toy-v1", Arc::new(ToyEmbedder));

        // Persistent python3 JSONL subprocess reranker that boosts docs mentioning "hnsw".
        let py_script = concat!(
            "import sys, json\n",
            "for line in sys.stdin:\n",
            "    req = json.loads(line)\n",
            "    out = [{'id': c['id'], 'score': 10.0 if 'hnsw' in c['text'].lower() else 1.0} for c in req['candidates']]\n",
            "    print(json.dumps(out), flush=True)\n"
        );
        let mapping = CreateIndexRequest::parse_json(&format!(
            r#"{{
                "settings": {{
                    "rerankers": {{
                        "py-rerank": {{
                            "type": "subprocess",
                            "command": ["python3", "-c", {}],
                            "persistent": true
                        }}
                    }}
                }},
                "mappings": {{
                    "properties": {{
                        "title": {{ "type": "text" }},
                        "emb": {{
                            "type": "knn_vector",
                            "dimension": 4,
                            "index_kind": "hnsw",
                            "model_id": "toy-v1",
                            "model_rev": "2026-11",
                            "source_field": "title"
                        }}
                    }}
                }}
            }}"#,
            serde_json::to_string(py_script).unwrap()
        ))
        .unwrap();
        engine.create_index("semantic", &mapping).unwrap();

        // Ingest without raw vectors: auto-embedded via ToyEmbedder outside write lock!
        let ndjson = concat!(
            "{\"index\":{\"_id\":\"n1\"}}\n",
            "{\"title\":\"SQLite database engine\"}\n",
            "{\"index\":{\"_id\":\"n2\"}}\n",
            "{\"title\":\"SQLite HNSW vector index\"}\n",
            "{\"index\":{\"_id\":\"n3\"}}\n",
            "{\"title\":\"Running shoes review\"}\n"
        );
        let ops = parse_bulk_ndjson(ndjson, Some("semantic")).unwrap();
        engine.bulk("semantic", &ops, None, false).unwrap();

        // Strict embedding space guard rejects mismatched model_id or model_rev.
        let bad_model = SearchRequest::parse_json(
            r#"{"query":{"neural":{"field":"emb","query_text":"sqlite","k":2,"model_id":"other-model"}}}"#,
        )
        .unwrap();
        assert_eq!(
            engine.search("semantic", &bad_model, None).unwrap_err().http_status(),
            409
        );
        let bad_rev = SearchRequest::parse_json(
            r#"{"query":{"neural":{"field":"emb","query_text":"sqlite","k":2,"model_rev":"old-rev"}}}"#,
        )
        .unwrap();
        assert_eq!(
            engine.search("semantic", &bad_rev, None).unwrap_err().http_status(),
            409
        );

        // Plain-text Neural search + subprocess Reranker rescore!
        let neural_rescore = SearchRequest::parse_json(
            r#"{
                "query": {
                    "neural": {
                        "field": "emb",
                        "query_text": "sqlite database",
                        "k": 3
                    }
                },
                "rescore": {
                    "window_size": 3,
                    "reranker": "py-rerank",
                    "query_text": "hnsw vector",
                    "text_field": "title"
                }
            }"#,
        )
        .unwrap();
        let resp = engine.search("semantic", &neural_rescore, None).unwrap();
        assert_eq!(resp.hits.hits[0].id, "n2");
        assert_eq!(resp.hits.hits[0].score, Some(10.0));
        assert!(resp.strategy.mode.contains("rerank(py-rerank)"));
    }
}
