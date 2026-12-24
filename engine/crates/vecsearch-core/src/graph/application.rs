//! Trusted application sessions for a dedicated SQLite graph database.
//! Only host code can supply a database or register CSV bytes. No evaluation
//! transport accepts this session, SQL, extension paths or file capabilities.
mod parse;
mod store;
use super::{
    compiler::{Property, PropertyType, Read},
    read::{GraphRead, KeyKind},
};
use parse::{Anchor, Fields, Statement};
use rusqlite::{Connection, params, types::Value as Sql};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};
use store::{Definition, Type};
use vecsearch_dsl::DslError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("invalid or unsupported graph statement")]
    Invalid,
    #[error("duplicate key or label")]
    Duplicate,
    #[error("value does not match the declared graph type")]
    Cast,
    #[error("invalid transaction state")]
    Transaction,
    #[error("schema changed since preparation")]
    Stale,
    #[error("database busy")]
    Busy,
    #[error("graph statement interrupted")]
    Interrupted,
    #[error("transaction outcome uncertain, reopen and inspect before retrying")]
    Uncertain,
    #[error("application storage failure")]
    Storage,
}

type Result<T> = std::result::Result<T, Error>;
type Rows = Vec<Vec<Value>>;

impl From<DslError> for Error {
    fn from(e: DslError) -> Self {
        match e {
            DslError::Cancelled => Self::Interrupted,
            DslError::Storage { .. } => Self::Storage,
            _ => Self::Invalid,
        }
    }
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        use rusqlite::ffi::*;
        match e.sqlite_error().map(|e| e.extended_code) {
            Some(SQLITE_CONSTRAINT_PRIMARYKEY | SQLITE_CONSTRAINT_UNIQUE) => Self::Duplicate,
            Some(SQLITE_INTERRUPT) => Self::Interrupted,
            Some(code) if matches!(code & 0xff, SQLITE_BUSY | SQLITE_LOCKED) => Self::Busy,
            _ => Self::Storage,
        }
    }
}

pub struct Session {
    db: Connection,
    csv: HashMap<String, Vec<u8>>,
    uncertain: bool,
}

pub struct Prepared {
    schema: String,
    statement: Statement,
}

impl Session {
    /// Use a new file or one owned exclusively by application sessions.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        crate::shard::register_sqlite_vec(&db)?;
        store::initialize(&db)?;
        Ok(Self {
            db,
            csv: HashMap::new(),
            uncertain: false,
        })
    }

    /// COPY resolves only names explicitly registered on this session.
    pub fn register_csv(&mut self, name: &str, bytes: Vec<u8>) -> Result<()> {
        if name.is_empty() || name.contains('\'') || !name.is_ascii() {
            return Err(Error::Invalid);
        }
        self.csv.insert(name.into(), bytes);
        Ok(())
    }

    pub fn interrupt_handle(&self) -> rusqlite::InterruptHandle {
        self.db.get_interrupt_handle()
    }

    /// The current transaction sees pending increments. Other sessions see
    /// them only after commit. Rollback restores the preceding generation.
    pub fn generation(&self) -> Result<i64> {
        self.ready()?;
        Ok(self
            .db
            .query_row("SELECT generation FROM app_meta", [], |r| r.get(0))?)
    }

    fn schema(&self) -> Result<String> {
        Ok(self
            .db
            .query_row("SELECT schema_id FROM app_meta", [], |r| r.get(0))?)
    }

    fn ready(&self) -> Result<()> {
        if self.uncertain {
            Err(Error::Uncertain)
        } else {
            Ok(())
        }
    }

    pub fn prepare(&self, text: &str) -> Result<Prepared> {
        self.ready()?;
        let mut batch = parse::batch(text)?;
        if batch.len() != 1 {
            return Err(Error::Invalid);
        }
        let statement = batch.remove(0);
        if !matches!(
            statement,
            Statement::Read(_)
                | Statement::Create(..)
                | Statement::Link(..)
                | Statement::Set(..)
                | Statement::Delete(..)
                | Statement::Cast(_)
        ) {
            return Err(Error::Invalid);
        }
        Ok(Prepared {
            schema: self.schema()?,
            statement,
        })
    }

    pub fn execute_prepared(&mut self, prepared: &Prepared, params: &Value) -> Result<Vec<Rows>> {
        self.ready()?;
        self.statement(&prepared.statement, params, Some(&prepared.schema))
            .map(|rows| vec![rows])
    }

    /// One result per statement. Syntax or denied effects fail the entire
    /// batch before dispatch. Runtime errors preserve earlier autocommits.
    pub fn execute(&mut self, text: &str, params: &Value) -> Result<Vec<Rows>> {
        self.ready()?;
        let statements = parse::batch(text)?;
        let bindings = params.as_object().ok_or(Error::Invalid)?;
        if statements.len() > 1 && !bindings.is_empty() {
            return Err(Error::Invalid);
        }
        for statement in &statements {
            if let Statement::Copy(_, name) = statement
                && !self.csv.contains_key(name)
            {
                return Err(Error::Invalid);
            }
        }
        statements
            .iter()
            .map(|s| self.statement(s, params, None))
            .collect()
    }

    /// Host-only savepoints nest inside an explicit transaction.
    pub fn savepoint(&mut self) -> Result<()> {
        self.control("SAVEPOINT app")
    }
    pub fn rollback_to(&mut self) -> Result<()> {
        self.control("ROLLBACK TO app")
    }
    pub fn release(&mut self) -> Result<()> {
        self.control("RELEASE app")
    }

    fn control(&self, sql: &str) -> Result<()> {
        self.ready()?;
        if self.db.is_autocommit() {
            return Err(Error::Transaction);
        }
        self.db
            .execute_batch(sql)
            .map_err(|e| match e.sqlite_error_code() {
                Some(rusqlite::ErrorCode::Unknown) => Error::Transaction,
                _ => e.into(),
            })
    }

    fn uncertain(&mut self) -> Error {
        self.uncertain = true;
        Error::Uncertain
    }

    fn abort(&mut self, error: Error) -> Error {
        if !self.db.is_autocommit() && self.db.execute_batch("ROLLBACK").is_err() {
            return self.uncertain();
        }
        error
    }

    fn commit(&mut self) -> Result<()> {
        match self.control("COMMIT") {
            Ok(()) => Ok(()),
            Err(Error::Busy) => Err(Error::Busy),
            Err(Error::Transaction) => Err(Error::Transaction),
            Err(_) => Err(self.uncertain()),
        }
    }

    fn statement(&mut self, s: &Statement, params: &Value, expected: Option<&str>) -> Result<Rows> {
        use Statement::*;
        match s {
            Begin if self.db.is_autocommit() => self.db.execute_batch("BEGIN")?,
            Begin => return Err(self.abort(Error::Transaction)),
            Rollback => self.control("ROLLBACK")?,
            Commit => self.commit()?,
            Checkpoint => {
                if !self.db.is_autocommit() {
                    return Err(Error::Transaction);
                }
                let busy: i64 = self
                    .db
                    .query_row("PRAGMA wal_checkpoint(FULL)", [], |r| r.get(0))?;
                if busy != 0 {
                    return Err(Error::Busy);
                }
            }
            _ => {
                let auto = self.db.is_autocommit();
                if auto {
                    self.db.execute_batch(if matches!(s, Read(_) | Cast(_)) {
                        "BEGIN"
                    } else {
                        "BEGIN IMMEDIATE"
                    })?;
                }
                let result = self
                    .dispatch(s, params, expected)
                    .map_err(|e| self.abort(e))?;
                if auto && let Err(e) = self.commit() {
                    return Err(if e == Error::Busy { self.abort(e) } else { e });
                }
                return Ok(result);
            }
        }
        Ok(vec![])
    }

    fn dispatch(&self, s: &Statement, params: &Value, expected: Option<&str>) -> Result<Rows> {
        use Statement::*;
        if let Some(id) = expected
            && id != self.schema()?
        {
            return Err(Error::Stale);
        }
        if !params.is_object() {
            return Err(Error::Invalid);
        }
        let db = &self.db;
        let changed = match s {
            Read(read) => return store::query(db, read, params),
            Cast(input) => {
                let value = input.get(params)?;
                let n = value
                    .as_i64()
                    .or_else(|| value.as_str()?.parse().ok())
                    .ok_or(Error::Cast)?;
                return Ok(vec![vec![Value::from(n)]]);
            }
            Define(label, def) => {
                def.define(db, label)?;
                db.execute(
                    "UPDATE app_meta SET schema_id=hex(randomblob(16)),generation=generation+1",
                    [],
                )?;
                return Ok(vec![vec![Value::String(format!(
                    "Table {label} has been created."
                ))]]);
            }
            Copy(label, name) => store::copy(db, label, &self.csv[name])?,
            Create(label, fields) => store::create(db, label, fields, params)?,
            Link(a, b, label, fields) => store::link(db, a, b, label, fields, params)?,
            Set(a, field, input) => store::set(db, a, field, input.get(params)?, params)?,
            Delete(a) => store::delete(db, a, params)?,
            _ => return Err(Error::Transaction),
        };
        if changed {
            db.execute("UPDATE app_meta SET generation=generation+1", [])?;
        }
        Ok(vec![])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };
    #[test]
    fn failed_commit_disables_session_without_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph.db");
        let mut app = Session::open(&path).unwrap();
        let hits = Arc::new(AtomicU32::new(0));
        let counter = hits.clone();
        app.db
            .commit_hook(Some(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                true
            }))
            .unwrap();
        let params = serde_json::json!({});
        assert_eq!(
            app.execute("CREATE NODE TABLE N(k INT64 PRIMARY KEY)", &params),
            Err(Error::Uncertain)
        );
        assert_eq!(
            app.execute("BEGIN TRANSACTION", &params),
            Err(Error::Uncertain)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        drop(app);
        assert_eq!(Session::open(&path).unwrap().generation().unwrap(), 0);
    }

    // Plans must follow the anchor's edges, not scan the relationship table.
    #[test]
    fn anchored_reads_do_not_grow_with_the_graph() {
        let empty = serde_json::json!({});
        let steps = |n: i64| {
            let mut app = Session::open(":memory:").unwrap();
            app.execute(
                "CREATE NODE TABLE N(k INT64 PRIMARY KEY); CREATE REL TABLE R(FROM N TO N)",
                &empty,
            )
            .unwrap();
            let (mut nodes, mut edges) = (String::from("k\n"), String::from("FROM,TO\n"));
            for i in 0..n {
                nodes += &format!("{i}\n");
                edges += &format!("{i},{}\n", (i + 1) % n);
            }
            app.register_csv("n", nodes.into()).unwrap();
            app.register_csv("e", edges.into()).unwrap();
            app.execute("COPY N FROM 'n' (header=true, delim=',')", &empty)
                .unwrap();
            app.execute("COPY R FROM 'e' (header=true, delim=',')", &empty)
                .unwrap();
            [
                "MATCH (a:N)-[:R*3]->(b) WHERE a.k=$k RETURN b.k",
                "MATCH (a:N)-[:R*2]->(b) WHERE b.k=$k RETURN a.k",
                "MATCH (a:N) WHERE a.k=$k OPTIONAL MATCH (a)-[:R]->(b) RETURN b.k",
                "MATCH (a:N) WHERE a.k=$k OPTIONAL MATCH (a)<-[:R]-(b) RETURN b.k",
            ]
            .map(|query| {
                let hits = Arc::new(AtomicU32::new(0));
                let counter = hits.clone();
                app.db
                    .progress_handler(
                        1,
                        Some(move || {
                            counter.fetch_add(1, Ordering::Relaxed);
                            false
                        }),
                    )
                    .unwrap();
                let rows = app.execute(query, &serde_json::json!({"k":7})).unwrap();
                assert!(!rows[0].is_empty() && !rows[0][0][0].is_null(), "{query}");
                (query, hits.load(Ordering::Relaxed))
            })
        };
        for ((query, small), (_, large)) in steps(200).into_iter().zip(steps(2000)) {
            assert!(large < small * 2, "{query}: {small} -> {large} steps");
        }
    }
}
