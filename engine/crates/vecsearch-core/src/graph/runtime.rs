//! One request owns its control, work allowance and private SQLite hooks.
//! A progress tick is an approximate VM instruction, not a time or RSS bound.
use super::{
    Control, Graph, invalid,
    read::{GraphRead, KeyKind, Scope},
    sql,
};
use crate::Engine;
use rusqlite::{
    Connection, OpenFlags, Transaction,
    hooks::{AuthAction, AuthContext, Authorization},
};
use serde::Serialize;
use serde_json::Value;
use std::{
    io::{self, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use vecsearch_dsl::DslError;

pub const MAX_WORK: u64 = 1_000_000_000;
pub const MAX_BYTES: usize = 65_536;
const EXHAUSTED: u64 = u64::MAX;

/// Host-provided evidence and the canonical records it describes, pinned
/// to exactly the same document revision as the private read.
#[derive(Serialize)]
pub struct Records<'a> {
    pub nodes: &'a [i64],
    pub edges: &'a [[i64; 3]],
    pub evidence: Option<&'a Value>,
}

#[derive(Clone)]
pub struct Meter {
    control: Arc<Control>,
    left: Arc<AtomicU64>,
    pub(super) restarted: Arc<AtomicBool>,
    bytes: usize,
}

impl Meter {
    pub fn new(control: Arc<Control>, work: u64, bytes: usize) -> Result<Self, DslError> {
        if !(1..=MAX_WORK).contains(&work) || !(1..=MAX_BYTES).contains(&bytes) {
            return Err(DslError::GraphLimit("invalid_allowance"));
        }
        Ok(Self {
            control,
            left: Arc::new(AtomicU64::new(work)),
            restarted: Arc::default(),
            bytes,
        })
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn remaining(&self) -> u64 {
        match self.left.load(Ordering::Relaxed) {
            EXHAUSTED => 0,
            n => n,
        }
    }

    pub fn check(&self) -> Result<(), DslError> {
        self.control.check()?;
        if self.left.load(Ordering::Relaxed) == EXHAUSTED {
            return Err(DslError::GraphLimit("work_limit"));
        }
        Ok(())
    }

    /// Reserve before expanding. A failed reservation poisons the entire request.
    pub fn charge(&self, units: u64) -> Result<(), DslError> {
        self.control.check()?;
        self.left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n != EXHAUSTED).then(|| n.checked_sub(units).unwrap_or(EXHAUSTED))
            })
            .ok();
        self.check()
    }

    /// Charge escaped JSON bytes and the terminating LF before copying them.
    pub fn frame(&self, value: &impl Serialize) -> Result<Vec<u8>, DslError> {
        let mut out = Frame {
            meter: self,
            data: Vec::new(),
        };
        if serde_json::to_writer(&mut out, value).is_err() || out.write_all(b"\n").is_err() {
            self.check()?;
            return Err(DslError::GraphLimit("output_limit"));
        }
        self.check()?;
        Ok(out.data)
    }

    fn run<T>(
        &self,
        db: &Connection,
        f: impl FnOnce() -> Result<T, DslError>,
    ) -> Result<T, DslError> {
        self.check()?;
        {
            let mut active = self.control.handle.lock().unwrap();
            if active.is_some() {
                return Err(invalid("graph control already in use"));
            }
            *active = Some(db.get_interrupt_handle());
        }
        let guard = Hooks {
            db,
            control: &self.control,
        };
        let clean = db.is_autocommit();
        let meter = self.clone();
        db.progress_handler(1, Some(move || meter.charge(1).is_err()))
            .map_err(sql)?;
        self.check()?;
        let outcome = f();
        drop(guard);
        // A cancelled progress hook also interrupts Transaction::drop's ROLLBACK.
        if clean && !db.is_autocommit() {
            db.execute_batch("ROLLBACK").map_err(sql)?;
        }
        self.check()?;
        outcome
    }

    /// The path is selected by the host. Never install hooks on an application connection.
    pub fn read_file<T>(
        &self,
        path: impl AsRef<Path>,
        read: impl FnOnce(&mut Transaction<'_>) -> Result<T, DslError>,
    ) -> Result<T, DslError> {
        self.check()?;
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(sql)?;
        crate::shard::register_sqlite_vec(&db)?;
        db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF")
            .map_err(sql)?;
        let mut tx = db.unchecked_transaction().map_err(sql)?;
        let result = self.run(&db, || {
            db.authorizer(Some(read_only)).map_err(sql)?;
            read(&mut tx)
        });
        if !tx.is_autocommit() {
            tx.rollback().map_err(sql)?;
        }
        result
    }

    /// Discover only the imported graph's scope and read limits.
    pub fn describe(&self, engine: &Engine, index: &str) -> Result<Value, DslError> {
        self.charge(1)?;
        let (graph, revision) = Graph::load(engine, index).map_err(stored)?;
        graph.check_size()?;
        self.charge((graph.nodes.len() + graph.edges.len()) as u64)?;
        Ok(
            serde_json::json!({"graph":index,"generation":revision,"node_type":graph.node_type,
            "edge_type":graph.edge_type,"keys":"integer","time":null,
            "limits":{"bytes":MAX_BYTES,"work":MAX_WORK,"request_bytes":super::REQUEST_BYTES}}),
        )
    }

    /// Pin a host document once. Meter admission, private materialization and reads together.
    pub fn document<T>(
        &self,
        engine: &Engine,
        scope: Scope<'_>,
        read: impl FnOnce(&GraphRead<'_>) -> Result<T, DslError>,
    ) -> Result<T, DslError> {
        self.document_records(engine, scope, |graph, _| read(graph))
    }

    pub fn document_records<T>(
        &self,
        engine: &Engine,
        scope: Scope<'_>,
        read: impl FnOnce(&GraphRead<'_>, Records<'_>) -> Result<T, DslError>,
    ) -> Result<T, DslError> {
        self.charge(1)?;
        let (graph, revision) = Graph::load(engine, scope.graph).map_err(stored)?;
        graph.check_size()?;
        self.charge((graph.nodes.len() + graph.edges.len()) as u64)?;
        if graph.node_type != scope.node_type
            || graph.edge_type != scope.edge_type
            || scope.keys != KeyKind::Integer
        {
            return Err(DslError::unsupported(
                "scope",
                "graph scope denied",
                "use the approved scope",
            ));
        }
        if revision.as_i64() != Some(scope.generation) {
            return Err(DslError::Conflict {
                reason: "stale graph generation".into(),
                hint: "refresh generation".into(),
            });
        }
        let db = Connection::open_in_memory().map_err(sql)?;
        crate::shard::register_sqlite_vec(&db)?;
        self.run(&db, || {
            GraphRead::materialize(&db, &graph, revision.as_i64(), scope).map_err(stored)?;
            db.execute_batch("PRAGMA query_only=ON").map_err(sql)?;
            let tx = db.unchecked_transaction().map_err(sql)?;
            read(
                &GraphRead::snapshot(&tx, scope.keys),
                Records {
                    nodes: &graph.nodes,
                    edges: &graph.edges,
                    evidence: graph.evidence.as_ref(),
                },
            )
        })
    }
}

fn read_only(ctx: AuthContext<'_>) -> Authorization {
    use AuthAction::*;
    match ctx.action {
        Select | Read { .. } | Recursive => Authorization::Allow,
        Function {
            function_name:
                "count"
                | "min"
                | "max"
                | "typeof"
                | "group_concat"
                | "json_array"
                | "json_each"
                | "vec_distance_cosine",
        } => Authorization::Allow,
        Pragma {
            pragma_name: "table_list" | "table_xinfo",
            ..
        } => Authorization::Allow,
        // SQLite declares the schema of its pragma virtual tables at first use.
        Update {
            table_name: "sqlite_master",
            ..
        } => Authorization::Allow,
        _ => Authorization::Deny,
    }
}

// The request scope is already checked here. A malformed stored graph is not
// something the caller can correct.
fn stored(error: DslError) -> DslError {
    match error {
        DslError::InvalidInput { reason, .. } => DslError::Storage { reason },
        other => other,
    }
}

struct Hooks<'a> {
    db: &'a Connection,
    control: &'a Control,
}

impl Drop for Hooks<'_> {
    fn drop(&mut self) {
        self.control.handle.lock().unwrap().take();
        let _ = self.db.progress_handler(0, None::<fn() -> bool>);
        let _ = self
            .db
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    }
}

struct Frame<'a> {
    meter: &'a Meter,
    data: Vec<u8>,
}
impl Write for Frame<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.meter.bytes - self.data.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.meter
            .charge(bytes.len() as u64)
            .map_err(io::Error::other)?;
        self.data.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::read::{Key, SCHEMA};

    fn meter(work: u64) -> Meter {
        Meter::new(Arc::default(), work, 4096).unwrap()
    }

    #[test]
    fn private_reads_meter_admission_and_reject_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(
            "INSERT INTO graph_catalog VALUES('g',1,'N','E','integer');
        INSERT INTO graph_nodes(id) VALUES(1),(2);
        INSERT INTO graph_edges(id,src,dst) VALUES(10,1,2)",
        )
        .unwrap();
        drop(db);
        let before = std::fs::read(&path).unwrap();
        let scope = Scope {
            graph: "g",
            generation: 1,
            node_type: "N",
            edge_type: "E",
            keys: KeyKind::Integer,
        };
        let read = |tx: &mut Transaction<'_>| GraphRead::tables(tx, scope)?.reach(&Key::Integer(1));
        assert!(matches!(
            meter(2).read_file(&path, read),
            Err(DslError::GraphLimit("work_limit"))
        ));
        let request = meter(100_000);
        request.read_file(&path,|tx|{
            for stmt in ["DELETE FROM graph_nodes","PRAGMA query_only=OFF","BEGIN","COMMIT","ATTACH ':memory:' AS x","SELECT load_extension('x')"] {
                assert!(tx.execute_batch(stmt).is_err(),"{stmt}");
            }
            let result:i64 = tx.query_row("SELECT value FROM json_each(json_array(1)) WHERE vec_distance_cosine('[1]','[1]') = 0",[], |r|r.get(0)).unwrap();
            assert_eq!(result,1);
            Ok(())
        }).unwrap();
        assert_eq!(
            request.read_file(&path, read).unwrap(),
            [(Key::Integer(1), 0), (Key::Integer(2), 1)]
        );
        assert!(request.remaining() < 100_000);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn queued_active_and_late_cancellation_leave_no_hooks_or_writes() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE t(x)").unwrap();
        let queued = meter(10);
        queued.control.cancel();
        assert!(matches!(
            queued.run::<()>(&db, || panic!()),
            Err(DslError::Cancelled)
        ));
        let active = meter(MAX_WORK);
        let control = active.control.clone();
        let outcome = active.run(&db,|| {
            let tx = db.unchecked_transaction().map_err(sql)?;
            tx.execute("INSERT INTO t VALUES(1)",[]).map_err(sql)?;
            std::thread::scope(|s| {
                s.spawn(|| {
                    while active.remaining() > MAX_WORK-1000 { std::thread::yield_now(); }
                    control.cancel();
                });
                tx.execute_batch("WITH RECURSIVE r(x) AS(SELECT 1 UNION ALL SELECT x+1 FROM r WHERE x<10000000) SELECT sum(x) FROM r").map_err(sql)
            })
        });
        assert!(matches!(outcome, Err(DslError::Cancelled)), "{outcome:?}");
        assert!(control.handle.lock().unwrap().is_none());
        assert!(db.is_autocommit());
        assert_eq!(
            db.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        let done = meter(10_000);
        done.run(&db, || db.authorizer(Some(read_only)).map_err(sql))
            .unwrap();
        done.control.cancel();
        db.execute("INSERT INTO t VALUES(2)", []).unwrap();
        meter(100)
            .run(&db, || db.execute_batch("SELECT * FROM t").map_err(sql))
            .unwrap();
    }
}
