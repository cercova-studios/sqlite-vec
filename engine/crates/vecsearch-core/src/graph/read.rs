//! Library-only two-hop reads over a single host-approved graph.
//!
//! ```
//! use vecsearch_core::graph::read::{GraphRead, Key, KeyKind, Scope, SCHEMA};
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut db = rusqlite::Connection::open_in_memory()?;
//! db.execute_batch(SCHEMA)?;
//! let mut tx = db.transaction()?;
//! tx.execute_batch("
//!     INSERT INTO graph_catalog VALUES ('demo',1,'Function','CALLS','text');
//!     INSERT INTO graph_nodes(id) VALUES ('A'),('B'),('D');
//!     INSERT INTO graph_edges(id,src,dst) VALUES (11,'A','B'),(13,'B','D');
//! ")?;
//! let graph = GraphRead::tables(&mut tx, Scope {
//!     graph: "demo", generation: 1, node_type: "Function",
//!     edge_type: "CALLS", keys: KeyKind::Text,
//! })?;
//! let mut paths = Vec::new();
//! graph.two_hop(&Key::Text("A".into()), |row| {
//!     paths.push(row.edges);
//!     Ok(())
//! })?;
//! assert_eq!(paths, [[11,13]]);
//! drop(graph);
//! tx.rollback()?;
//! # Ok(())
//! # }
//! ```
use super::{Graph, invalid, sql};
use crate::Engine;
use rusqlite::{
    Connection, Transaction, params,
    types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef},
};
use vecsearch_dsl::DslError;

/// Fixed layout for a host-provisioned graph in main. Never accept identifiers from requests.
pub const SCHEMA: &str = "
CREATE TABLE main.graph_catalog(
 graph TEXT NOT NULL, generation INTEGER NOT NULL, node_type TEXT NOT NULL,
 edge_type TEXT NOT NULL, key_kind TEXT NOT NULL
) STRICT;
CREATE TABLE main.graph_nodes(
 id ANY PRIMARY KEY, property TEXT, visible INTEGER NOT NULL DEFAULT 1 CHECK(visible IN (0,1))
) STRICT, WITHOUT ROWID;
CREATE TABLE main.graph_edges(
 id INTEGER NOT NULL, src ANY NOT NULL, dst ANY NOT NULL,
 visible INTEGER NOT NULL DEFAULT 1 CHECK(visible IN (0,1))
) STRICT;
CREATE UNIQUE INDEX main.graph_edge_id ON graph_edges(id);
CREATE INDEX main.graph_out ON graph_edges(src,dst,id);
CREATE INDEX main.graph_in ON graph_edges(dst,src,id);
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    Integer,
    Text,
}

/// Host expectation. Generation is the catalog generation or the document's _version.
#[derive(Clone, Copy, Debug)]
pub struct Scope<'a> {
    pub graph: &'a str,
    pub generation: i64,
    pub node_type: &'a str,
    pub edge_type: &'a str,
    pub keys: KeyKind,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub enum Key {
    Integer(i64),
    Text(String),
}

impl FromSql for Key {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value {
            ValueRef::Integer(i) => Ok(Self::Integer(i)),
            ValueRef::Text(_) => String::column_result(value).map(Self::Text),
            _ => Err(FromSqlError::InvalidType),
        }
    }
}

impl ToSql for Key {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        match self {
            Self::Integer(i) => i.to_sql(),
            Self::Text(s) => s.to_sql(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Binding {
    pub via: Key,
    pub destination: Key,
    pub edges: [i64; 2],
    pub property: Option<String>,
}

enum Source<'a> {
    Tables(&'a Connection),
    Document(Connection),
}

/// Admission runs before exposing the snapshot. The exclusive transaction borrow
/// prevents the caller from changing its own data between validation and execution.
pub struct GraphRead<'a> {
    source: Source<'a>,
    keys: KeyKind,
}

impl GraphRead<'static> {
    /// Pin one existing graph document. No application database is attached.
    pub fn document(engine: &Engine, scope: Scope<'_>) -> Result<Self, DslError> {
        let (graph, revision) = Graph::load(engine, scope.graph)?;
        graph.check_size()?;
        let db = Connection::open_in_memory().map_err(sql)?;
        Self::materialize(&db, &graph, revision.as_i64(), scope)?;
        Ok(Self {
            source: Source::Document(db),
            keys: scope.keys,
        })
    }

    pub(super) fn materialize(
        db: &Connection,
        graph: &Graph,
        revision: Option<i64>,
        scope: Scope<'_>,
    ) -> Result<(), DslError> {
        let tx = db.unchecked_transaction().map_err(sql)?;
        tx.execute_batch(SCHEMA).map_err(sql)?;
        tx.execute(
            "INSERT INTO graph_catalog VALUES(?,?,?,?,'integer')",
            params![scope.graph, revision, graph.node_type, graph.edge_type],
        )
        .map_err(sql)?;
        {
            let mut nodes = tx
                .prepare("INSERT INTO graph_nodes(id) VALUES(?)")
                .map_err(sql)?;
            for id in &graph.nodes {
                nodes.execute([id]).map_err(sql)?;
            }
            let mut edges = tx
                .prepare("INSERT INTO graph_edges(id,src,dst) VALUES(?,?,?)")
                .map_err(sql)?;
            for edge in &graph.edges {
                edges.execute(*edge).map_err(sql)?;
            }
        }
        admit(&tx, scope)?;
        tx.commit().map_err(sql)
    }
}

impl<'a> GraphRead<'a> {
    pub(super) fn snapshot(db: &'a Connection, keys: KeyKind) -> Self {
        Self {
            source: Source::Tables(db),
            keys,
        }
    }

    /// Borrow a caller-owned active transaction. Never commit or roll it back.
    pub fn tables(tx: &'a mut Transaction<'_>, scope: Scope<'_>) -> Result<Self, DslError> {
        if tx.is_autocommit() {
            return Err(invalid("graph read requires an active transaction"));
        }
        admit(tx, scope)?;
        Ok(Self::snapshot(tx, scope.keys))
    }

    pub(super) fn connection(&self, key: &Key) -> Result<&Connection, DslError> {
        match (self.keys, key) {
            (KeyKind::Text, Key::Text(_)) | (KeyKind::Integer, Key::Integer(_)) => {}
            _ => return Err(invalid("wrong graph key type")),
        }
        self.db()
    }

    pub(super) fn db(&self) -> Result<&Connection, DslError> {
        match &self.source {
            Source::Tables(db) if db.is_autocommit() => Err(invalid("graph transaction ended")),
            Source::Tables(db) => Ok(db),
            Source::Document(db) => Ok(db),
        }
    }

    /// Stream one binding per directed two-edge walk, including parallel edges.
    /// A sink error stops iteration. Discard accumulated rows on failure.
    /// No order is promised. The same edge may occur twice on a self-loop.
    pub fn two_hop(
        &self,
        start: &Key,
        mut emit: impl FnMut(Binding) -> Result<(), DslError>,
    ) -> Result<(), DslError> {
        let mut stmt = self
            .connection(start)?
            .prepare(
                "SELECT b.id,d.id,x.id,y.id,d.property
             FROM main.graph_nodes a
             JOIN main.graph_edges x INDEXED BY graph_out ON x.src=a.id
             JOIN main.graph_nodes b ON b.id=x.dst
             JOIN main.graph_edges y INDEXED BY graph_out ON y.src=b.id
             JOIN main.graph_nodes d ON d.id=y.dst
             WHERE a.id=? AND a.visible=1 AND b.visible=1 AND d.visible=1
               AND x.visible=1 AND y.visible=1",
            )
            .map_err(sql)?;
        let rows = stmt
            .query_map([start], |r| {
                Ok(Binding {
                    via: r.get(0)?,
                    destination: r.get(1)?,
                    edges: [r.get(2)?, r.get(3)?],
                    property: r.get(4)?,
                })
            })
            .map_err(sql)?;
        for row in rows {
            emit(row.map_err(sql)?)?;
        }
        Ok(())
    }

    /// Distinct visible nodes at minimum distance up to two hops, ordered by depth and key.
    pub fn reach(&self, start: &Key) -> Result<Vec<(Key, u8)>, DslError> {
        let mut stmt = self
            .connection(start)?
            .prepare(
                "WITH RECURSIVE walk(id,depth) AS (
                SELECT id,0 FROM main.graph_nodes WHERE id=? AND visible=1
                UNION
                SELECT n.id,w.depth+1 FROM walk w
                JOIN main.graph_edges e INDEXED BY graph_out ON e.src=w.id
                JOIN main.graph_nodes n ON n.id=e.dst
                WHERE w.depth<2 AND e.visible=1 AND n.visible=1
             ) SELECT id,min(depth) FROM walk GROUP BY id ORDER BY min(depth),id",
            )
            .map_err(sql)?;
        stmt.query_map([start], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(sql)?
            .collect::<rusqlite::Result<_>>()
            .map_err(sql)
    }
}

fn check_layout(db: &Connection) -> Result<(), DslError> {
    // The host's catalog generation can miss an out-of-band DDL change.
    let mut layout = db
        .prepare(
            "SELECT count(*)=1 FROM pragma_table_list
         WHERE schema='main' AND name=?1 AND type='table' AND strict=1
           AND (SELECT group_concat(name || ' ' || type, ',')
                FROM (SELECT name,type FROM pragma_table_xinfo(?1,'main') ORDER BY cid))=?2",
        )
        .map_err(sql)?;
    for (table, columns) in [
        (
            "graph_catalog",
            "graph TEXT,generation INTEGER,node_type TEXT,edge_type TEXT,key_kind TEXT",
        ),
        ("graph_nodes", "id ANY,property TEXT,visible INTEGER"),
        ("graph_edges", "id INTEGER,src ANY,dst ANY,visible INTEGER"),
    ] {
        let matches: bool = layout
            .query_row([table, columns], |row| row.get(0))
            .map_err(sql)?;
        if !matches {
            return Err(invalid("expected the approved strict graph table layout"));
        }
    }
    Ok(())
}

fn admit(db: &Connection, scope: Scope<'_>) -> Result<(), DslError> {
    check_layout(db)?;
    let kind = match scope.keys {
        KeyKind::Integer => "integer",
        KeyKind::Text => "text",
    };
    let matched: bool = db
        .query_row(
            "SELECT count(*)=1 AND count(*) FILTER (
           WHERE graph=? AND generation=? AND node_type=? AND edge_type=? AND key_kind=?
         )=1 FROM main.graph_catalog",
            params![
                scope.graph,
                scope.generation,
                scope.node_type,
                scope.edge_type,
                kind
            ],
            |r| r.get(0),
        )
        .map_err(sql)?;
    if !matched
        || [scope.graph, scope.node_type, scope.edge_type]
            .iter()
            .any(|s| s.trim().is_empty())
    {
        return Err(invalid("stale or mismatched graph catalog"));
    }
    // Check the whole source, including inaccessible and disconnected edges.
    let bad: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.graph_nodes WHERE typeof(id)<>?1)
         OR EXISTS(SELECT 1 FROM main.graph_edges GROUP BY id HAVING count(*)>1)
         OR EXISTS(SELECT 1 FROM main.graph_edges e INDEXED BY graph_out
                    LEFT JOIN main.graph_nodes a ON a.id=e.src
                    LEFT JOIN main.graph_nodes b ON b.id=e.dst
                    WHERE typeof(e.id)<>'integer' OR typeof(e.src)<>?1 OR typeof(e.dst)<>?1
                       OR a.id IS NULL OR b.id IS NULL)",
            [kind],
            |r| r.get(0),
        )
        .map_err(sql)?;
    if bad {
        return Err(invalid(
            "invalid graph key, duplicate edge ID or unknown endpoint",
        ));
    }
    Ok(())
}
