//! Scoped graph reads. Never resolve caller-provided SQL identifiers or
//! join across graph revisions.
pub mod application;
pub mod compiler;
pub mod evidence;
pub mod intent;
pub mod read;
pub mod runtime;
use crate::Engine;
use rusqlite::{Connection, InterruptHandle, ffi, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use vecsearch_dsl::DslError;

pub const REQUEST_BYTES: usize = 65_536;
fn work_default() -> i64 {
    1_000_000_000
}
fn bytes_default() -> i64 {
    65536
}
fn depth_default() -> u8 {
    1
}
fn limit_default() -> usize {
    50
}

#[derive(Default)]
pub struct Control {
    cancelled: AtomicBool,
    handle: Mutex<Option<InterruptHandle>>,
}
impl Control {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.lock().unwrap().as_ref() {
            handle.interrupt();
        }
    }
    fn check(&self) -> Result<(), DslError> {
        if self.cancelled.load(Ordering::SeqCst) {
            Err(DslError::Cancelled)
        } else {
            Ok(())
        }
    }
}

fn invalid(reason: impl ToString) -> DslError {
    DslError::invalid(
        reason.to_string(),
        "check graph scope, IDs and budgets in docs/graph.md",
    )
}

fn sql(error: rusqlite::Error) -> DslError {
    match error.sqlite_error().map(|e| e.extended_code) {
        Some(ffi::SQLITE_INTERRUPT) => DslError::Cancelled,
        Some(ffi::SQLITE_FULL) => DslError::GraphLimit("work_limit"),
        Some(ffi::SQLITE_TOOBIG) => DslError::GraphLimit("memory_limit"),
        _ => DslError::Storage {
            reason: error.to_string(),
        },
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Graph {
    node_type: String,
    edge_type: String,
    nodes: Vec<i64>,
    edges: Vec<[i64; 3]>,
    #[serde(default)]
    evidence: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
enum Request {
    Traverse {
        ids: Vec<i64>,
        #[serde(default = "depth_default")]
        depth: u8,
        #[serde(default = "limit_default")]
        limit: usize,
        #[serde(default = "work_default")]
        work: i64,
        #[serde(default = "bytes_default")]
        bytes: i64,
    },
    Reach {
        version: String,
        node_type: String,
        edge_type: String,
        direction: String,
        anchors: Vec<i64>,
        max_depth: u8,
        limit: usize,
        #[serde(default = "work_default")]
        work: i64,
        #[serde(default = "bytes_default")]
        bytes: i64,
    },
    Witness {
        version: String,
        node_type: String,
        edge_type: String,
        direction: String,
        source: i64,
        target: i64,
        work: i64,
        bytes: i64,
    },
}

struct Plan {
    ids: Vec<i64>,
    breadth: Option<(u8, usize)>,
    work: i64,
    bytes: i64,
}

impl Plan {
    fn check_bounds(&self) -> Result<(), DslError> {
        if !(1..=work_default()).contains(&self.work) || !(128..=67_108_864).contains(&self.bytes) {
            return Err(invalid("invalid work or byte budget"));
        }
        if let Some((depth, limit)) = self.breadth {
            if depth > 8 || !(1..=100).contains(&limit) {
                return Err(invalid("invalid depth or limit"));
            }
            if !(1..=64).contains(&self.ids.len())
                || self.ids.iter().collect::<HashSet<_>>().len() != self.ids.len()
            {
                return Err(invalid("expected 1 to 64 distinct anchors"));
            }
        }
        Ok(())
    }
}

impl Graph {
    fn load(engine: &Engine, index: &str) -> Result<(Self, Value), DslError> {
        let mut doc = engine.get_doc(index, "graph")?;
        let graph = serde_json::from_value(doc["_source"].take()).map_err(invalid)?;
        Ok((graph, doc["_version"].take()))
    }

    fn plan(&self, req: Request) -> Result<Plan, DslError> {
        let scope = |node, edge, direction: String| {
            if self.node_type != node || self.edge_type != edge || direction != "out" {
                return Err(invalid("unsupported graph type or direction"));
            }
            Ok(())
        };
        let p = match req {
            Request::Traverse {
                ids,
                depth,
                limit,
                work,
                bytes,
            } => Plan {
                ids,
                breadth: Some((depth, limit)),
                work,
                bytes,
            },
            Request::Reach {
                version,
                node_type,
                edge_type,
                direction,
                anchors,
                max_depth,
                limit,
                work,
                bytes,
            } => {
                if version != "g1/1" {
                    return Err(invalid("expected g1/1"));
                }
                scope(node_type, edge_type, direction)?;
                Plan {
                    ids: anchors,
                    breadth: Some((max_depth, limit)),
                    work,
                    bytes,
                }
            }
            Request::Witness {
                version,
                node_type,
                edge_type,
                direction,
                source,
                target,
                work,
                bytes,
            } => {
                if version != "g2/1" {
                    return Err(invalid("expected g2/1"));
                }
                scope(node_type, edge_type, direction)?;
                Plan {
                    ids: vec![source, target],
                    breadth: None,
                    work,
                    bytes,
                }
            }
        };
        p.check_bounds()?;
        Ok(p)
    }

    fn check_size(&self) -> Result<(), DslError> {
        if self.nodes.len() > 10_000 || self.edges.len() > 20_000 {
            return Err(DslError::GraphLimit("admission_limit"));
        }
        Ok(())
    }

    fn admit(&self, p: &mut Plan) -> Result<HashSet<i64>, DslError> {
        self.check_size()?;
        let rows = (self.nodes.len() + self.edges.len()) as i64;
        p.work -= rows;
        if p.breadth.is_some() {
            p.work -= rows * p.ids.len() as i64;
        }
        if p.work < 0 || (p.breadth.is_none() && p.work == 0) {
            return Err(DslError::GraphLimit("work_limit"));
        }
        let nodes: HashSet<_> = self.nodes.iter().copied().collect();
        if nodes.len() != self.nodes.len()
            || self.node_type.trim().is_empty()
            || self.edge_type.trim().is_empty()
        {
            return Err(invalid("duplicate nodes or empty graph types"));
        }
        let mut edges = HashSet::new();
        for [id, src, dst] in &self.edges {
            if !edges.insert(id) || !nodes.contains(src) || !nodes.contains(dst) {
                return Err(invalid("duplicate edge ID or unknown endpoint"));
            }
        }
        Ok(nodes)
    }

    fn connect(&self, control: &Control) -> Result<Connection, DslError> {
        let conn = Connection::open_in_memory().map_err(sql)?;
        crate::shard::register_sqlite_vec(&conn)?;
        *control.handle.lock().unwrap() = Some(conn.get_interrupt_handle());
        control.check()?;
        conn.execute_batch("BEGIN; CREATE TABLE edges(id INTEGER,src INTEGER,dst INTEGER)")
            .map_err(sql)?;
        let mut insert = conn
            .prepare("INSERT INTO edges VALUES(?,?,?)")
            .map_err(sql)?;
        for edge in &self.edges {
            control.check()?;
            insert.execute(*edge).map_err(sql)?;
        }
        drop(insert);
        conn.execute_batch("COMMIT").map_err(sql)?;
        Ok(conn)
    }
}

fn breadth(
    conn: &Connection,
    ids: &[i64],
    depth: u8,
    limit: usize,
    control: &Control,
) -> Result<Value, DslError> {
    let mut stmt = conn
        .prepare("SELECT node,depth FROM graph_bfs('edges','src','dst',?1,?2)")
        .map_err(sql)?;
    let mut best = BTreeMap::<i64, u8>::new();
    for id in ids {
        control.check()?;
        let rows = stmt
            .query_map(params![id, depth], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, u8>(1)?))
            })
            .map_err(sql)?;
        for row in rows {
            control.check()?;
            let (node, d) = row.map_err(sql)?;
            best.entry(node)
                .and_modify(|v| *v = (*v).min(d))
                .or_insert(d);
        }
    }
    let mut rows: Vec<_> = best.into_iter().collect();
    rows.sort_unstable_by_key(|&(id, d)| (d, id));
    let total = rows.len();
    rows.truncate(limit);
    Ok(json!({"rows":rows,"total":total,"truncated":total>limit}))
}

fn witness(conn: &Connection, p: &Plan, missing: bool) -> Result<Value, DslError> {
    let path: Value = if missing {
        json!([])
    } else {
        let raw: String = conn
            .query_row(
                "SELECT graph_witness('edges','src','dst','id',?1,?2,?3,?4)",
                params![p.ids[0], p.ids[1], p.work, p.bytes],
                |r| r.get(0),
            )
            .map_err(sql)?;
        serde_json::from_str(&raw).map_err(invalid)?
    };
    Ok(json!({"path":path,"truncated":false}))
}

pub fn graph_query(
    engine: &Engine,
    index: &str,
    op: &str,
    args: Value,
    control: &Control,
) -> Result<Value, DslError> {
    control.check()?;
    if !args.is_object() {
        return Err(invalid("expected a graph query object"));
    }
    if args.to_string().len() > REQUEST_BYTES {
        return Err(DslError::GraphLimit("request_limit"));
    }
    let req = serde_json::from_value(json!({(op):args})).map_err(invalid)?;
    let (graph, revision) = Graph::load(engine, index)?;
    let mut p = graph.plan(req)?;
    let nodes = graph.admit(&mut p)?;
    let mut missing: Vec<_> = p
        .ids
        .iter()
        .copied()
        .filter(|id| !nodes.contains(id))
        .collect();
    missing.dedup();
    let conn = graph.connect(control)?;
    let mut out = if let Some((depth, limit)) = p.breadth {
        p.ids.retain(|id| nodes.contains(id));
        breadth(&conn, &p.ids, depth, limit, control)?
    } else {
        witness(&conn, &p, !missing.is_empty())?
    };
    control.check()?;
    if op != "traverse" {
        out["version"] = json!(if op == "reach" { "g1/1" } else { "g2/1" });
        out["node_type"] = json!(graph.node_type);
        out["edge_type"] = json!(graph.edge_type);
    }
    out["index"] = json!(index);
    out["_version"] = revision;
    out["complete"] = json!(missing.is_empty() && out["truncated"] == false);
    out["missing_ids"] = json!(missing);
    if out.to_string().len() >= (p.bytes as usize).min(262_144) {
        return Err(DslError::GraphLimit("output_limit"));
    }
    Ok(out)
}
