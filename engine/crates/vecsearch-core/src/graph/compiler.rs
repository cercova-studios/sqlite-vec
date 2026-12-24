//! Bounded, read-only Cypher and typed requests share one binder.
//! The host supplies a validated GraphRead. No request selects a database.
//!
//! The parser accepts one ASCII MATCH, up to four exact directed hops,
//! equality or IN against named parameters, and a one-hop OPTIONAL MATCH
//! from a single node. RETURN supports properties, path edge IDs, counts,
//! DISTINCT, projected ORDER BY keys, SKIP and LIMIT. Pass an empty JSON
//! object for reads without parameters. Unsupported input fails closed.
//!
//! The fixed catalog exposes node id (k), edge id (eid), and one nullable
//! node property as text (property or labeltext). The score view requires
//! canonical decimal i64 text for every visible non-null property.
mod bind;
pub(super) mod parse;
mod properties;
pub use properties::{PROPERTIES, Property, PropertyType, enable_cosine};

use super::{invalid, read::GraphRead, sql};
use rusqlite::{params_from_iter, types::Value as SqlValue};
use serde_json::Value;
use vecsearch_dsl::DslError;

type Result<T> = std::result::Result<T, DslError>;

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Field(String, String),
    Count(Option<String>),
    CountField(String, String),
    RelIds(String, String),
    Cosine(String, String, String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Direction {
    Out,
    In,
    Either,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub direction: Direction,
    pub edge: Option<String>,
    pub edge_type: String,
    /// None binds a single relationship. Some(n) binds an exact walk.
    pub hops: Option<u8>,
    pub to: String,
    pub node_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Predicate {
    pub variable: String,
    pub field: String,
    pub parameter: String,
    pub membership: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SortKey {
    Expr(Expr),
    Alias(String),
}

/// A single pattern and, optionally, a correlated one-hop optional match.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Read {
    pub start: String,
    pub node_type: String,
    pub path: Option<String>,
    pub steps: Vec<Step>,
    pub filter: Option<Predicate>,
    pub optional: Option<(Step, Option<Predicate>)>,
    pub columns: Vec<(Expr, Option<String>)>,
    pub distinct: bool,
    /// Projected sort key and descending flag. Ties have no implicit order.
    pub order: Vec<(SortKey, bool)>,
    pub skip: u32,
    pub limit: Option<u32>,
}
impl Read {
    pub fn scan(start: &str, node_type: &str) -> Self {
        Self {
            start: start.into(),
            node_type: node_type.into(),
            ..Self::default()
        }
    }

    pub fn parse(cypher: &str) -> Result<Self> {
        parse::parse(cypher)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Kind {
    Real,
    Boolean,
    Integer,
    Text,
    EdgeIds,
}

#[derive(Debug, PartialEq, serde::Serialize)]
pub struct Column {
    pub name: String,
    pub kind: Kind,
    pub nullable: bool,
}

/// Normalized physical operators, scoped to the host catalog. Presentation
/// aliases do not participate in equality. This is not a result cache key.
#[derive(Debug, PartialEq)]
pub struct Plan {
    graph: String,
    generation: i64,
    node_type: String,
    edge_type: String,
    key: Kind,
    sql: String,
    values: Vec<SqlValue>,
    types: Vec<(Kind, bool)>,
}

pub struct CheckedRead<'a> {
    graph: &'a GraphRead<'a>,
    plan: Plan,
    columns: Vec<Column>,
}

impl Column {
    fn decode(&self, row: &rusqlite::Row<'_>, index: usize) -> Result<Value> {
        use rusqlite::types::ValueRef;
        match (self.kind, row.get_ref(index).map_err(sql)?) {
            (_, ValueRef::Null) if self.nullable => Ok(Value::Null),
            (Kind::Boolean, ValueRef::Integer(n @ 0..=1)) => Ok(Value::Bool(n == 1)),
            (Kind::Real, ValueRef::Real(n)) if n.is_finite() => Ok(Value::from(n)),
            (Kind::Integer, ValueRef::Integer(n)) => Ok(Value::from(n)),
            (Kind::Text, ValueRef::Text(bytes)) => {
                Ok(Value::from(std::str::from_utf8(bytes).map_err(invalid)?))
            }
            (Kind::EdgeIds, ValueRef::Text(bytes)) => Ok(Value::from(
                serde_json::from_slice::<Vec<i64>>(bytes).map_err(invalid)?,
            )),
            _ => Err(invalid(
                "graph value does not match the declared column type",
            )),
        }
    }
}

impl CheckedRead<'_> {
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Emit one row at a time. A sink or database failure invalidates the
    /// whole result, including any rows the sink already received.
    pub fn execute(&self, mut emit: impl FnMut(Vec<Value>) -> Result<()>) -> Result<()> {
        let mut statement = self.graph.db()?.prepare(&self.plan.sql).map_err(sql)?;
        let mut rows = statement
            .query(params_from_iter(&self.plan.values))
            .map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let mut values = Vec::with_capacity(self.columns.len());
            for (index, col) in self.columns.iter().enumerate() {
                values.push(col.decode(row, index)?);
            }
            emit(values)?;
        }
        Ok(())
    }
}
