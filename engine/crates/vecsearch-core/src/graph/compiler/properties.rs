//! Optional projections for a host that provisions named properties in the
//! same snapshot. Requests never define fields, dimensions or SQL identifiers.
use super::{Result, invalid};
use rusqlite::Connection;
use serde_json::Value;

pub const PROPERTIES: &str = "
CREATE TABLE main.graph_properties(
 edge INTEGER NOT NULL CHECK(edge IN (0,1)),
 owner ANY NOT NULL, name TEXT NOT NULL, value ANY NOT NULL,
 PRIMARY KEY(edge,owner,name)
) STRICT, WITHOUT ROWID;";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PropertyType {
    Text,
    Integer,
    Boolean,
    Real,
    Vector(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Property<'a> {
    pub edge: bool,
    pub name: &'a str,
    pub kind: PropertyType,
}

/// Host setup for a dedicated graph connection, before preparing statements.
/// Skip this if the host already registered sqlite-vec on the connection.
pub fn enable_cosine(db: &Connection) -> Result<()> {
    crate::shard::register_sqlite_vec(db)
}

pub(super) fn vector(value: &Value, dim: usize) -> Result<Vec<u8>> {
    let input = value
        .as_array()
        .filter(|v| v.len() == dim && (1..=4096).contains(&dim))
        .ok_or_else(|| invalid("invalid query vector dimension"))?;
    let mut blob = Vec::with_capacity(4 * dim);
    let mut norm = 0.0f32;
    for item in input {
        let x = item
            .as_f64()
            .ok_or_else(|| invalid("expected a numeric query vector"))? as f32;
        norm += x * x;
        blob.extend_from_slice(&x.to_ne_bytes());
    }
    if !norm.is_finite() || norm == 0.0 {
        return Err(invalid("invalid query vector norm"));
    }
    Ok(blob)
}
