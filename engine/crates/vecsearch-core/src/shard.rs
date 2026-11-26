use crate::transport::ShardTransport;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::session::{ConflictAction, Session, invert_strm};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params, types::Value as SqlValue};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};
use vecsearch_dsl::{
    AggBucket, AggResult, AggSpec, BulkAction, BulkItemResult, BulkOp, BulkResponse,
    CreateIndexRequest, DslError, FieldKind, FieldMapping, Fuzziness, Hit, HitsMeta, IndexInfo,
    IndexSettings, KnnQuery, Mappings, Query, RangeBound, SearchRequest, SearchResponse,
    ShardStats, SortOrder, SourceFilter, StrategyMeta, TotalHits, VectorIndexKind, VectorMetric,
};

const SCHEMA_VERSION: i64 = 1;

pub struct UndoPlan {
    pub affected_ids: Vec<String>,
    pub revision: Option<i64>,
}

struct ShardSchema {
    settings: IndexSettings,
    mappings: Mappings,
    text_fields: Vec<String>,
    vector_fields: Vec<(String, usize, VectorMetric, VectorIndexKind)>,
}

impl ShardSchema {
    fn from_parts(settings: IndexSettings, mappings: Mappings) -> Self {
        let mut text_fields = Vec::new();
        let mut vector_fields = Vec::new();
        for (name, field) in &mappings.properties {
            match field.kind {
                FieldKind::Text => text_fields.push(name.clone()),
                FieldKind::KnnVector => {
                    let dim = field.dimension.unwrap_or(0);
                    let metric = field.space_type.unwrap_or(VectorMetric::L2);
                    let idx_kind = field.index_kind.unwrap_or(VectorIndexKind::Flat);
                    vector_fields.push((name.clone(), dim, metric, idx_kind));
                }
                _ => {}
            }
        }
        Self {
            settings,
            mappings,
            text_fields,
            vector_fields,
        }
    }
}

pub struct LocalShard {
    index: String,
    #[allow(dead_code)]
    path: PathBuf,
    schema: ShardSchema,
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

impl LocalShard {
    pub fn create(index: &str, path: &Path, req: &CreateIndexRequest) -> Result<Self, DslError> {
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

        let schema = ShardSchema::from_parts(req.settings.clone(), req.mappings.clone());
        {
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

            let settings_json = serde_json::to_string(&schema.settings).expect("serialize settings");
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

            if !schema.vector_fields.is_empty() {
                let cols = schema
                    .vector_fields
                    .iter()
                    .map(|(f, dim, metric, _)| {
                        format!(
                            "{f} float[{dim}] distance_metric={}",
                            metric.vec0_metric_name()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                tx.execute_batch(&format!("CREATE VIRTUAL TABLE _vec USING vec0({cols});"))
                    .map_err(map_sqlite_err)?;
            }

            tx.commit().map_err(map_sqlite_err)?;
        }

        let reader = open_read_only(path)?;
        Ok(Self {
            index: index.to_string(),
            path: path.to_path_buf(),
            schema,
            writer: Mutex::new(conn),
            reader: Mutex::new(reader),
            vocab_cache: Mutex::new((-1, Vec::new())),
        })
    }

    pub fn open(index: &str, path: &Path) -> Result<Self, DslError> {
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
        let reader = open_read_only(path)?;
        Ok(Self {
            index: index.to_string(),
            path: path.to_path_buf(),
            schema,
            writer: Mutex::new(conn),
            reader: Mutex::new(reader),
            vocab_cache: Mutex::new((-1, Vec::new())),
        })
    }

    fn validate_doc(&self, source: &Value) -> Result<Vec<(String, Vec<u8>)>, DslError> {
        let obj = source.as_object().ok_or_else(|| {
            DslError::invalid(
                "document source must be a JSON object",
                "pass a JSON object matching the index mapping",
            )
        })?;
        let mut vectors = Vec::new();
        for (field, mapping) in &self.schema.mappings.properties {
            let Some(val) = obj.get(field) else {
                continue;
            };
            if val.is_null() {
                continue;
            }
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
                FieldKind::KnnVector => {
                    let dim = mapping.dimension.unwrap_or(0);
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
                    vectors.push((field.clone(), bytes));
                }
                FieldKind::SparseVector => {
                    if !val.is_object() {
                        return Err(DslError::invalid(
                            format!("sparse_vector '{field}' expects token->weight object"),
                            "supply {\"token\": weight, ...}",
                        ));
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

        if !self.schema.vector_fields.is_empty() {
            tx.execute("DELETE FROM _vec WHERE rowid=?1", [rowid])
                .map_err(map_sqlite_err)?;
            if live_source.is_some() {
                let mut vec_blobs: Vec<(String, Vec<u8>)> = Vec::new();
                for (field, dim, _, _) in &self.schema.vector_fields {
                    let stored: Option<Vec<u8>> = tx
                        .query_row(
                            "SELECT vector FROM _source_vectors WHERE rowid=?1 AND field=?2",
                            params![rowid, field],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(map_sqlite_err)?;
                    if let Some(b) = stored {
                        if b.len() != dim * 4 {
                            return Err(DslError::Storage {
                                reason: format!("stored vector '{field}' has wrong byte length"),
                            });
                        }
                        vec_blobs.push((field.clone(), b));
                    }
                }
                // Insert into _vec only when all mapped vector columns have payloads.
                if vec_blobs.len() == self.schema.vector_fields.len() {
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

        // Reject if any newer request touched any of these rowids.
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
            .query_row("SELECT CAST(value AS INTEGER) FROM _meta WHERE key='sequence'", [], |r| {
                r.get(0)
            })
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

                // Add should boosts when must/filter were already present.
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
                        *fused.entry(rid).or_insert(0.0) += weight / (h.rrf_k + (rank as f64 + 1.0));
                    }
                }
                let mut out: Vec<(i64, f64)> = fused.into_iter().collect();
                out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                Ok((out, "hybrid_rrf".to_string(), approx, total_eval))
            }
        }
    }

    fn eval_knn(
        &self,
        conn: &Connection,
        knn: &KnnQuery,
        outer_filter: Option<&HashSet<i64>>,
    ) -> Result<(Vec<(i64, f64)>, String, bool, u64), DslError> {
        let Some((_, dim, _, idx_kind)) = self
            .schema
            .vector_fields
            .iter()
            .find(|(f, _, _, _)| f == &knn.field)
        else {
            return Err(DslError::invalid(
                format!("field '{}' is not mapped as knn_vector", knn.field),
                "declare the field as type \"knn_vector\" with dimension in PUT /{index}",
            ));
        };
        if knn.vector.len() != *dim {
            return Err(DslError::SpaceMismatch {
                reason: format!(
                    "knn query vector for '{}' has {} dims, expected {dim}",
                    knn.field,
                    knn.vector.len()
                ),
                hint: format!("supply a {dim}-dim query vector"),
            });
        }
        if let Some(ref expected_model) = knn.model_id {
            let mapped_model = self
                .schema
                .mappings
                .properties
                .get(&knn.field)
                .and_then(|m| m.model_id.as_deref());
            if mapped_model != Some(expected_model.as_str()) {
                return Err(DslError::SpaceMismatch {
                    reason: format!(
                        "query model_id '{expected_model}' does not match field '{}' model {:?}",
                        knn.field, mapped_model
                    ),
                    hint: "use the embedding model registered for this vector space".into(),
                });
            }
        }

        let mut combined_filter = outer_filter.cloned();
        if let Some(inner_f) = &knn.filter {
            let (rows, _, _, _) = self.eval_query(conn, inner_f, combined_filter.as_ref(), 100_000)?;
            let set: HashSet<i64> = rows.into_iter().map(|(r, _)| r).collect();
            combined_filter = Some(match combined_filter {
                Some(prev) => prev.intersection(&set).copied().collect(),
                None => set,
            });
        }

        let qbytes: Vec<u8> = knn.vector.iter().flat_map(|v| v.to_le_bytes()).collect();
        let rows: Vec<(i64, f64)> = if let Some(allowed) = combined_filter {
            if allowed.is_empty() {
                return Ok((Vec::new(), "vec0_knn_flat".to_string(), false, 0));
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

        // Convert non-negative distance to higher-is-better ES/OS _score: 1 / (1 + d).
        let scored: Vec<(i64, f64)> = rows
            .into_iter()
            .map(|(rid, d)| (rid, 1.0 / (1.0 + d.max(0.0))))
            .collect();
        let eval = scored.len() as u64;
        let approx = !matches!(idx_kind, VectorIndexKind::Flat);
        Ok((scored, format!("vec0_knn_{:?}", idx_kind).to_lowercase(), approx, eval))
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
        // Validate payloads and pack vectors outside the write lock.
        let mut prepared = Vec::with_capacity(ops.len());
        for op in ops {
            let vectors = match op.action {
                BulkAction::Index | BulkAction::Create => {
                    let src = op.source.as_ref().ok_or_else(|| {
                        DslError::invalid("missing document source", "provide a JSON object")
                    })?;
                    self.validate_doc(src)?
                }
                BulkAction::Delete => Vec::new(),
            };
            prepared.push((op, vectors));
        }

        let mut conn = self.writer.lock().expect("writer lock");
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite_err)?;

        // Idempotency replay when versioned=true and request_id already committed.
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
                        for (field, bytes) in vectors {
                            let model_id = self
                                .schema
                                .mappings
                                .properties
                                .get(&field)
                                .and_then(|m| m.model_id.as_deref());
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
                        for (field, bytes) in vectors {
                            let model_id = self
                                .schema
                                .mappings
                                .properties
                                .get(&field)
                                .and_then(|m| m.model_id.as_deref());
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
                params![req_id, next_rev, receipt_json, capture_bytes.unwrap_or_default()],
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
        let conn = self.reader.lock().expect("reader lock");

        if let Some(ref flag) = cancelled {
            if flag.load(Ordering::SeqCst) {
                return Err(DslError::Cancelled);
            }
            let flag_clone = flag.clone();
            conn.progress_handler(128, Some(move || flag_clone.load(Ordering::SeqCst)))
                .map_err(map_sqlite_err)?;
        }

        let exec_result = (|| -> Result<SearchResponse, DslError> {
            let tx = conn.unchecked_transaction().map_err(map_sqlite_err)?;

            let effective_query = match (&req.query, &req.knn) {
                (Some(q), Some(k)) => Query::Hybrid(vecsearch_dsl::HybridQuery {
                    queries: vec![q.clone(), Query::Knn(k.clone())],
                    rrf_k: 60.0,
                    weights: None,
                }),
                (Some(q), None) => q.clone(),
                (None, Some(k)) => Query::Knn(k.clone()),
                (None, None) => Query::MatchAll(vecsearch_dsl::query::MatchAllQuery {}),
            };

            let cap = (req.from + req.size).max(100);
            let (mut scored, mode, approximate, candidates_evaluated) =
                self.eval_query(&tx, &effective_query, None, cap)?;

            let total_matches = scored.len() as u64;
            let matched_rowids: Vec<i64> = scored.iter().map(|(r, _)| *r).collect();
            let aggregations = self.compute_aggs(&tx, &req.aggs, &matched_rowids)?;

            if !req.sort.is_empty() {
                let mut sort_vals: HashMap<i64, Vec<Option<Value>>> =
                    HashMap::with_capacity(scored.len());
                for &(rid, _) in &scored {
                    let json_text: String = tx
                        .query_row("SELECT json(_source) FROM _docs WHERE rowid=?1", [rid], |r| {
                            r.get(0)
                        })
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

            let max_score = scored.iter().map(|(_, s)| *s).reduce(f64::max);
            let page = scored
                .into_iter()
                .skip(req.from)
                .take(req.size)
                .collect::<Vec<_>>();

            let mut hits = Vec::with_capacity(page.len());
            let mut stmt = tx
                .prepare("SELECT doc_id, json(_source) FROM _docs WHERE rowid=?1")
                .map_err(map_sqlite_err)?;
            for (rid, score) in page {
                let (doc_id, json_text): (String, String) = stmt
                    .query_row([rid], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(map_sqlite_err)?;
                let source = match &req.source {
                    Some(SourceFilter::Enabled(false)) => None,
                    Some(SourceFilter::Fields(fields)) => {
                        let parsed: Value = serde_json::from_str(&json_text).unwrap_or(Value::Null);
                        let mut filtered = Map::new();
                        if let Some(obj) = parsed.as_object() {
                            for f in fields {
                                if let Some(v) = obj.get(f) {
                                    filtered.insert(f.clone(), v.clone());
                                }
                            }
                        }
                        Some(Value::Object(filtered))
                    }
                    _ => Some(serde_json::from_str(&json_text).unwrap_or(Value::Null)),
                };
                hits.push(Hit {
                    index: self.index.clone(),
                    id: doc_id,
                    score: Some(score),
                    source,
                });
            }
            drop(stmt);
            tx.rollback().map_err(map_sqlite_err)?;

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
                    hits,
                },
                aggregations,
                strategy: StrategyMeta {
                    mode,
                    approximate,
                    candidates_evaluated,
                },
            })
        })();

        if cancelled.is_some() {
            let _ = conn.progress_handler(0, None::<fn() -> bool>);
        }
        exec_result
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

/// Bounded Levenshtein edit distance with early exit when distance > max_dist.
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

// Keep unused std::io::Write import clean if needed later.
#[allow(dead_code)]
fn _assert_write<W: Write>(_w: &mut W) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use tempfile::tempdir;
    use vecsearch_dsl::{OutputFormat, RenderOptions, parse_bulk_ndjson, render_search};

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

        // Dry run does not persist.
        let dry = engine.bulk("products", &ops, Some("req-1"), true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(engine.list_indices().unwrap()[0].docs_count, 0);

        // Real write commits atomically with idempotency receipt.
        let res = engine.bulk("products", &ops, Some("req-1"), false).unwrap();
        assert!(!res.errors);
        assert_eq!(res.revision, Some(1));
        assert_eq!(engine.list_indices().unwrap()[0].docs_count, 3);

        // Replaying same request_id returns cached receipt without advancing revision.
        let replay = engine.bulk("products", &ops, Some("req-1"), false).unwrap();
        assert_eq!(replay.revision, Some(1));

        // Hybrid RRF + typo-tolerant match ("runing" -> "running") + terms & stats aggs.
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

        // Verify TOON/AXI output contains compact tabular header & next hint.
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

        // Verify selective Session undo reverts canonical + derived FTS/vec0 indexes atomically.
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
}
