use crate::fuzzy::FuzzyLexicon;
use crate::models::ModelRegistry;
use crate::tiering::{
    ColdSegmentDoc, ColdSegmentStore, LocalColdStore, OptimizeResult, QueryScanRows,
};
use crate::transport::{BinaryDocOp, ShardTransport};
use vecsearch_query::{
    PublicSnapshot, SnapshotDoc, SnapshotMeta, SnapshotVectorMeta, build_fts5_expr,
    distance_to_score, exact_distance, expand_query_tokens, fuse_rrf_i64, passes_vector_cutoff,
};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::session::{ConflictAction, Session, invert_strm};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, TransactionBehavior, params,
    types::Value as SqlValue,
};
use serde_json::{Map, Value, json};
use std::cell::Cell;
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

const SCHEMA_VERSION: i64 = 2;

type PackedVector = (String, Option<String>, Vec<u8>);
type PreparedWrite<'a> = (BulkAction, &'a str, Option<&'a Value>, Vec<PackedVector>);
type WriteInput<'a> = (
    BulkAction,
    &'a str,
    Option<&'a Value>,
    Option<&'a BTreeMap<String, Vec<u8>>>,
);

struct AutoEmbedding<'a> {
    slot: usize,
    field: &'a str,
    model: &'a str,
    dimensions: usize,
    text: &'a str,
}

pub struct UndoPlan {
    pub affected_ids: Vec<String>,
    pub revision: Option<i64>,
}

/// Configuration for exporting an immutable single-shard public snapshot (`.vsnap`).
/// Only fields listed in `public_fields` are projected into `_source`; private fields,
/// deleted rows, and `_requests`/`_changes` Session write history are always excluded.
#[derive(Debug, Clone)]
pub struct PublicSnapshotOptions {
    pub public_fields: Vec<String>,
    /// Optional `knn_vector` field name to embed; defaults to the first mapped vector
    /// field when `include_vectors` is true.
    pub vector_field: Option<String>,
    pub include_vectors: bool,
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
}

#[derive(Clone, Copy)]
struct QueryContext<'a> {
    live_docs: usize,
    scan_rows: Option<&'a QueryScanRows>,
    one_shot_reader: bool,
    // Set when a text match had more rows than its cap, so the total is a
    // lower bound.
    capped: &'a Cell<bool>,
}

fn is_metadata_filter(query: &Query) -> bool {
    match query {
        Query::MatchAll(_) | Query::Term(_) | Query::Terms(_) | Query::Range(_) | Query::Exists(_) => {
            true
        }
        Query::Bool(query) => query
            .must
            .iter()
            .chain(&query.filter)
            .chain(&query.should)
            .chain(&query.must_not)
            .all(is_metadata_filter),
        _ => false,
    }
}

struct ShardSchema {
    settings: IndexSettings,
    mappings: Mappings,
    text_fields: Vec<String>,
    dense_fields: Vec<DenseFieldMeta>,
    sparse_fields: Vec<String>,
    kw_fields: Vec<(String, FieldKind)>,
    num_fields: Vec<(String, FieldKind)>,
}

impl ShardSchema {
    fn from_parts(settings: IndexSettings, mappings: Mappings) -> Self {
        let mut text_fields = Vec::new();
        let mut dense_fields = Vec::new();
        let mut sparse_fields = Vec::new();
        let mut kw_fields = Vec::new();
        let mut num_fields = Vec::new();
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
                    });
                }
                FieldKind::SparseVector => sparse_fields.push(name.clone()),
                FieldKind::Keyword | FieldKind::Boolean | FieldKind::Date => {
                    kw_fields.push((name.clone(), field.kind));
                    if field.kind == FieldKind::Date {
                        num_fields.push((name.clone(), field.kind));
                    }
                }
                FieldKind::Long | FieldKind::Integer | FieldKind::Double | FieldKind::Float => {
                    num_fields.push((name.clone(), field.kind));
                }
            }
        }
        Self {
            settings,
            mappings,
            text_fields,
            dense_fields,
            sparse_fields,
            kw_fields,
            num_fields,
        }
    }

    fn default_dense_dim(&self) -> Option<usize> {
        self.dense_fields.first().map(|d| d.dim)
    }

    fn dense_field(&self, name: &str) -> Option<&DenseFieldMeta> {
        self.dense_fields.iter().find(|f| f.name == name)
    }

    fn is_kw_indexed(&self, field: &str) -> bool {
        self.kw_fields.iter().any(|(f, _)| f == field)
    }

    fn is_num_indexed(&self, field: &str) -> bool {
        self.num_fields.iter().any(|(f, _)| f == field)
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
    cold_store: Option<LocalColdStore>,
    writer: Mutex<Connection>,
    reader: Mutex<Connection>,
    lexicon: Mutex<FuzzyLexicon>,
}

pub(crate) fn register_sqlite_vec(conn: &Connection) -> Result<(), DslError> {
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

fn create_facet_tables_sql() -> &'static str {
    "CREATE TABLE IF NOT EXISTS _dict_terms(code INTEGER PRIMARY KEY, field TEXT NOT NULL, term TEXT NOT NULL, UNIQUE(field, term));
     CREATE TABLE IF NOT EXISTS _facet_kw(field TEXT NOT NULL, code INTEGER NOT NULL, rowid INTEGER NOT NULL, PRIMARY KEY(field, code, rowid)) WITHOUT ROWID;
     CREATE INDEX IF NOT EXISTS _facet_kw_by_rowid ON _facet_kw(rowid, field, code);
     CREATE TABLE IF NOT EXISTS _facet_num(field TEXT NOT NULL, val REAL NOT NULL, rowid INTEGER NOT NULL, PRIMARY KEY(field, val, rowid)) WITHOUT ROWID;
     CREATE INDEX IF NOT EXISTS _facet_num_by_rowid ON _facet_num(rowid, field, val);"
}

fn create_tiered_tables_sql() -> &'static str {
    "CREATE TABLE IF NOT EXISTS _cold_segments(segment_id INTEGER PRIMARY KEY, uri TEXT NOT NULL, row_count INTEGER NOT NULL, bytes INTEGER NOT NULL, stats_json TEXT NOT NULL);
     CREATE TABLE IF NOT EXISTS _docs_tier(rowid INTEGER PRIMARY KEY, segment_id INTEGER NOT NULL);
     CREATE TABLE IF NOT EXISTS _cold_tombstones(rowid INTEGER PRIMARY KEY);"
}

fn open_cold_store_if_tiered(
    settings: &IndexSettings,
    db_path: &Path,
) -> Result<Option<LocalColdStore>, DslError> {
    if settings.storage != vecsearch_dsl::StorageMode::Tiered {
        return Ok(None);
    }
    let dir = match &settings.cold_uri {
        Some(uri) if !uri.trim().is_empty() => PathBuf::from(uri),
        _ => PathBuf::from(format!("{}.cold", db_path.display())),
    };
    let store = LocalColdStore::open(dir, None)?;
    Ok(Some(store))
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

fn rowids_to_json_array(ids: &[i64]) -> String {
    let mut s = String::with_capacity(ids.len() * 7 + 2);
    s.push('[');
    for (i, id) in ids.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&id.to_string());
    }
    s.push(']');
    s
}

fn kw_term_string(kind: FieldKind, v: &Value) -> Option<String> {
    match (kind, v) {
        (FieldKind::Keyword | FieldKind::Date, Value::String(s)) => Some(s.clone()),
        (FieldKind::Boolean, Value::Bool(b)) => Some(if *b { "true" } else { "false" }.to_string()),
        _ => None,
    }
}

fn decode_kw_term(kind: FieldKind, term: String) -> Value {
    if kind == FieldKind::Boolean {
        match term.as_str() {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => Value::String(term),
        }
    } else {
        Value::String(term)
    }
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
            tx.execute_batch(create_facet_tables_sql())
                .map_err(map_sqlite_err)?;
            if schema.settings.storage == vecsearch_dsl::StorageMode::Tiered {
                tx.execute_batch(create_tiered_tables_sql())
                    .map_err(map_sqlite_err)?;
            }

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
                        && (msg.contains("ivf")
                            || msg.contains("IVF")
                            || msg.contains("Could not parse"))
                    {
                        return Err(DslError::unsupported(
                            "index_kind=ivf",
                            format!(
                                "linked sqlite-vec build does not have experimental IVF enabled ({msg})"
                            ),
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

        let cold_store = open_cold_store_if_tiered(&schema.settings, path)?;
        let reader = open_read_only(path)?;
        Ok(Self {
            index: index.to_string(),
            path: path.to_path_buf(),
            schema,
            models,
            cold_store,
            writer: Mutex::new(conn),
            reader: Mutex::new(reader),
            lexicon: Mutex::new(FuzzyLexicon::build(-1, Vec::new())),
        })
    }

    pub fn open(
        index: &str,
        path: &Path,
        models: Arc<ModelRegistry>,
    ) -> Result<Self, DslError> {
        let mut conn = Connection::open_with_flags(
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

        // Ensure Phase 3 dictionary/numeric facet tables exist when opening a Phase 1/2 DB.
        let stored_ver: i64 = conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM _meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(1);
        if stored_ver < SCHEMA_VERSION {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sqlite_err)?;
            tx.execute_batch(create_facet_tables_sql())
                .map_err(map_sqlite_err)?;
            if schema.settings.storage == vecsearch_dsl::StorageMode::Tiered {
                tx.execute_batch(create_tiered_tables_sql())
                    .map_err(map_sqlite_err)?;
            }
            let mut rstmt = tx
                .prepare("SELECT rowid FROM _docs WHERE deleted=0")
                .map_err(map_sqlite_err)?;
            let live_ids: Vec<i64> = rstmt
                .query_map([], |r| r.get(0))
                .map_err(map_sqlite_err)?
                .collect::<Result<_, _>>()
                .map_err(map_sqlite_err)?;
            drop(rstmt);
            for rid in live_ids {
                sync_facets_only(&schema, &tx, rid)?;
            }
            tx.execute(
                "UPDATE _meta SET value=?1 WHERE key='schema_version'",
                [SCHEMA_VERSION.to_string()],
            )
            .map_err(map_sqlite_err)?;
            tx.commit().map_err(map_sqlite_err)?;
        }

        let cold_store = open_cold_store_if_tiered(&schema.settings, path)?;
        let reader = open_read_only(path)?;
        Ok(Self {
            index: index.to_string(),
            path: path.to_path_buf(),
            schema,
            models,
            cold_store,
            writer: Mutex::new(conn),
            reader: Mutex::new(reader),
            lexicon: Mutex::new(FuzzyLexicon::build(-1, Vec::new())),
        })
    }

    fn prepare_doc<'a>(
        &'a self,
        source: &'a Value,
        binary: Option<&BTreeMap<String, Vec<u8>>>,
        slot: usize,
        embeddings: &mut Vec<AutoEmbedding<'a>>,
    ) -> Result<Vec<PackedVector>, DslError> {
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
                    } else if !binary.is_some_and(|vectors| vectors.contains_key(field))
                        && let (Some(src_field), Some(model)) =
                            (&mapping.source_field, &mapping.model_id)
                        && let Some(text) = obj.get(src_field).and_then(Value::as_str)
                    {
                        embeddings.push(AutoEmbedding {
                            slot, field, model, dimensions: dim, text,
                        });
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
                        FieldKind::Text | FieldKind::Keyword => {
                            if !val.is_string() {
                                return Err(DslError::invalid(
                                    format!("field '{field}' expects string"),
                                    format!("provide a JSON string for '{field}'"),
                                ));
                            }
                        }
                        FieldKind::Date => {
                            if !val.is_string() && !val.is_i64() {
                                return Err(DslError::invalid(
                                    format!("date field '{field}' expects ISO string or epoch int"),
                                    format!("provide a string or integer timestamp for '{field}'"),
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

        // 1. Dictionary-encoded keyword & numeric facet/filter indexes.
        sync_facets_with_source(&self.schema, tx, rowid, live_source.as_ref())?;

        // 2. FTS5 derived index.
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

        // 3. Dense vec0 derived index.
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

        // 4. Sparse inverted posting index.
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
                        tx.execute(
                            "INSERT INTO _sparse_postings(field, term, rowid, weight) SELECT ?1, idx, ?2, value FROM vec_sparse_each(?3)",
                            params![field, rowid, blob],
                        )
                        .map_err(map_sqlite_err)?;
                    }
                }
            }
        }

        // 5. Tiered storage tombstone: if a previously sealed cold doc is updated or deleted,
        // mark it tombstoned in cold tier so the new hot row (or deletion) wins atomically.
        if self.cold_store.is_some() {
            let was_cold: Option<i64> = tx
                .query_row(
                    "SELECT segment_id FROM _docs_tier WHERE rowid=?1",
                    [rowid],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sqlite_err)?;
            if was_cold.is_some() {
                tx.execute(
                    "INSERT OR IGNORE INTO _cold_tombstones(rowid) VALUES(?1)",
                    [rowid],
                )
                .map_err(map_sqlite_err)?;
                tx.execute("DELETE FROM _docs_tier WHERE rowid=?1", [rowid])
                    .map_err(map_sqlite_err)?;
            }
        }
        Ok(())
    }

    pub fn optimize(&self, dry_run: bool) -> Result<OptimizeResult, DslError> {
        let Some(ref cold_store) = self.cold_store else {
            // Non-tiered SQLite index: report counts without sealing.
            let info = self.info()?;
            return Ok(OptimizeResult {
                acknowledged: !dry_run,
                dry_run,
                index: self.index.clone(),
                sealed_docs: 0,
                new_segments: 0,
                total_cold_segments: 0,
                total_cold_docs: 0,
                remaining_hot_docs: info.docs_count,
            });
        };

        let mut conn = self.writer.lock().expect("writer lock");
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite_err)?;

        let existing_segs: u64 = tx
            .query_row("SELECT COUNT(*) FROM _cold_segments", [], |r| {
                Ok(r.get::<_, i64>(0)? as u64)
            })
            .map_err(map_sqlite_err)?;
        let existing_cold_docs: u64 = tx
            .query_row("SELECT COUNT(*) FROM _docs_tier", [], |r| {
                Ok(r.get::<_, i64>(0)? as u64)
            })
            .map_err(map_sqlite_err)?;

        let limit = self.schema.settings.seal_batch_docs.map(|n| i64::from(n.get()));
        let hot_count = if dry_run || limit.is_some() {
            tx.query_row(
                "SELECT COUNT(*) FROM _docs d WHERE d.deleted=0
                 AND NOT EXISTS (SELECT 1 FROM _docs_tier t WHERE t.rowid=d.rowid)",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map_err(map_sqlite_err)? as u64
        } else {
            0
        };
        if dry_run {
            let planned = limit.map_or(hot_count, |n| hot_count.min(n as u64));
            return Ok(OptimizeResult {
                acknowledged: false,
                dry_run: true,
                index: self.index.clone(),
                sealed_docs: planned,
                new_segments: u64::from(planned > 0),
                total_cold_segments: existing_segs,
                total_cold_docs: existing_cold_docs,
                remaining_hot_docs: hot_count,
            });
        }

        let mut stmt = tx
            .prepare(
                "SELECT d.rowid, d.doc_id, json(d._source)
                 FROM _docs d
                 WHERE d.deleted = 0 AND NOT EXISTS (SELECT 1 FROM _docs_tier t WHERE t.rowid = d.rowid)
                 ORDER BY d.rowid LIMIT ?1",
            )
            .map_err(map_sqlite_err)?;
        let hot_rows: Vec<(i64, String, String)> = stmt
            .query_map([limit.unwrap_or(-1)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(map_sqlite_err)?
            .collect::<Result<_, _>>()
            .map_err(map_sqlite_err)?;
        drop(stmt);

        if hot_rows.is_empty() {
            return Ok(OptimizeResult {
                acknowledged: true,
                dry_run: false,
                index: self.index.clone(),
                sealed_docs: 0,
                new_segments: 0,
                total_cold_segments: existing_segs,
                total_cold_docs: existing_cold_docs,
                remaining_hot_docs: 0,
            });
        }

        let next_seg_id: u64 = tx
            .query_row(
                "SELECT COALESCE(MAX(segment_id), 0) + 1 FROM _cold_segments",
                [],
                |r| Ok(r.get::<_, i64>(0)? as u64),
            )
            .map_err(map_sqlite_err)?;

        let mut cold_docs = Vec::with_capacity(hot_rows.len());
        let mut vstmt = tx
            .prepare("SELECT field, vector FROM _source_vectors WHERE rowid=?1")
            .map_err(map_sqlite_err)?;
        for (rowid, doc_id, src_json) in &hot_rows {
            let mut vectors = BTreeMap::new();
            let vrows = vstmt
                .query_map([rowid], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
                })
                .map_err(map_sqlite_err)?;
            for vr in vrows {
                let (f, b) = vr.map_err(map_sqlite_err)?;
                vectors.insert(f, b);
            }
            cold_docs.push(ColdSegmentDoc {
                rowid: *rowid,
                doc_id: doc_id.clone(),
                source_json: src_json.as_bytes().to_vec(),
                vectors,
            });
        }
        drop(vstmt);

        let num_fields: Vec<String> = self
            .schema
            .num_fields
            .iter()
            .map(|(f, _)| f.clone())
            .collect();
        let kw_fields: Vec<String> = self
            .schema
            .kw_fields
            .iter()
            .map(|(f, _)| f.clone())
            .collect();

        // Write immutable cold segment atomically before updating SQLite pointer.
        let stats = cold_store.write_segment(next_seg_id, &cold_docs, &num_fields, &kw_fields)?;
        let stats_json = serde_json::to_string(&stats).expect("serialize ColdSegmentStats");

        tx.execute(
            "INSERT INTO _cold_segments(segment_id, uri, row_count, bytes, stats_json) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![
                next_seg_id as i64,
                cold_store.uri(),
                stats.row_count as i64,
                stats.bytes as i64,
                stats_json,
            ],
        )
        .map_err(map_sqlite_err)?;

        for (rowid, _, _) in &hot_rows {
            tx.execute(
                "INSERT OR REPLACE INTO _docs_tier(rowid, segment_id) VALUES(?1, ?2)",
                params![rowid, next_seg_id as i64],
            )
            .map_err(map_sqlite_err)?;
            // Free hot vector storage once sealed in immutable cold segment.
            if !self.schema.dense_fields.is_empty() {
                tx.execute("DELETE FROM _vec WHERE rowid=?1", [rowid])
                    .map_err(map_sqlite_err)?;
            }
            tx.execute("DELETE FROM _source_vectors WHERE rowid=?1", [rowid])
                .map_err(map_sqlite_err)?;
        }

        tx.commit().map_err(map_sqlite_err)?;
        let sealed = hot_rows.len() as u64;
        Ok(OptimizeResult {
            acknowledged: true,
            dry_run: false,
            index: self.index.clone(),
            sealed_docs: sealed,
            new_segments: 1,
            total_cold_segments: existing_segs + 1,
            total_cold_docs: existing_cold_docs + sealed,
            remaining_hot_docs: limit.map_or(0, |_| hot_count - sealed),
        })
    }

    // SQLite Session needs the same logical vector rows whether a document is
    // hot or sealed. Stage sealed vectors before starting a changeset capture.
    fn stage_cold_vectors<'a>(
        &self,
        tx: &Connection,
        doc_ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), DslError> {
        let Some(store) = &self.cold_store else {
            return Ok(());
        };
        let mut owner = tx
            .prepare_cached(
                "SELECT d.rowid, t.segment_id FROM _docs d
                 JOIN _docs_tier t ON t.rowid=d.rowid WHERE d.doc_id=?1",
            )
            .map_err(map_sqlite_err)?;
        let mut insert = tx
            .prepare_cached(
                "INSERT INTO _source_vectors(rowid,field,model_id,vector) VALUES(?1,?2,?3,?4)",
            )
            .map_err(map_sqlite_err)?;
        let mut seen = HashSet::new();
        for id in doc_ids {
            if !seen.insert(id) {
                continue;
            }
            let location: Option<(i64, i64)> = owner
                .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()
                .map_err(map_sqlite_err)?;
            let Some((rowid, segment)) = location else {
                continue;
            };
            let doc = store
                .read_doc(segment as u64, rowid)?
                .ok_or_else(|| DslError::Storage {
                    reason: format!("cold segment {segment} is missing document '{id}'"),
                })?;
            for (field, bytes) in doc.vectors {
                let mapping = self.schema.mappings.properties.get(&field).ok_or_else(|| {
                    DslError::Storage {
                        reason: format!("cold segment {segment} contains unmapped field '{field}'"),
                    }
                })?;
                insert
                    .execute(params![rowid, field, mapping.model_id, bytes])
                    .map_err(map_sqlite_err)?;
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

        self.stage_cold_vectors(&tx, affected_ids.iter().map(String::as_str))?;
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
            .ok_or_else(|| DslError::SpaceMismatch {
                reason: format!("neural query on '{}' has no configured model_id", n.field),
                hint: "set model_id on the knn_vector mapping or neural query".into(),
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
            max_distance: None,
            min_similarity: None,
        })
    }

    fn ensure_lexicon(&self, conn: &Connection) -> Result<(), DslError> {
        if self.schema.text_fields.is_empty() {
            return Ok(());
        }
        let data_ver: i64 = conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .map_err(map_sqlite_err)?;
        let mut lex = self.lexicon.lock().expect("lexicon lock");
        if lex.data_version == data_ver {
            return Ok(());
        }
        let mut stmt = conn
            .prepare("SELECT term, doc FROM _fts_vocab ORDER BY term")
            .map_err(map_sqlite_err)?;
        let vocab: Vec<(String, u64)> = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)))
            .map_err(map_sqlite_err)?
            .collect::<Result<_, _>>()
            .map_err(map_sqlite_err)?;
        *lex = FuzzyLexicon::build(data_ver, vocab);
        Ok(())
    }

    fn expand_fts_query(
        &self,
        conn: &Connection,
        raw_text: &str,
        fields: Option<&[String]>,
        fuzziness: Option<&Fuzziness>,
    ) -> Result<String, DslError> {
        if fuzziness.is_some() {
            self.ensure_lexicon(conn)?;
        }
        let expanded = if fuzziness.is_some() {
            let lex = self.lexicon.lock().expect("lexicon lock");
            expand_query_tokens(raw_text, fuzziness, Some(&lex), 10)
        } else {
            expand_query_tokens(raw_text, None, None, 10)
        };
        build_fts5_expr(&expanded, fields, &self.schema.text_fields)
    }

    fn eval_query(
        &self,
        conn: &Connection,
        query: &Query,
        candidate_filter: Option<&HashSet<i64>>,
        cap: usize,
        context: QueryContext<'_>,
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
                let out = self.run_fts(conn, &fts_expr, candidate_filter, cap, context.capped)?;
                let eval = out.len() as u64;
                let mode = if mq.fuzziness().is_some() {
                    "fts5_symspell_bm25"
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
                let out = self.run_fts(conn, &fts_expr, candidate_filter, cap, context.capped)?;
                let eval = out.len() as u64;
                Ok((out, "fts5_multi_match".to_string(), false, eval))
            }
            Query::Term(map) => {
                let (field, tq) = map.iter().next().expect("validated term");
                let ids = self.eval_term_indexed(conn, field, tq.value())?;
                let out: Vec<(i64, f64)> = ids
                    .into_iter()
                    .filter(|r| candidate_filter.is_none_or(|f| f.contains(r)))
                    .map(|r| (r, 1.0))
                    .collect();
                let eval = out.len() as u64;
                Ok((out, "index_filter_term".to_string(), false, eval))
            }
            Query::Terms(tq) => {
                let (field, vals) = tq.0.iter().next().expect("validated terms");
                let mut union: HashSet<i64> = HashSet::new();
                for v in vals {
                    for rid in self.eval_term_indexed(conn, field, v)? {
                        if candidate_filter.is_none_or(|f| f.contains(&rid)) {
                            union.insert(rid);
                        }
                    }
                }
                let mut out: Vec<(i64, f64)> = union.into_iter().map(|r| (r, 1.0)).collect();
                out.sort_unstable_by_key(|(r, _)| *r);
                let eval = out.len() as u64;
                Ok((out, "index_filter_terms".to_string(), false, eval))
            }
            Query::Range(rq) => {
                let (field, bound) = rq.0.iter().next().expect("validated range");
                let ids = self.eval_range_indexed(conn, field, bound)?;
                let out: Vec<(i64, f64)> = ids
                    .into_iter()
                    .filter(|r| candidate_filter.is_none_or(|f| f.contains(r)))
                    .map(|r| (r, 1.0))
                    .collect();
                let eval = out.len() as u64;
                Ok((out, "index_filter_range".to_string(), false, eval))
            }
            Query::Exists(eq) => {
                let ids = self.eval_exists_indexed(conn, &eq.field)?;
                let out: Vec<(i64, f64)> = ids
                    .into_iter()
                    .filter(|r| candidate_filter.is_none_or(|f| f.contains(r)))
                    .map(|r| (r, 1.0))
                    .collect();
                let eval = out.len() as u64;
                Ok((out, "index_filter_exists".to_string(), false, eval))
            }
            Query::Knn(knn) => self.eval_knn(conn, knn, candidate_filter, context),
            Query::Neural(_) => unreachable!("resolved before opening read transaction"),
            Query::SparseVector(sv) => self.eval_sparse(conn, sv, candidate_filter, context),
            Query::Bool(b) => {
                let mut allowed: Option<HashSet<i64>> = candidate_filter.cloned();
                let mut total_eval = 0u64;

                for f in &b.filter {
                    let (rows, _, _, ev) =
                        self.eval_query(conn, f, allowed.as_ref(), 1_000_000, context)?;
                    total_eval += ev;
                    let set: HashSet<i64> = rows.into_iter().map(|(r, _)| r).collect();
                    allowed = Some(match allowed {
                        Some(prev) => prev.intersection(&set).copied().collect(),
                        None => set,
                    });
                }

                let mut excluded: HashSet<i64> = HashSet::new();
                for mn in &b.must_not {
                    let (rows, _, _, ev) =
                        self.eval_query(conn, mn, allowed.as_ref(), 1_000_000, context)?;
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
                        let (rows, _, a, ev) =
                            self.eval_query(conn, m, active_set.as_ref(), cap, context)?;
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
                        let (rows, _, a, ev) =
                            self.eval_query(conn, sh, allowed.as_ref(), cap, context)?;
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
                        context,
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
                    // These clauses add to scores, never to the matching set.
                    let capped = context.capped.get();
                    for sh in &b.should {
                        let (rows, _, a, ev) =
                            self.eval_query(conn, sh, Some(&filter_keys), cap, context)?;
                        approx |= a;
                        total_eval += ev;
                        for (r, s) in rows {
                            if let Some(slot) = scores.get_mut(&r) {
                                *slot += s;
                            }
                        }
                    }
                    context.capped.set(capped);
                }

                let mut out: Vec<(i64, f64)> = scores.into_iter().collect();
                out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                Ok((out, "bool".to_string(), approx, total_eval))
            }
            Query::Hybrid(h) => {
                let mut branches = Vec::with_capacity(h.queries.len());
                let mut approx = false;
                let mut total_eval = 0u64;
                for sub in &h.queries {
                    let (rows, _, a, ev) =
                        self.eval_query(conn, sub, candidate_filter, cap, context)?;
                    approx |= a;
                    total_eval += ev;
                    branches.push(rows);
                }
                let out = fuse_rrf_i64(&branches, h.rrf_k, h.weights.as_deref());
                Ok((out, "hybrid_rrf".to_string(), approx, total_eval))
            }
        }
    }

    fn run_fts(
        &self,
        conn: &Connection,
        fts_expr: &str,
        candidate_filter: Option<&HashSet<i64>>,
        cap: usize,
        capped: &Cell<bool>,
    ) -> Result<Vec<(i64, f64)>, DslError> {
        // Probe one extra row to distinguish an exact count from a lower bound.
        let probe = cap as i64 + 1;
        let trim = |mut rows: Vec<(i64, f64)>| {
            if rows.len() > cap {
                rows.truncate(cap);
                capped.set(true);
            }
            rows
        };
        if let Some(filter) = candidate_filter {
            if filter.is_empty() {
                return Ok(Vec::new());
            }
            let mut ids: Vec<i64> = filter.iter().copied().collect();
            ids.sort_unstable();
            let json_ids = rowids_to_json_array(&ids);
            let mut stmt = conn
                .prepare(
                    "WITH allowed AS (SELECT value AS id FROM json_each(?2))
                     SELECT _fts.rowid, -bm25(_fts) AS score
                     FROM _fts
                     WHERE _fts MATCH ?1 AND EXISTS (SELECT 1 FROM allowed WHERE allowed.id = _fts.rowid)
                     ORDER BY bm25(_fts), _fts.rowid
                     LIMIT ?3",
                )
                .map_err(map_sqlite_err)?;
            let rows = stmt
                .query_map(params![fts_expr, json_ids, probe], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?.max(0.0001)))
                })
                .map_err(map_sqlite_err)?;
            return rows
                .collect::<Result<_, _>>()
                .map(trim)
                .map_err(map_sqlite_err);
        }

        let mut stmt = conn
            .prepare("SELECT rowid, -bm25(_fts) AS score FROM _fts WHERE _fts MATCH ?1 ORDER BY bm25(_fts), rowid LIMIT ?2")
            .map_err(map_sqlite_err)?;
        let rows = stmt
            .query_map(params![fts_expr, probe], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?.max(0.0001)))
            })
            .map_err(map_sqlite_err)?;
        rows.collect::<Result<_, _>>()
            .map(trim)
            .map_err(map_sqlite_err)
    }

    fn eval_term_indexed(
        &self,
        conn: &Connection,
        field: &str,
        value: &Value,
    ) -> Result<Vec<i64>, DslError> {
        let Some(mapping) = self.schema.mappings.properties.get(field) else {
            return Err(DslError::invalid(
                format!("unknown mapped field '{field}'"),
                "declare the field in PUT /{index} mappings.properties",
            ));
        };
        if self.schema.is_kw_indexed(field) {
            if let Some(term) = kw_term_string(mapping.kind, value) {
                let code: Option<i64> = conn
                    .query_row(
                        "SELECT code FROM _dict_terms WHERE field=?1 AND term=?2",
                        params![field, term],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(map_sqlite_err)?;
                let Some(code) = code else {
                    return Ok(Vec::new());
                };
                let mut stmt = conn
                    .prepare("SELECT rowid FROM _facet_kw WHERE field=?1 AND code=?2")
                    .map_err(map_sqlite_err)?;
                let rows = stmt
                    .query_map(params![field, code], |r| r.get::<_, i64>(0))
                    .map_err(map_sqlite_err)?;
                return rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite_err);
            }
        }
        if self.schema.is_num_indexed(field) {
            if let Some(num) = value.as_f64() {
                let mut stmt = conn
                    .prepare("SELECT rowid FROM _facet_num WHERE field=?1 AND val=?2")
                    .map_err(map_sqlite_err)?;
                let rows = stmt
                    .query_map(params![field, num], |r| r.get::<_, i64>(0))
                    .map_err(map_sqlite_err)?;
                return rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite_err);
            }
        }
        self.eval_filter_fallback(conn, field, |v| v == Some(value))
    }

    fn eval_range_indexed(
        &self,
        conn: &Connection,
        field: &str,
        bound: &RangeBound,
    ) -> Result<Vec<i64>, DslError> {
        if !self.schema.mappings.properties.contains_key(field) {
            return Err(DslError::invalid(
                format!("unknown mapped field '{field}'"),
                "declare the field in PUT /{index} mappings.properties",
            ));
        }
        if self.schema.is_num_indexed(field)
            && (bound.gt.as_ref().is_none_or(Value::is_number)
                && bound.gte.as_ref().is_none_or(Value::is_number)
                && bound.lt.as_ref().is_none_or(Value::is_number)
                && bound.lte.as_ref().is_none_or(Value::is_number))
        {
            let mut sql = String::from("SELECT rowid FROM _facet_num WHERE field=?1");
            let mut binds: Vec<SqlValue> = vec![SqlValue::Text(field.to_string())];
            if let Some(gt) = bound.gt.as_ref().and_then(Value::as_f64) {
                binds.push(SqlValue::Real(gt));
                sql.push_str(&format!(" AND val > ?{}", binds.len()));
            }
            if let Some(gte) = bound.gte.as_ref().and_then(Value::as_f64) {
                binds.push(SqlValue::Real(gte));
                sql.push_str(&format!(" AND val >= ?{}", binds.len()));
            }
            if let Some(lt) = bound.lt.as_ref().and_then(Value::as_f64) {
                binds.push(SqlValue::Real(lt));
                sql.push_str(&format!(" AND val < ?{}", binds.len()));
            }
            if let Some(lte) = bound.lte.as_ref().and_then(Value::as_f64) {
                binds.push(SqlValue::Real(lte));
                sql.push_str(&format!(" AND val <= ?{}", binds.len()));
            }
            let mut stmt = conn.prepare(&sql).map_err(map_sqlite_err)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(binds), |r| r.get::<_, i64>(0))
                .map_err(map_sqlite_err)?;
            return rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite_err);
        }
        self.eval_filter_fallback(conn, field, |val| match_range(val, bound))
    }

    fn eval_exists_indexed(&self, conn: &Connection, field: &str) -> Result<Vec<i64>, DslError> {
        if !self.schema.mappings.properties.contains_key(field) {
            return Err(DslError::invalid(
                format!("unknown mapped field '{field}'"),
                "declare the field in PUT /{index} mappings.properties",
            ));
        }
        if self.schema.is_kw_indexed(field) {
            let mut stmt = conn
                .prepare("SELECT DISTINCT rowid FROM _facet_kw WHERE field=?1")
                .map_err(map_sqlite_err)?;
            let rows = stmt
                .query_map([field], |r| r.get::<_, i64>(0))
                .map_err(map_sqlite_err)?;
            return rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite_err);
        }
        if self.schema.is_num_indexed(field) {
            let mut stmt = conn
                .prepare("SELECT DISTINCT rowid FROM _facet_num WHERE field=?1")
                .map_err(map_sqlite_err)?;
            let rows = stmt
                .query_map([field], |r| r.get::<_, i64>(0))
                .map_err(map_sqlite_err)?;
            return rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite_err);
        }
        self.eval_filter_fallback(conn, field, |val| val.is_some_and(|v| !v.is_null()))
    }

    fn eval_filter_fallback<F>(
        &self,
        conn: &Connection,
        field: &str,
        pred: F,
    ) -> Result<Vec<i64>, DslError>
    where
        F: Fn(Option<&Value>) -> bool,
    {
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

    fn eval_sparse(
        &self,
        conn: &Connection,
        sv: &SparseVectorQuery,
        outer_filter: Option<&HashSet<i64>>,
        context: QueryContext<'_>,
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
                self.eval_query(conn, inner_f, combined_filter.as_ref(), 1_000_000, context)?;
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
            let mut sorted: Vec<i64> = allowed.into_iter().collect();
            sorted.sort_unstable();
            let json_ids = rowids_to_json_array(&sorted);
            let mut stmt = conn
                .prepare(
                    "SELECT p.rowid, SUM(p.weight * q.value) AS score
                     FROM vec_sparse_each(?1) q
                     JOIN _sparse_postings p ON p.field = ?2 AND p.term = q.idx
                     WHERE p.rowid IN (SELECT value FROM json_each(?4))
                     GROUP BY p.rowid
                     ORDER BY score DESC, p.rowid ASC
                     LIMIT ?3",
                )
                .map_err(map_sqlite_err)?;
            let mapped = stmt
                .query_map(params![qblob, sv.field, sv.k as i64, json_ids], |r| {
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

    fn eval_exact_subset(
        &self,
        conn: &Connection,
        meta: &DenseFieldMeta,
        knn: &KnnQuery,
        sorted_ids: &[i64],
    ) -> Result<(Vec<(i64, f64)>, String, bool, u64), DslError> {
        let json_ids = rowids_to_json_array(sorted_ids);
        let mut stmt = conn
            .prepare(
                "SELECT rowid, vector FROM _source_vectors
                 WHERE field = ?1 AND rowid IN (SELECT value FROM json_each(?2))",
            )
            .map_err(map_sqlite_err)?;
        let rows = stmt
            .query_map(params![meta.name, json_ids], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .map_err(map_sqlite_err)?;

        let mut scored: Vec<(i64, f32)> = Vec::with_capacity(sorted_ids.len());
        let mut evaluated = 0u64;
        for row in rows {
            let (rid, blob) = row.map_err(map_sqlite_err)?;
            if blob.len() == meta.dim * 4 {
                evaluated += 1;
                let d = exact_distance(&knn.vector, &blob, meta.metric);
                if passes_vector_cutoff(d as f64, meta.metric, knn.max_distance, knn.min_similarity) {
                    scored.push((rid, d));
                }
            }
        }
        scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        scored.truncate(knn.k);
        let out: Vec<(i64, f64)> = scored
            .into_iter()
            .map(|(rid, d)| (rid, distance_to_score(d as f64)))
            .collect();
        Ok((out, "exact_filtered_fallback".to_string(), false, evaluated))
    }

    fn eval_knn(
        &self,
        conn: &Connection,
        knn: &KnnQuery,
        outer_filter: Option<&HashSet<i64>>,
        context: QueryContext<'_>,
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
                self.eval_query(conn, inner_f, combined_filter.as_ref(), 1_000_000, context)?;
            let set: HashSet<i64> = rows.into_iter().map(|(r, _)| r).collect();
            combined_filter = Some(match combined_filter {
                Some(prev) => prev.intersection(&set).copied().collect(),
                None => set,
            });
        }

        // Native vec0 already scores filtered HNSW subsets of up to 4,096
        // rows exactly. A fresh one-shot reader can extend that range without
        // setting up its HNSW ID cache.
        if let (true, VectorIndexKind::Hnsw, Some(allowed)) =
            (context.one_shot_reader, meta.index_kind, &combined_filter)
            && (4097..=8192).contains(&allowed.len())
        {
            let mut sorted_ids: Vec<_> = allowed.iter().copied().collect();
            sorted_ids.sort_unstable();
            let (rows, _, approximate, evaluated) =
                self.eval_exact_subset(conn, meta, knn, &sorted_ids)?;
            return Ok((rows, "exact_one_shot_reader".into(), approximate, evaluated));
        }

        let mut hot_res =
            self.eval_knn_hot(conn, meta, knn, combined_filter.as_ref(), context.live_docs)?;
        if let Some(ref cold_store) = self.cold_store {
            let mut seg_stmt = conn
                .prepare("SELECT segment_id FROM _cold_segments ORDER BY segment_id")
                .map_err(map_sqlite_err)?;
            let seg_ids: Vec<i64> = seg_stmt
                .query_map([], |r| r.get(0))
                .map_err(map_sqlite_err)?
                .collect::<Result<_, _>>()
                .map_err(map_sqlite_err)?;
            drop(seg_stmt);

            if !seg_ids.is_empty() {
                let mut tomb_stmt = conn
                    .prepare(
                        "SELECT t.rowid, d.segment_id FROM _cold_tombstones t
                         LEFT JOIN _docs_tier d ON d.rowid = t.rowid",
                    )
                    .map_err(map_sqlite_err)?;
                let mut tombstones = HashSet::new();
                let mut resealed = HashMap::<i64, Vec<i64>>::new();
                let mut rows = tomb_stmt.query([]).map_err(map_sqlite_err)?;
                while let Some(row) = rows.next().map_err(map_sqlite_err)? {
                    let rowid = row.get(0).map_err(map_sqlite_err)?;
                    tombstones.insert(rowid);
                    if let Some(owner) = row.get(1).map_err(map_sqlite_err)? {
                        resealed.entry(owner).or_default().push(rowid);
                    }
                }

                let mut merged: HashMap<i64, f64> = hot_res.0.into_iter().collect();
                for seg_id in seg_ids {
                    // A resealed row is visible only in its current segment in this snapshot.
                    let live_here = resealed.remove(&seg_id).unwrap_or_default();
                    for rowid in &live_here {
                        tombstones.remove(rowid);
                    }
                    let cold_hits = cold_store.search_knn_counted(
                        seg_id as u64,
                        &knn.field,
                        &knn.vector,
                        meta.metric,
                        knn.k,
                        combined_filter.as_ref(),
                        &tombstones,
                        context.scan_rows,
                    )?;
                    tombstones.extend(live_here);
                    hot_res.3 += cold_hits.len() as u64;
                    for (rid, score) in cold_hits {
                        merged.entry(rid).or_insert(score);
                    }
                }
                let mut combined: Vec<(i64, f64)> = merged.into_iter().collect();
                combined.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                combined.truncate(knn.k);
                hot_res.0 = combined;
                hot_res.1 = format!("{}+tiered", hot_res.1);
            }
        }
        Ok(hot_res)
    }

    fn eval_knn_hot(
        &self,
        conn: &Connection,
        meta: &DenseFieldMeta,
        knn: &KnnQuery,
        combined_filter: Option<&HashSet<i64>>,
        live_docs: usize,
    ) -> Result<(Vec<(i64, f64)>, String, bool, u64), DslError> {
        let mode = format!("vec0_knn_{:?}", meta.index_kind).to_lowercase();
        let approx = !matches!(meta.index_kind, VectorIndexKind::Flat);

        if let Some(allowed) = combined_filter {
            if allowed.is_empty() {
                return Ok((Vec::new(), mode, false, 0));
            }
            let mut sorted_ids: Vec<i64> = allowed.iter().copied().collect();
            sorted_ids.sort_unstable();

            // Selectivity-aware routing:
            // On highly selective filters (<= 256 rows, or < 2% selectivity up to 2048 rows),
            // bypass approximate graph traversal and run exact filtered scoring for 100% recall.
            let highly_selective = sorted_ids.len() <= 256
                || (live_docs > 0 && sorted_ids.len() * 50 <= live_docs && sorted_ids.len() <= 2048);
            if approx && highly_selective {
                return self.eval_exact_subset(conn, meta, knn, &sorted_ids);
            }

            // Medium/broad selectivity: use single-bind `json_each` subquery (no 32k param cap!)
            // with adaptive candidate expansion on approximate indexes.
            let qbytes: Vec<u8> = knn.vector.iter().flat_map(|v| v.to_le_bytes()).collect();
            let json_ids = rowids_to_json_array(&sorted_ids);
            let target_k = if approx && live_docs > 0 && sorted_ids.len() * 2 <= live_docs {
                (knn.k * 4).min(4096).min(sorted_ids.len())
            } else {
                knn.k.min(sorted_ids.len())
            };
            let sql = format!(
                "SELECT rowid, distance FROM _vec WHERE \"{}\" MATCH ?1 AND k = ?2 AND rowid IN (SELECT value FROM json_each(?3))",
                knn.field
            );
            let mut stmt = conn.prepare(&sql).map_err(map_sqlite_err)?;
            let rows: Vec<(i64, f64)> = stmt
                .query_map(params![qbytes, target_k as i64, json_ids], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
                })
                .map_err(map_sqlite_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sqlite_err)?;

            // Safety net: if a disconnected filtered subgraph returned fewer than needed,
            // fall back to exact scoring over surviving rows when within budget.
            let expected_min = knn.k.min(sorted_ids.len());
            if approx && rows.len() < expected_min && sorted_ids.len() <= 8192 {
                return self.eval_exact_subset(conn, meta, knn, &sorted_ids);
            }

            let eval = rows.len() as u64;
            let scored: Vec<(i64, f64)> = rows
                .into_iter()
                .filter(|(_, d)| {
                    passes_vector_cutoff(*d, meta.metric, knn.max_distance, knn.min_similarity)
                })
                .take(knn.k)
                .map(|(rid, d)| (rid, distance_to_score(d)))
                .collect();
            return Ok((scored, format!("{mode}_filtered"), approx, eval));
        }

        let qbytes: Vec<u8> = knn.vector.iter().flat_map(|v| v.to_le_bytes()).collect();
        let sql = format!(
            "SELECT rowid, distance FROM _vec WHERE \"{}\" MATCH ?1 AND k = ?2",
            knn.field
        );
        let mut stmt = conn.prepare(&sql).map_err(map_sqlite_err)?;
        let rows: Vec<(i64, f64)> = stmt
            .query_map(params![qbytes, knn.k as i64], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
            })
            .map_err(map_sqlite_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite_err)?;

        let eval = rows.len() as u64;
        let scored: Vec<(i64, f64)> = rows
            .into_iter()
            .filter(|(_, d)| {
                passes_vector_cutoff(*d, meta.metric, knn.max_distance, knn.min_similarity)
            })
            .map(|(rid, d)| (rid, distance_to_score(d)))
            .collect();
        Ok((scored, mode, approx, eval))
    }

    fn compute_aggs(
        &self,
        conn: &Connection,
        aggs: &BTreeMap<String, AggSpec>,
        matched_rowids: &[i64],
        all_live: bool,
    ) -> Result<BTreeMap<String, AggResult>, DslError> {
        let mut out = BTreeMap::new();
        if aggs.is_empty() {
            return Ok(out);
        }
        let json_ids = if all_live || matched_rowids.is_empty() {
            None
        } else {
            Some(rowids_to_json_array(matched_rowids))
        };

        for (name, spec) in aggs {
            match spec {
                AggSpec::Terms(t) => {
                    if matched_rowids.is_empty() {
                        out.insert(name.clone(), AggResult::Buckets { buckets: Vec::new() });
                        continue;
                    }
                    let kind = self
                        .schema
                        .mappings
                        .properties
                        .get(&t.field)
                        .map(|m| m.kind);
                    if let Some(k) = kind {
                        if self.schema.is_kw_indexed(&t.field) {
                            let buckets: Vec<AggBucket> = if let Some(ref jids) = json_ids {
                                let mut stmt = conn
                                    .prepare(
                                        "SELECT d.term, COUNT(*) AS cnt
                                         FROM _facet_kw f
                                         JOIN _dict_terms d ON d.code = f.code
                                         WHERE f.field = ?1 AND f.rowid IN (SELECT value FROM json_each(?2))
                                         GROUP BY f.code
                                         ORDER BY cnt DESC, d.term ASC
                                         LIMIT ?3",
                                    )
                                    .map_err(map_sqlite_err)?;
                                let mapped = stmt
                                    .query_map(params![t.field, jids, t.size as i64], |r| {
                                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
                                    })
                                    .map_err(map_sqlite_err)?;
                                mapped
                                    .map(|r| {
                                        r.map(|(term, doc_count)| AggBucket {
                                            key: decode_kw_term(k, term),
                                            doc_count,
                                        })
                                    })
                                    .collect::<Result<Vec<_>, _>>()
                                    .map_err(map_sqlite_err)?
                            } else {
                                let mut stmt = conn
                                    .prepare(
                                        "SELECT d.term, COUNT(*) AS cnt
                                         FROM _facet_kw f
                                         JOIN _dict_terms d ON d.code = f.code
                                         WHERE f.field = ?1
                                         GROUP BY f.code
                                         ORDER BY cnt DESC, d.term ASC
                                         LIMIT ?2",
                                    )
                                    .map_err(map_sqlite_err)?;
                                let mapped = stmt
                                    .query_map(params![t.field, t.size as i64], |r| {
                                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
                                    })
                                    .map_err(map_sqlite_err)?;
                                mapped
                                    .map(|r| {
                                        r.map(|(term, doc_count)| AggBucket {
                                            key: decode_kw_term(k, term),
                                            doc_count,
                                        })
                                    })
                                    .collect::<Result<Vec<_>, _>>()
                                    .map_err(map_sqlite_err)?
                            };
                            out.insert(name.clone(), AggResult::Buckets { buckets });
                            continue;
                        } else if self.schema.is_num_indexed(&t.field) {
                            let buckets: Vec<AggBucket> = if let Some(ref jids) = json_ids {
                                let mut stmt = conn
                                    .prepare(
                                        "SELECT val, COUNT(*) AS cnt
                                         FROM _facet_num
                                         WHERE field = ?1 AND rowid IN (SELECT value FROM json_each(?2))
                                         GROUP BY val
                                         ORDER BY cnt DESC, val ASC
                                         LIMIT ?3",
                                    )
                                    .map_err(map_sqlite_err)?;
                                let mapped = stmt
                                    .query_map(params![t.field, jids, t.size as i64], |r| {
                                        Ok(AggBucket {
                                            key: json!(r.get::<_, f64>(0)?),
                                            doc_count: r.get::<_, i64>(1)? as u64,
                                        })
                                    })
                                    .map_err(map_sqlite_err)?;
                                mapped
                                    .collect::<Result<Vec<_>, _>>()
                                    .map_err(map_sqlite_err)?
                            } else {
                                let mut stmt = conn
                                    .prepare(
                                        "SELECT val, COUNT(*) AS cnt
                                         FROM _facet_num
                                         WHERE field = ?1
                                         GROUP BY val
                                         ORDER BY cnt DESC, val ASC
                                         LIMIT ?2",
                                    )
                                    .map_err(map_sqlite_err)?;
                                let mapped = stmt
                                    .query_map(params![t.field, t.size as i64], |r| {
                                        Ok(AggBucket {
                                            key: json!(r.get::<_, f64>(0)?),
                                            doc_count: r.get::<_, i64>(1)? as u64,
                                        })
                                    })
                                    .map_err(map_sqlite_err)?;
                                mapped
                                    .collect::<Result<Vec<_>, _>>()
                                    .map_err(map_sqlite_err)?
                            };
                            out.insert(name.clone(), AggResult::Buckets { buckets });
                            continue;
                        }
                    }
                    out.insert(name.clone(), AggResult::Buckets { buckets: Vec::new() });
                }
                AggSpec::Range(r) => {
                    let mut buckets = Vec::with_capacity(r.ranges.len());
                    for def in &r.ranges {
                        let count: u64 = if matched_rowids.is_empty() {
                            0
                        } else {
                            let mut sql = String::from("SELECT COUNT(*) FROM _facet_num WHERE field=?1");
                            let mut binds: Vec<SqlValue> = vec![SqlValue::Text(r.field.clone())];
                            if let Some(f) = def.from {
                                binds.push(SqlValue::Real(f));
                                sql.push_str(&format!(" AND val >= ?{}", binds.len()));
                            }
                            if let Some(t) = def.to {
                                binds.push(SqlValue::Real(t));
                                sql.push_str(&format!(" AND val < ?{}", binds.len()));
                            }
                            if let Some(ref jids) = json_ids {
                                binds.push(SqlValue::Text(jids.clone()));
                                sql.push_str(&format!(
                                    " AND rowid IN (SELECT value FROM json_each(?{}))",
                                    binds.len()
                                ));
                            }
                            conn.query_row(&sql, rusqlite::params_from_iter(binds), |row| {
                                Ok(row.get::<_, i64>(0)? as u64)
                            })
                            .map_err(map_sqlite_err)?
                        };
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
                    if matched_rowids.is_empty() {
                        out.insert(name.clone(), AggResult::Buckets { buckets: Vec::new() });
                        continue;
                    }
                    let buckets: Vec<AggBucket> = if let Some(ref jids) = json_ids {
                        let mut stmt = conn
                            .prepare(
                                "SELECT (CAST(val AS INTEGER) / ?2) * ?2 AS b, COUNT(*)
                                 FROM _facet_num
                                 WHERE field = ?1 AND rowid IN (SELECT value FROM json_each(?3))
                                 GROUP BY b
                                 ORDER BY b ASC",
                            )
                            .map_err(map_sqlite_err)?;
                        let mapped = stmt
                            .query_map(params![dh.field, step_secs, jids], |r| {
                                Ok(AggBucket {
                                    key: json!(r.get::<_, i64>(0)?),
                                    doc_count: r.get::<_, i64>(1)? as u64,
                                })
                            })
                            .map_err(map_sqlite_err)?;
                        mapped
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(map_sqlite_err)?
                    } else {
                        let mut stmt = conn
                            .prepare(
                                "SELECT (CAST(val AS INTEGER) / ?2) * ?2 AS b, COUNT(*)
                                 FROM _facet_num
                                 WHERE field = ?1
                                 GROUP BY b
                                 ORDER BY b ASC",
                            )
                            .map_err(map_sqlite_err)?;
                        let mapped = stmt
                            .query_map(params![dh.field, step_secs], |r| {
                                Ok(AggBucket {
                                    key: json!(r.get::<_, i64>(0)?),
                                    doc_count: r.get::<_, i64>(1)? as u64,
                                })
                            })
                            .map_err(map_sqlite_err)?;
                        mapped
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(map_sqlite_err)?
                    };
                    out.insert(name.clone(), AggResult::Buckets { buckets });
                }
                AggSpec::Stats(s) => {
                    if matched_rowids.is_empty() {
                        out.insert(
                            name.clone(),
                            AggResult::Stats {
                                count: 0,
                                min: None,
                                max: None,
                                avg: None,
                                sum: 0.0,
                            },
                        );
                        continue;
                    }
                    let row: (i64, Option<f64>, Option<f64>, Option<f64>, f64) =
                        if let Some(ref jids) = json_ids {
                            conn.query_row(
                                "SELECT COUNT(*), MIN(val), MAX(val), AVG(val), COALESCE(SUM(val), 0.0)
                                 FROM _facet_num
                                 WHERE field = ?1 AND rowid IN (SELECT value FROM json_each(?2))",
                                params![s.field, jids],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                            )
                            .map_err(map_sqlite_err)?
                        } else {
                            conn.query_row(
                                "SELECT COUNT(*), MIN(val), MAX(val), AVG(val), COALESCE(SUM(val), 0.0)
                                 FROM _facet_num
                                 WHERE field = ?1",
                                [s.field.as_str()],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                            )
                            .map_err(map_sqlite_err)?
                        };
                    out.insert(
                        name.clone(),
                        AggResult::Stats {
                            count: row.0 as u64,
                            min: row.1,
                            max: row.2,
                            avg: row.3,
                            sum: row.4,
                        },
                    );
                }
            }
        }
        Ok(out)
    }
}

fn sync_facets_only(schema: &ShardSchema, tx: &Connection, rowid: i64) -> Result<(), DslError> {
    let doc_row: Option<(i64, String)> = tx
        .query_row(
            "SELECT deleted, json(_source) FROM _docs WHERE rowid=?1",
            [rowid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(map_sqlite_err)?;
    let live_source: Option<Value> = match doc_row {
        Some((0, txt)) => Some(serde_json::from_str(&txt).map_err(|e| DslError::Storage {
            reason: e.to_string(),
        })?),
        _ => None,
    };
    sync_facets_with_source(schema, tx, rowid, live_source.as_ref())
}

fn sync_facets_with_source(
    schema: &ShardSchema,
    tx: &Connection,
    rowid: i64,
    live_source: Option<&Value>,
) -> Result<(), DslError> {
    if !schema.kw_fields.is_empty() {
        tx.execute("DELETE FROM _facet_kw WHERE rowid=?1", [rowid])
            .map_err(map_sqlite_err)?;
        if let Some(obj) = live_source.and_then(Value::as_object) {
            for (field, kind) in &schema.kw_fields {
                if let Some(val) = obj.get(field) {
                    if let Some(term) = kw_term_string(*kind, val) {
                        tx.execute(
                            "INSERT OR IGNORE INTO _dict_terms(field, term) VALUES(?1, ?2)",
                            params![field, term],
                        )
                        .map_err(map_sqlite_err)?;
                        let code: i64 = tx
                            .query_row(
                                "SELECT code FROM _dict_terms WHERE field=?1 AND term=?2",
                                params![field, term],
                                |r| r.get(0),
                            )
                            .map_err(map_sqlite_err)?;
                        tx.execute(
                            "INSERT OR IGNORE INTO _facet_kw(field, code, rowid) VALUES(?1, ?2, ?3)",
                            params![field, code, rowid],
                        )
                        .map_err(map_sqlite_err)?;
                    }
                }
            }
        }
    }
    if !schema.num_fields.is_empty() {
        tx.execute("DELETE FROM _facet_num WHERE rowid=?1", [rowid])
            .map_err(map_sqlite_err)?;
        if let Some(obj) = live_source.and_then(Value::as_object) {
            for (field, _) in &schema.num_fields {
                if let Some(num) = obj.get(field).and_then(Value::as_f64) {
                    if num.is_finite() {
                        tx.execute(
                            "INSERT OR IGNORE INTO _facet_num(field, val, rowid) VALUES(?1, ?2, ?3)",
                            params![field, num, rowid],
                        )
                        .map_err(map_sqlite_err)?;
                    }
                }
            }
        }
    }
    Ok(())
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
        let prepared = self.prepare_writes(ops.iter().map(|op| {
            (op.action, op.id.as_str(), op.source.as_ref(), None)
        }))?;
        self.commit_prepared(prepared, request_id, dry_run, None)
    }

    fn bulk_binary(
        &self,
        ops: &[BinaryDocOp],
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        let prepared = self.prepare_writes(ops.iter().map(|op| {
            (op.action, op.id.as_str(), op.source.as_ref(), Some(&op.vectors))
        }))?;
        self.commit_prepared(prepared, request_id, dry_run, None)
    }

    fn search(
        &self,
        req: &SearchRequest,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<SearchResponse, DslError> {
        self.search_inner(req, cancelled, None, false)
    }

    fn search_with_scan_rows(
        &self,
        req: &SearchRequest,
        cancelled: Option<Arc<AtomicBool>>,
        counts: Option<&QueryScanRows>,
    ) -> Result<SearchResponse, DslError> {
        self.search_inner(req, cancelled, counts, false)
    }
}

impl LocalShard {
    pub(crate) fn visit_sources(
        &self,
        mut visitor: impl FnMut(String, String) -> Result<(), DslError>,
    ) -> Result<(), DslError> {
        let conn = self.reader.lock().expect("reader lock");
        let mut stmt = conn
            .prepare("SELECT doc_id, json(_source) FROM _docs WHERE deleted=0")
            .map_err(map_sqlite_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(map_sqlite_err)?;
        for row in rows {
            let (id, source) = row.map_err(map_sqlite_err)?;
            visitor(id, source)?;
        }
        Ok(())
    }

    pub(crate) fn replace_documents(
        &self,
        expected: &CreateIndexRequest,
        documents: &BTreeMap<String, Value>,
    ) -> Result<BulkResponse, DslError> {
        if documents.is_empty() || self.schema.settings != expected.settings
            || self.schema.mappings != expected.mappings
            || expected.settings.storage != vecsearch_dsl::StorageMode::Sqlite
        {
            return Err(DslError::invalid(
                "replacement requires a nonempty snapshot and matching SQLite index",
                "choose a new index and verify the input",
            ));
        }
        let prepared = self.prepare_writes(documents.iter().map(|(id, source)| {
            (BulkAction::Index, id.as_str(), Some(source), None)
        }))?;
        self.commit_prepared(prepared, None, false, Some(documents))
    }

    fn prepare_writes<'a>(
        &'a self,
        inputs: impl ExactSizeIterator<Item = WriteInput<'a>>,
    ) -> Result<Vec<PreparedWrite<'a>>, DslError> {
        let mut prepared = Vec::with_capacity(inputs.len());
        let mut embeddings = Vec::new();
        for (action, id, source, binary) in inputs {
            let mut vectors = Vec::new();
            if matches!(action, BulkAction::Index | BulkAction::Create) {
                let source = source.ok_or_else(|| {
                    DslError::invalid("missing document source", "provide a JSON object")
                })?;
                vectors = self.prepare_doc(source, binary, prepared.len(), &mut embeddings)?;
                if let Some(binary) = binary {
                    self.overlay_binary_vectors(binary, &mut vectors)?;
                }
            }
            prepared.push((action, id, source, vectors));
        }

        let limit = self
            .schema
            .settings
            .auto_embed_batch_size
            .map_or(1, |n| usize::from(n.get()));
        if limit == 1 {
            for job in &embeddings {
                self.embed_write_group(std::slice::from_ref(job), &mut prepared)?;
            }
        } else {
            let mut groups = BTreeMap::<_, Vec<_>>::new();
            for job in embeddings {
                groups
                    .entry((job.model, job.dimensions))
                    .or_default()
                    .push(job);
            }
            for jobs in groups.values() {
                for batch in jobs.chunks(limit) {
                    self.embed_write_group(batch, &mut prepared)?;
                }
            }
        }
        Ok(prepared)
    }

    fn embed_write_group(
        &self,
        jobs: &[AutoEmbedding<'_>],
        prepared: &mut [PreparedWrite<'_>],
    ) -> Result<(), DslError> {
        let AutoEmbedding {
            field,
            model,
            dimensions,
            ..
        } = jobs[0];
        let embedder = self.models.get_embedder(model).ok_or_else(|| DslError::SpaceMismatch {
            reason: format!("auto-embed for '{field}' requires registered embedder '{model}'"),
            hint: format!("register embedder '{model}' in settings.embedders or supply '{field}' explicitly"),
        })?;
        if embedder.dimensions() != dimensions {
            return Err(DslError::SpaceMismatch {
                reason: format!(
                    "embedder '{model}' produces {} dims, field '{field}' expects {dimensions}",
                    embedder.dimensions()
                ),
                hint: "match embedder dimensions with field mapping".into(),
            });
        }
        let texts: Vec<_> = jobs.iter().map(|job| job.text).collect();
        let vectors = embedder.embed(&texts, None)?;
        if vectors.len() != jobs.len() {
            return Err(DslError::Storage {
                reason: format!(
                    "embedder '{model}' returned {} vectors for {} inputs",
                    vectors.len(),
                    jobs.len()
                ),
            });
        }
        for (job, vector) in jobs.iter().zip(vectors) {
            if vector.len() != dimensions || vector.iter().any(|value| !value.is_finite()) {
                return Err(DslError::SpaceMismatch {
                    reason: format!(
                        "embedder '{model}' must return {dimensions} finite values for '{}'",
                        job.field
                    ),
                    hint: "check embedder output and field mapping".into(),
                });
            }
            let bytes = vector.into_iter().flat_map(f32::to_le_bytes).collect();
            prepared[job.slot]
                .3
                .push((job.field.to_owned(), Some(model.to_owned()), bytes));
        }
        Ok(())
    }

    fn overlay_binary_vectors(
        &self,
        binary: &BTreeMap<String, Vec<u8>>,
        vectors: &mut Vec<PackedVector>,
    ) -> Result<(), DslError> {
        for (field, raw_bytes) in binary {
            let meta = self.schema.dense_field(field).ok_or_else(|| {
                DslError::invalid(
                    format!("binary vector field '{field}' is not mapped as knn_vector"),
                    "declare the field as type \"knn_vector\" in PUT /{index}",
                )
            })?;
            if raw_bytes.len() != meta.dim * 4 {
                return Err(DslError::SpaceMismatch {
                    reason: format!(
                        "binary vector '{field}' has {} bytes, expected {} ({} float32s)",
                        raw_bytes.len(),
                        meta.dim * 4,
                        meta.dim
                    ),
                    hint: format!("pack {} little-endian f32 values", meta.dim),
                });
            }
            for chunk in raw_bytes.chunks_exact(4) {
                let v = f32::from_le_bytes(chunk.try_into().unwrap());
                if !v.is_finite() {
                    return Err(DslError::invalid(
                        format!("binary vector '{field}' contains non-finite float"),
                        "ensure all packed f32 values are finite",
                    ));
                }
            }
            vectors.retain(|(f, _, _)| f != field);
            vectors.push((field.clone(), meta.model_id.clone(), raw_bytes.clone()));
        }
        Ok(())
    }

    fn removed_ids(
        tx: &Connection,
        replacement: Option<&BTreeMap<String, Value>>,
    ) -> Result<Vec<String>, DslError> {
        let mut removed = Vec::new();
        let Some(documents) = replacement else { return Ok(removed) };
        let mut stmt = tx
            .prepare("SELECT doc_id FROM _docs WHERE deleted=0")
            .map_err(map_sqlite_err)?;
        let ids = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(map_sqlite_err)?;
        for id in ids {
            let id = id.map_err(map_sqlite_err)?;
            if !documents.contains_key(&id) {
                removed.push(id);
            }
        }
        Ok(removed)
    }

    fn commit_prepared(
        &self,
        prepared: Vec<PreparedWrite<'_>>,
        request_id: Option<&str>,
        dry_run: bool,
        replacement: Option<&BTreeMap<String, Value>>,
    ) -> Result<BulkResponse, DslError> {
        let start = Instant::now();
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

        // Compute removals under the writer lock so the capture sees the same
        // document set as the write.
        let removed = Self::removed_ids(&tx, replacement)?;
        if self.schema.settings.versioned && !dry_run {
            let existing_edits = prepared
                .iter()
                .filter(|(action, _, _, _)| !matches!(action, BulkAction::Create))
                .map(|(_, id, _, _)| *id);
            self.stage_cold_vectors(
                &tx,
                existing_edits.chain(removed.iter().map(String::as_str)),
            )?;
        }

        let capture_bytes = {
            let mut session = if self.schema.settings.versioned && !dry_run {
                let mut s = Session::new(&tx).map_err(map_sqlite_err)?;
                s.attach(Some("_docs")).map_err(map_sqlite_err)?;
                s.attach(Some("_source_vectors")).map_err(map_sqlite_err)?;
                Some(s)
            } else {
                None
            };

            let deletes = removed.iter().map(|id| (BulkAction::Delete, id.as_str(), None, Vec::new()));
            for (action, doc_id, source, vectors) in prepared.into_iter().chain(deletes) {
                let existing: Option<(i64, i64)> = tx
                    .query_row(
                        "SELECT rowid, deleted FROM _docs WHERE doc_id=?1",
                        [doc_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(map_sqlite_err)?;

                match action {
                    BulkAction::Create => {
                        if matches!(existing, Some((_, 0))) {
                            any_error = true;
                            items.push(BulkItemResult {
                                action,
                                id: doc_id.to_string(),
                                status: 409,
                                result: "conflict".to_string(),
                                error: Some("document already exists".to_string()),
                            });
                            continue;
                        }
                        if dry_run {
                            items.push(BulkItemResult {
                                action,
                                id: doc_id.to_string(),
                                status: 201,
                                result: "would_create".to_string(),
                                error: None,
                            });
                            continue;
                        }
                        let src_json = serde_json::to_string(source.unwrap())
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
                                params![doc_id, next_rev, src_json],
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
                            action,
                            id: doc_id.to_string(),
                            status: 201,
                            result: "created".to_string(),
                            error: None,
                        });
                    }
                    BulkAction::Index => {
                        let existed_live = matches!(existing, Some((_, 0)));
                        if dry_run {
                            items.push(BulkItemResult {
                                action,
                                id: doc_id.to_string(),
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
                        let src_json = serde_json::to_string(source.unwrap())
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
                                params![doc_id, next_rev, src_json],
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
                            action,
                            id: doc_id.to_string(),
                            status: if existed_live { 200 } else { 201 },
                            result: if existed_live { "updated" } else { "created" }.to_string(),
                            error: None,
                        });
                    }
                    BulkAction::Delete => {
                        let Some((rid, 0)) = existing else {
                            items.push(BulkItemResult {
                                action,
                                id: doc_id.to_string(),
                                status: 404,
                                result: "not_found".to_string(),
                                error: None,
                            });
                            continue;
                        };
                        if dry_run {
                            items.push(BulkItemResult {
                                action,
                                id: doc_id.to_string(),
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
                            action,
                            id: doc_id.to_string(),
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
}

impl LocalShard {
    pub(crate) fn search_one_shot(&self, req: &SearchRequest) -> Result<SearchResponse, DslError> {
        self.search_inner(req, None, None, true)
    }

    fn search_inner(
        &self,
        req: &SearchRequest,
        cancelled: Option<Arc<AtomicBool>>,
        scan_rows: Option<&QueryScanRows>,
        one_shot_reader: bool,
    ) -> Result<SearchResponse, DslError> {
        req.validate()?;
        let start = Instant::now();
        let cancel_ref = cancelled.as_deref();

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
        let one_shot_reader = one_shot_reader
            && self.cold_store.is_none()
            && matches!(&effective_raw, Query::Knn(knn)
                if knn.filter.as_deref().is_some_and(is_metadata_filter));
        let is_match_all = matches!(effective_raw, Query::MatchAll(_));
        let effective_query = self.resolve_neural_queries(&effective_raw, cancel_ref)?;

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
                let live_docs: usize = tx
                    .query_row("SELECT COUNT(*) FROM _docs WHERE deleted=0", [], |r| {
                        Ok(r.get::<_, i64>(0)? as usize)
                    })
                    .map_err(map_sqlite_err)?;
                let rerank_window = req.rescore.as_ref().map(|r| r.window_size).unwrap_or(0);
                let fetch_limit = (req.from + req.size).max(rerank_window).max(100);
                let capped = Cell::new(false);
                let lexical = matches!(effective_query, Query::Match(_) | Query::MultiMatch(_));
                let (mut scored, mode, approximate, candidates_evaluated) = self.eval_query(
                    &tx,
                    &effective_query,
                    None,
                    fetch_limit,
                    QueryContext {
                        live_docs,
                        scan_rows,
                        one_shot_reader,
                        capped: &capped,
                    },
                )?;

                let capped = capped.get();
                let total_matches = TotalHits {
                    // A capped plain text match has at least one more row.
                    value: (scored.len() + usize::from(lexical && capped)) as u64,
                    relation: if capped { "gte" } else { "eq" }.into(),
                };
                let matched_rowids: Vec<i64> = scored.iter().map(|(r, _)| *r).collect();
                let all_live = is_match_all && matched_rowids.len() == live_docs;
                let aggregations =
                    self.compute_aggs(&tx, &req.aggs, &matched_rowids, all_live)?;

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
                // Extend fetch across any equal-score ties at the cutoff boundary so
                // canonical `(score DESC, doc_id ASC)` tie-breaking is exact even across rowid order.
                let mut fetch_n = take_count.min(scored.len());
                if req.sort.is_empty() && fetch_n > 0 && fetch_n < scored.len() {
                    let cutoff_score = scored[fetch_n - 1].1;
                    while fetch_n < scored.len()
                        && (scored[fetch_n].1 - cutoff_score).abs() <= 1e-12
                    {
                        fetch_n += 1;
                    }
                }
                let page = scored.into_iter().take(fetch_n).collect::<Vec<_>>();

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
                if req.sort.is_empty() {
                    fetched.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                }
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

        if let Some(ref rescore) = req.rescore {
            if let Some(ref reranker_name) = rescore.reranker {
                let reranker = self.models.get_reranker(reranker_name).ok_or_else(|| {
                    DslError::invalid(
                        format!("reranker '{reranker_name}' is not registered"),
                        format!(
                            "configure settings.rerankers.{reranker_name} or register it in Engine"
                        ),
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
                total: total_matches,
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

    /// Export an immutable public single-shard snapshot (`.vsnap`) strictly projecting
    /// `opts.public_fields`, omitting deleted documents, private fields, and all
    /// `_requests`/`_changes` Session write history.
    pub fn export_public_snapshot(
        &self,
        opts: &PublicSnapshotOptions,
    ) -> Result<PublicSnapshot, DslError> {
        if opts.public_fields.is_empty() {
            return Err(DslError::invalid(
                "export_public_snapshot requires a non-empty public_fields allowlist",
                "specify explicit public fields such as [\"kind\",\"title\",\"url\",\"passage\"] so private fields cannot leak",
            ));
        }

        let vector_meta = if opts.include_vectors {
            let chosen = match &opts.vector_field {
                Some(name) => Some(self.schema.dense_field(name).ok_or_else(|| {
                    DslError::invalid(
                        format!("vector_field '{name}' is not mapped as knn_vector"),
                        "pass a mapped knn_vector field name or set include_vectors=false",
                    )
                })?),
                None => self.schema.dense_fields.first(),
            };
            chosen.map(|m| SnapshotVectorMeta {
                name: m.name.clone(),
                dim: m.dim,
                metric: m.metric,
                model_id: m.model_id.clone(),
                model_rev: m.model_rev.clone(),
            })
        } else {
            None
        };

        let public_set: HashSet<&str> = opts.public_fields.iter().map(String::as_str).collect();
        let text_fields: Vec<String> = self
            .schema
            .text_fields
            .iter()
            .filter(|f| public_set.contains(f.as_str()))
            .cloned()
            .collect();
        let keyword_fields: Vec<String> = self
            .schema
            .kw_fields
            .iter()
            .filter(|(f, _)| public_set.contains(f.as_str()))
            .map(|(f, _)| f.clone())
            .collect();

        let conn = self.reader.lock().expect("reader lock");
        let tx = conn.unchecked_transaction().map_err(map_sqlite_err)?;

        let mut vec_map: HashMap<i64, Vec<f32>> = HashMap::new();
        if let Some(ref vm) = vector_meta {
            let mut vstmt = tx
                .prepare("SELECT rowid, vector FROM _source_vectors WHERE field=?1")
                .map_err(map_sqlite_err)?;
            let vrows = vstmt
                .query_map([&vm.name], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))
                .map_err(map_sqlite_err)?;
            for row in vrows {
                let (rid, blob) = row.map_err(map_sqlite_err)?;
                if blob.len() == vm.dim * 4 {
                    let mut v = Vec::with_capacity(vm.dim);
                    for chunk in blob.chunks_exact(4) {
                        v.push(f32::from_le_bytes(chunk.try_into().unwrap()));
                    }
                    vec_map.insert(rid, v);
                }
            }
        }

        let mut stmt = tx
            .prepare("SELECT rowid, doc_id, json(_source) FROM _docs WHERE deleted=0 ORDER BY doc_id ASC")
            .map_err(map_sqlite_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(map_sqlite_err)?;

        let mut docs = Vec::new();
        for row in rows {
            let (rid, doc_id, src_text) = row.map_err(map_sqlite_err)?;
            let full: Value = serde_json::from_str(&src_text).map_err(|e| DslError::Storage {
                reason: format!("parse source for '{doc_id}': {e}"),
            })?;
            let mut projected = Map::new();
            if let Some(obj) = full.as_object() {
                for f in &opts.public_fields {
                    if let Some(v) = obj.get(f) {
                        projected.insert(f.clone(), v.clone());
                    }
                }
            }
            docs.push(SnapshotDoc {
                doc_id,
                source: Value::Object(projected),
                vector: vec_map.remove(&rid),
            });
        }
        drop(stmt);
        tx.rollback().map_err(map_sqlite_err)?;

        Ok(PublicSnapshot {
            meta: SnapshotMeta {
                index: self.index.clone(),
                public_fields: opts.public_fields.clone(),
                text_fields,
                keyword_fields,
                vector_field: vector_meta,
            },
            docs,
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

#[cfg(test)]
#[path = "tiered_tests.rs"]
mod tiered_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Embedder, Engine};
    use tempfile::tempdir;
    use vecsearch_dsl::{OutputFormat, RenderOptions, parse_bulk_ndjson, render_search};

    struct ToyEmbedder;

    struct RecordingEmbedder {
        id: &'static str,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl Embedder for RecordingEmbedder {
        fn model_id(&self) -> &str {
            self.id
        }

        fn dimensions(&self) -> usize {
            2
        }

        fn embed(&self, texts: &[&str], _: Option<&AtomicBool>) -> Result<Vec<Vec<f32>>, DslError> {
            self.calls
                .lock()
                .unwrap()
                .push(texts.iter().map(|s| (*s).to_owned()).collect());
            Ok(texts
                .iter()
                .filter_map(|&text| match text {
                    "missing" => None,
                    "invalid" => Some(vec![f32::NAN, 0.0]),
                    _ => Some(vec![text.parse().unwrap(), 0.0]),
                })
                .collect())
        }
    }

    #[test]
    fn bulk_auto_embeddings_group_compatible_inputs_and_preserve_vector_order() {
        let dir = tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();
        let a = Arc::new(RecordingEmbedder {
            id: "model-a",
            calls: Mutex::new(Vec::new()),
        });
        let b = Arc::new(RecordingEmbedder {
            id: "model-b",
            calls: Mutex::new(Vec::new()),
        });
        engine.register_embedder("model-a", a.clone());
        engine.register_embedder("model-b", b.clone());
        let mapping = CreateIndexRequest::parse_json(r#"{
            "settings": {"auto_embed_batch_size": 2},
            "mappings": {"properties": {
                "title": {"type": "text"},
                "a": {"type": "knn_vector", "dimension": 2, "space_type": "l2", "source_field": "title", "model_id": "model-a"},
                "b": {"type": "knn_vector", "dimension": 2, "space_type": "l2", "source_field": "title", "model_id": "model-b"}
            }}
        }"#).unwrap();
        let index = "embedding-batches";
        engine.create_index(index, &mapping).unwrap();
        let op = |id: &str, source, vectors| BinaryDocOp {
            action: BulkAction::Index,
            id: id.into(),
            source: Some(source),
            vectors,
        };
        let bytes = [8.0_f32, 0.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let ops = [
            op("d1", json!({"title":"1"}), BTreeMap::new()),
            op("d2", json!({"title":"2", "a":[9,0]}), BTreeMap::new()),
            op(
                "d3",
                json!({"title":"3"}),
                BTreeMap::from([("b".into(), bytes)]),
            ),
        ];
        let result = engine.bulk_binary(index, &ops, None, false).unwrap();
        assert!(!result.errors);
        assert_eq!(*a.calls.lock().unwrap(), [vec!["1", "3"]]);
        assert_eq!(*b.calls.lock().unwrap(), [vec!["1", "2"]]);
        for (field, point, expected) in [("a", 3, ["d3", "d1", "d2"]), ("b", 2, ["d2", "d1", "d3"])]
        {
            let query = SearchRequest::parse_json(
                &json!({
                    "size":3, "query":{"knn":{"field":field,"vector":[point,0],"k":3}}
                })
                .to_string(),
            )
            .unwrap();
            let result = engine.search(index, &query, None).unwrap();
            assert_eq!(
                result
                    .hits
                    .hits
                    .iter()
                    .map(|hit| hit.id.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(result.hits.hits[0].score, Some(1.0));
        }

        for (i, bad) in ["missing", "invalid"].into_iter().enumerate() {
            let ndjson = format!(
                "{{\"index\":{{\"_id\":\"d1\"}}}}\n{{\"title\":\"5\"}}\n{{\"index\":{{\"_id\":\"failed{i}\"}}}}\n{{\"title\":\"{bad}\"}}\n"
            );
            let ops = parse_bulk_ndjson(&ndjson, Some(index)).unwrap();
            assert!(engine.bulk(index, &ops, None, false).is_err());
            assert_eq!(
                engine.get_doc(index, "d1").unwrap()["_source"]["title"],
                "1"
            );
            assert!(engine.get_doc(index, &format!("failed{i}")).is_err());
        }
    }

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
    fn selectivity_routing_exact_fallback_vs_filtered_hnsw_and_fast_facets() {
        let dir = tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();
        let mapping = CreateIndexRequest::parse_json(
            r#"{
                "mappings": {
                    "properties": {
                        "title": { "type": "text" },
                        "tier": { "type": "keyword" },
                        "price": { "type": "double" },
                        "emb": { "type": "knn_vector", "dimension": 16, "index_kind": "hnsw", "index_options": { "m": 8, "ef_construction": 64 } }
                    }
                }
            }"#,
        )
        .unwrap();
        engine.create_index("selectivity", &mapping).unwrap();

        // 400 docs: 10 "rare" docs (2.5% -> exact fallback) vs 390 "common" docs (97.5% -> filtered HNSW).
        let mut ndjson = String::new();
        for i in 0..400usize {
            let mut vec = vec![-0.4f32; 16];
            vec[i % 16] = 1.0 + (i as f32) * 0.001;
            let tier = if i < 10 { "rare" } else { "common" };
            ndjson.push_str(&format!("{{\"index\":{{\"_id\":\"r{i}\"}}}}\n"));
            ndjson.push_str(&format!(
                "{{\"title\":\"catalog item number {i}\",\"tier\":\"{tier}\",\"price\":{}.0,\"emb\":{}}}\n",
                i % 100,
                serde_json::to_string(&vec).unwrap()
            ));
        }
        let ops = parse_bulk_ndjson(&ndjson, Some("selectivity")).unwrap();
        engine.bulk("selectivity", &ops, None, false).unwrap();

        let mut q = vec![-0.4f32; 16];
        q[3] = 1.003;
        // Highly selective filter ("rare" = 10/400) -> triggers exact_filtered_fallback (100% recall, approximate=false).
        let rare_req = SearchRequest::parse_json(&format!(
            r#"{{
                "knn": {{ "field": "emb", "vector": {}, "k": 3, "filter": {{ "term": {{ "tier": "rare" }} }} }}
            }}"#,
            serde_json::to_string(&q).unwrap()
        ))
        .unwrap();
        let rare_resp = engine.search("selectivity", &rare_req, None).unwrap();
        assert_eq!(rare_resp.strategy.mode, "exact_filtered_fallback");
        assert!(!rare_resp.strategy.approximate);
        assert_eq!(rare_resp.hits.hits[0].id, "r3");

        // Broad filter ("common" = 390/400) -> stays on filtered HNSW (`vec0_knn_hnsw_filtered`).
        let common_req = SearchRequest::parse_json(&format!(
            r#"{{
                "knn": {{ "field": "emb", "vector": {}, "k": 3, "filter": {{ "term": {{ "tier": "common" }} }} }}
            }}"#,
            serde_json::to_string(&q).unwrap()
        ))
        .unwrap();
        let common_resp = engine.search("selectivity", &common_req, None).unwrap();
        assert_eq!(common_resp.strategy.mode, "vec0_knn_hnsw_filtered");
        assert!(common_resp.strategy.approximate);
        assert_eq!(common_resp.hits.hits.len(), 3);

        // Dictionary-encoded terms + range + stats aggregations over all 400 docs.
        let agg_req = SearchRequest::parse_json(
            r#"{
                "query": { "range": { "price": { "gte": 10, "lt": 30 } } },
                "aggs": {
                    "tiers": { "terms": { "field": "tier", "size": 5 } },
                    "prices": { "stats": { "field": "price" } },
                    "buckets": { "range": { "field": "price", "ranges": [ { "to": 20 }, { "from": 20 } ] } }
                },
                "size": 0
            }"#,
        )
        .unwrap();
        let agg_resp = engine.search("selectivity", &agg_req, None).unwrap();
        assert_eq!(agg_resp.hits.total.value, 80); // 20 prices * 4 cycles
        match &agg_resp.aggregations["prices"] {
            AggResult::Stats { count, min, max, .. } => {
                assert_eq!(*count, 80);
                assert_eq!(*min, Some(10.0));
                assert_eq!(*max, Some(29.0));
            }
            _ => panic!("expected stats"),
        }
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

        let sp_req = SearchRequest::parse_json(
            r#"{"query":{"sparse_vector":{"field":"splade","tokens":{"10":1.0,"42":2.0},"k":2}}}"#,
        )
        .unwrap();
        let sp_resp = engine.search("hybrid3", &sp_req, None).unwrap();
        assert_eq!(sp_resp.strategy.mode, "sparse_inverted_dot");
        assert!(!sp_resp.strategy.approximate);
        assert_eq!(sp_resp.hits.hits[0].id, "s1");
        assert!((sp_resp.hits.hits[0].score.unwrap() - 8.0).abs() < 1e-5);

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

        engine.undo("hybrid3", "sp-1", false).unwrap();
        let after = engine.search("hybrid3", &sp_req, None).unwrap();
        assert_eq!(after.hits.total.value, 0);
    }

    #[test]
    fn pluggable_embedder_neural_auto_embed_space_guard_and_subprocess_reranker() {
        let dir = tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();
        engine.register_embedder("toy-v1", Arc::new(ToyEmbedder));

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

        let bad_model = SearchRequest::parse_json(
            r#"{"query":{"neural":{"field":"emb","query_text":"sqlite","k":2,"model_id":"other-model"}}}"#,
        )
        .unwrap();
        assert_eq!(
            engine
                .search("semantic", &bad_model, None)
                .unwrap_err()
                .http_status(),
            409
        );
        let bad_rev = SearchRequest::parse_json(
            r#"{"query":{"neural":{"field":"emb","query_text":"sqlite","k":2,"model_rev":"old-rev"}}}"#,
        )
        .unwrap();
        assert_eq!(
            engine
                .search("semantic", &bad_rev, None)
                .unwrap_err()
                .http_status(),
            409
        );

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

    #[test]
    fn tiered_hot_cold_optimize_update_delete_reopen_and_orphan_recovery() {
        let dir = tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();

        let mapping = CreateIndexRequest::parse_json(
            r#"{
                "settings": { "storage": "tiered" },
                "mappings": {
                    "properties": {
                        "title": { "type": "text" },
                        "category": { "type": "keyword" },
                        "price": { "type": "double" },
                        "emb": { "type": "knn_vector", "dimension": 4, "index_kind": "hnsw", "space_type": "l2" }
                    }
                }
            }"#,
        )
        .unwrap();
        engine.create_index("archive", &mapping).unwrap();

        // Ingest 20 initial hot docs.
        let mut ndjson = String::new();
        for i in 0..20usize {
            let cat = if i % 2 == 0 { "books" } else { "essays" };
            let angle = (i as f32) * 0.15;
            let v = [angle.cos(), angle.sin(), 0.0, (i as f32) * 0.01];
            ndjson.push_str(&format!("{{\"index\":{{\"_id\":\"c{i}\"}}}}\n"));
            ndjson.push_str(&format!(
                "{{\"title\":\"archive entry {i} sqlite\",\"category\":\"{cat}\",\"price\":{}.0,\"emb\":[{},{},{},{}]}}\n",
                10 + i * 5,
                v[0],
                v[1],
                v[2],
                v[3]
            ));
        }
        let ops = parse_bulk_ndjson(&ndjson, Some("archive")).unwrap();
        engine.bulk("archive", &ops, None, false).unwrap();

        // Dry-run optimize reports 20 hot docs without moving anything.
        let plan = engine.optimize("archive", true).unwrap();
        assert!(plan.dry_run);
        assert_eq!(plan.sealed_docs, 20);
        assert_eq!(plan.total_cold_segments, 0);
        assert_eq!(plan.remaining_hot_docs, 20);

        // Execute optimize: seals all 20 docs into 1 cold segment and clears hot _vec.
        let opt = engine.optimize("archive", false).unwrap();
        assert!(!opt.dry_run);
        assert_eq!(opt.sealed_docs, 20);
        assert_eq!(opt.new_segments, 1);
        assert_eq!(opt.total_cold_segments, 1);
        assert_eq!(opt.total_cold_docs, 20);
        assert_eq!(opt.remaining_hot_docs, 0);

        // Ingest 10 fresh hot docs + update cold doc c0 + delete cold doc c1.
        let mut delta = String::new();
        for i in 0..10usize {
            delta.push_str(&format!("{{\"index\":{{\"_id\":\"h{i}\"}}}}\n"));
            delta.push_str(&format!(
                "{{\"title\":\"fresh hot note {i} sqlite\",\"category\":\"notes\",\"price\":{}.0,\"emb\":[0.0,0.0,1.0,{}]}}\n",
                200 + i,
                (i as f32) * 0.02
            ));
        }
        // Update cold doc c0 to point strongly to [0, 1, 0, 0] instead of [1, 0, 0, 0].
        delta.push_str("{\"index\":{\"_id\":\"c0\"}}\n");
        delta.push_str("{\"title\":\"updated cold entry sqlite\",\"category\":\"books\",\"price\":999.0,\"emb\":[0.0,1.0,0.0,0.0]}\n");
        // Delete cold doc c1.
        delta.push_str("{\"delete\":{\"_id\":\"c1\"}}\n");
        let delta_ops = parse_bulk_ndjson(&delta, Some("archive")).unwrap();
        engine.bulk("archive", &delta_ops, None, false).unwrap();

        // 1. Hot+Cold KNN near [1, 0, 0, 0]: c0 moved away, c1 deleted -> c2 (cold) should lead.
        let knn_cold = SearchRequest::parse_json(
            r#"{"size": 5, "query": {"knn": {"field": "emb", "vector": [1.0, 0.0, 0.0, 0.0], "k": 5}}}"#,
        )
        .unwrap();
        let resp_cold = engine.search("archive", &knn_cold, None).unwrap();
        assert!(!resp_cold.hits.hits.is_empty());
        assert_eq!(resp_cold.hits.hits[0].id, "c2");
        assert!(resp_cold.hits.hits.iter().all(|h| h.id != "c1"));

        // 2. Updated cold doc c0 now matches [0, 1, 0, 0] from hot tier with its new source.
        let knn_updated = SearchRequest::parse_json(
            r#"{"size": 3, "query": {"knn": {"field": "emb", "vector": [0.0, 1.0, 0.0, 0.0], "k": 3}}}"#,
        )
        .unwrap();
        let resp_upd = engine.search("archive", &knn_updated, None).unwrap();
        assert_eq!(resp_upd.hits.hits[0].id, "c0");
        assert_eq!(
            resp_upd.hits.hits[0].source.as_ref().unwrap()["price"],
            json!(999.0)
        );

        // 3. Hot-only target [0, 0, 1, 0] returns h0 first.
        let knn_hot = SearchRequest::parse_json(
            r#"{"size": 3, "query": {"knn": {"field": "emb", "vector": [0.0, 0.0, 1.0, 0.0], "k": 3}}}"#,
        )
        .unwrap();
        let resp_hot = engine.search("archive", &knn_hot, None).unwrap();
        assert_eq!(resp_hot.hits.hits[0].id, "h0");

        // 4. Filtered KNN + hybrid + aggs across Hot + Cold.
        let hybrid_filtered = SearchRequest::parse_json(
            r#"{
                "size": 5,
                "query": {
                    "bool": {
                        "must": [{
                            "hybrid": {
                                "queries": [
                                    { "match": { "title": "sqlite" } },
                                    { "knn": { "field": "emb", "vector": [1.0, 0.0, 0.0, 0.0], "k": 5 } }
                                ]
                            }
                        }],
                        "filter": [{ "term": { "category": "books" } }]
                    }
                },
                "aggs": {
                    "cats": { "terms": { "field": "category" } },
                    "prices": { "stats": { "field": "price" } }
                }
            }"#,
        )
        .unwrap();
        let resp_hf = engine.search("archive", &hybrid_filtered, None).unwrap();
        assert!(!resp_hf.hits.hits.is_empty());
        assert!(
            resp_hf
                .hits
                .hits
                .iter()
                .all(|h| h.source.as_ref().unwrap()["category"] == "books")
        );
        assert!(resp_hf.aggregations.contains_key("cats"));
        assert!(resp_hf.aggregations.contains_key("prices"));

        // Re-seal the updated vector alongside the ten new documents.
        assert_eq!(engine.optimize("archive", false).unwrap().sealed_docs, 11);

        // 5. Simulate an uncommitted crash-orphan cold segment file and reopen Engine.
        let orphan_path = dir.path().join("archive.db.cold").join("seg-00000099.vseg");
        std::fs::write(&orphan_path, b"CORRUPT_ORPHAN_CRASH_BYTES").unwrap();
        drop(engine);

        let reopened = Engine::open(dir.path()).unwrap();
        let resealed = reopened.search("archive", &knn_updated, None).unwrap();
        assert_eq!(resealed.hits.hits[0].id, "c0");
        assert_eq!(resealed.hits.hits[0].score, Some(1.0));
        let resp_after = reopened.search("archive", &knn_cold, None).unwrap();
        assert_eq!(resp_after.hits.hits[0].id, "c2");
        assert!(resp_after.hits.hits.iter().all(|h| h.id != "c1"));
        // Verify 29 live docs total (20 initial - 1 deleted + 10 hot).
        let idx_info = reopened
            .list_indices()
            .unwrap()
            .into_iter()
            .find(|i| i.index == "archive")
            .unwrap();
        assert_eq!(idx_info.docs_count, 29);
    }

    #[test]
    fn public_snapshot_excludes_private_fields_history_and_matches_native_queries() {
        let dir = tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();

        let mapping = CreateIndexRequest::parse_json(
            r#"{
                "settings": { "versioned": true },
                "mappings": {
                    "properties": {
                        "kind": { "type": "keyword" },
                        "title": { "type": "text" },
                        "url": { "type": "keyword" },
                        "passage": { "type": "text" },
                        "private_notes": { "type": "text" },
                        "emb": { "type": "knn_vector", "dimension": 4, "space_type": "cosine", "index_kind": "flat" }
                    }
                }
            }"#,
        )
        .unwrap();
        engine.create_index("pubsite", &mapping).unwrap();

        let ndjson = concat!(
            "{\"index\":{\"_id\":\"doc-run\"}}\n",
            "{\"kind\":\"essays\",\"title\":\"Running Locally\",\"url\":\"/essays/run\",\"passage\":\"running distributed queries\",\"private_notes\":\"PRIVATE_SECRET_1\",\"emb\":[1.0,0.0,0.0,0.0]}\n",
            "{\"index\":{\"_id\":\"doc-tie-b\"}}\n",
            "{\"kind\":\"books\",\"title\":\"Tie B\",\"url\":\"/books/tie-b\",\"passage\":\"exact tie\",\"private_notes\":\"PRIVATE_SECRET_2\",\"emb\":[0.0,1.0,0.0,0.0]}\n",
            "{\"index\":{\"_id\":\"doc-tie-a\"}}\n",
            "{\"kind\":\"books\",\"title\":\"Tie A\",\"url\":\"/books/tie-a\",\"passage\":\"exact tie\",\"private_notes\":\"PRIVATE_SECRET_3\",\"emb\":[0.0,1.0,0.0,0.0]}\n",
            "{\"index\":{\"_id\":\"doc-del\"}}\n",
            "{\"kind\":\"bookmarks\",\"title\":\"Deleted\",\"url\":\"/del\",\"passage\":\"DELETED_CONTENT\",\"private_notes\":\"PRIVATE_DEL\",\"emb\":[1.0,0.0,0.0,0.0]}\n"
        );
        let ops = parse_bulk_ndjson(ndjson, Some("pubsite")).unwrap();
        engine.bulk("pubsite", &ops, Some("hist-req-secret"), false).unwrap();
        let del = parse_bulk_ndjson("{\"delete\":{\"_id\":\"doc-del\"}}\n", Some("pubsite")).unwrap();
        engine.bulk("pubsite", &del, Some("hist-del-secret"), false).unwrap();

        // Empty public_fields allowlist must fail fast.
        assert!(
            engine
                .export_public_snapshot(
                    "pubsite",
                    &PublicSnapshotOptions {
                        public_fields: vec![],
                        vector_field: None,
                        include_vectors: true,
                    }
                )
                .is_err()
        );

        let snap = engine
            .export_public_snapshot(
                "pubsite",
                &PublicSnapshotOptions {
                    public_fields: vec!["kind".into(), "title".into(), "url".into(), "passage".into()],
                    vector_field: Some("emb".into()),
                    include_vectors: true,
                },
            )
            .unwrap();
        let bytes = snap.to_bytes().unwrap();
        let raw_str = String::from_utf8_lossy(&bytes);
        for forbidden in [
            "PRIVATE_SECRET_1",
            "PRIVATE_SECRET_2",
            "PRIVATE_SECRET_3",
            "PRIVATE_DEL",
            "DELETED_CONTENT",
            "hist-req-secret",
            "hist-del-secret",
            "private_notes",
        ] {
            assert!(!raw_str.contains(forbidden), "leaked '{forbidden}' into public snapshot");
        }

        let mut reader = vecsearch_query::SnapshotReader::from_bytes(&bytes).unwrap();
        assert_eq!(reader.doc_count(), 3);
        assert!(!reader.lexicon_built());

        // Fuzzy `runing` parity + lazy lexicon build flag.
        let dsl_fuzzy = SearchRequest::parse_json(
            r#"{"size":5,"query":{"match":{"passage":{"query":"runing","fuzziness":"AUTO"}}}}"#,
        )
        .unwrap();
        let native_f = engine.search("pubsite", &dsl_fuzzy, None).unwrap();
        let snap_f = reader.search_dsl(&dsl_fuzzy).unwrap();
        assert!(reader.lexicon_built());
        assert_eq!(
            native_f.hits.hits.iter().map(|h| &h.id).collect::<Vec<_>>(),
            snap_f.hits.hits.iter().map(|h| &h.id).collect::<Vec<_>>()
        );
        assert_eq!(snap_f.hits.hits[0].id, "doc-run");

        // Vector-only cosine cutoff + deterministic tie-breaking (`doc-tie-a` before `doc-tie-b`).
        let dsl_tie = SearchRequest::parse_json(
            r#"{"size":5,"query":{"knn":{"field":"emb","vector":[0.0,1.0,0.0,0.0],"k":5,"min_similarity":0.95}}}"#,
        )
        .unwrap();
        let native_t = engine.search("pubsite", &dsl_tie, None).unwrap();
        let snap_t = reader.search_dsl(&dsl_tie).unwrap();
        assert_eq!(
            native_t.hits.hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            vec!["doc-tie-a", "doc-tie-b"]
        );
        assert_eq!(
            snap_t.hits.hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            vec!["doc-tie-a", "doc-tie-b"]
        );
    }
}
