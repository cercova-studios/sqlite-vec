//! Label-qualified keys remain canonical. Connection-local views adapt the
//! selected label pair to the shared read compiler without copying any rows.
use super::*;

// The fixed statistics tell SQLite that a label covers much of a table while
// a key does not. Without them it joins on the label and scans every edge.
const SCHEMA:&str="
BEGIN IMMEDIATE;
CREATE TABLE app_meta(generation INTEGER NOT NULL,schema_id TEXT NOT NULL) STRICT;
INSERT INTO app_meta VALUES(0,hex(randomblob(16)));
CREATE TABLE app_catalog(label TEXT PRIMARY KEY,definition TEXT NOT NULL) STRICT;
CREATE TABLE app_nodes(label TEXT,id ANY,property TEXT,PRIMARY KEY(label,id)) STRICT, WITHOUT ROWID;
CREATE TABLE app_edges(label TEXT,id INTEGER,src ANY NOT NULL,dst ANY NOT NULL,PRIMARY KEY(label,id)) STRICT, WITHOUT ROWID;
CREATE INDEX app_out ON app_edges(label,src,dst,id);
CREATE INDEX app_in ON app_edges(label,dst,src,id);
CREATE TABLE app_properties(label TEXT,owner ANY,name TEXT,value ANY NOT NULL,PRIMARY KEY(label,owner,name)) STRICT, WITHOUT ROWID;
ANALYZE;
INSERT INTO sqlite_stat1(tbl,idx,stat) VALUES
 ('app_nodes','app_nodes','1000000 500000 1'),
 ('app_edges','app_edges','1000000 500000 1'),
 ('app_edges','app_out','1000000 500000 10 2 1'),
 ('app_edges','app_in','1000000 500000 10 2 1'),
 ('app_properties','app_properties','1000000 500000 5 1');
ANALYZE sqlite_schema;
COMMIT;";

const VIEWS:&str="
CREATE TEMP TABLE graph_catalog(graph TEXT,generation INTEGER,node_type TEXT,edge_type TEXT,key_kind TEXT) STRICT;
CREATE TEMP VIEW graph_nodes AS SELECT id,property,1 AS visible FROM main.app_nodes
 WHERE label=(SELECT node_type FROM temp.graph_catalog);
CREATE TEMP VIEW graph_edges AS SELECT id,src,dst,1 AS visible FROM main.app_edges
 WHERE label=(SELECT edge_type FROM temp.graph_catalog);
CREATE TEMP VIEW graph_properties AS SELECT label=(SELECT edge_type FROM temp.graph_catalog) AS edge,owner,name,value
 FROM main.app_properties WHERE label IN (SELECT node_type FROM temp.graph_catalog UNION ALL SELECT edge_type FROM temp.graph_catalog);";

pub(super) fn initialize(db: &Connection) -> Result<()> {
    let tables: i64 = db.query_row(
        "SELECT count(*) FROM main.sqlite_schema WHERE type='table'",
        [],
        |r| r.get(0),
    )?;
    if tables == 0 {
        db.execute_batch("PRAGMA journal_mode=WAL;")?;
        db.execute_batch(SCHEMA)?;
    }
    db.query_row("SELECT generation,schema_id FROM app_meta", [], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    db.execute_batch("PRAGMA trusted_schema=OFF")?;
    db.execute_batch(VIEWS)?;
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub(super) enum Type {
    String,
    Integer,
    Bool,
    Real,
    Vector(usize),
}

impl Type {
    fn value(self, v: &Value) -> Result<Sql> {
        let x = match self {
            Self::Integer => Sql::Integer(v.as_i64().ok_or(Error::Cast)?),
            Self::String => Sql::Text(v.as_str().ok_or(Error::Cast)?.into()),
            Self::Bool => Sql::Integer(i64::from(v.as_bool().ok_or(Error::Cast)?)),
            Self::Real => Sql::Real(v.as_f64().ok_or(Error::Cast)?),
            Self::Vector(n) => {
                let values = v.as_array().filter(|v| v.len() == n).ok_or(Error::Cast)?;
                let mut blob = Vec::with_capacity(n * 4);
                for component in values {
                    let f = component.as_f64().ok_or(Error::Cast)? as f32;
                    if !f.is_finite() {
                        return Err(Error::Cast);
                    }
                    blob.extend(f.to_ne_bytes());
                }
                Sql::Blob(blob)
            }
        };
        Ok(x)
    }

    fn csv(self, s: &str) -> Result<Sql> {
        if self == Self::String {
            return Ok(Sql::Text(s.into()));
        }
        self.value(&serde_json::from_str(s).map_err(|_| Error::Cast)?)
    }

    fn kind(self) -> PropertyType {
        match self {
            Self::Integer => PropertyType::Integer,
            Self::String => PropertyType::Text,
            Self::Bool => PropertyType::Boolean,
            Self::Real => PropertyType::Real,
            Self::Vector(n) => PropertyType::Vector(n),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Definition {
    pub fields: Vec<(String, Type)>,
    pub key: Option<String>,
    pub endpoints: Option<(String, String)>,
}

impl Definition {
    fn field(&self, name: &str) -> Result<Type> {
        self.fields
            .iter()
            .find(|(f, _)| f == name)
            .map(|(_, ty)| *ty)
            .ok_or(Error::Invalid)
    }

    fn key_type(&self) -> Result<Type> {
        self.field(self.key.as_deref().ok_or(Error::Invalid)?)
    }

    pub fn validate(&self) -> Result<()> {
        if self.endpoints.is_some() {
            if self.key.is_some()
                || self
                    .fields
                    .iter()
                    .any(|(k, t)| k == "id" || k == "eid" && *t != Type::Integer)
            {
                return Err(Error::Invalid);
            }
        } else {
            if !matches!(self.key.as_deref(), Some("id" | "k"))
                || !matches!(self.key_type()?, Type::Integer | Type::String)
            {
                return Err(Error::Invalid);
            }
            for (name, ty) in &self.fields {
                if matches!(name.as_str(), "labeltext" | "property")
                    || (name == "score" && *ty != Type::Integer)
                    || (matches!(name.as_str(), "id" | "k") && Some(name) != self.key.as_ref())
                {
                    return Err(Error::Invalid);
                }
            }
        }
        Ok(())
    }

    pub fn define(&self, db: &Connection, label: &str) -> Result<()> {
        if let Some((a, b)) = &self.endpoints {
            load(db, a)?.key_type()?;
            load(db, b)?.key_type()?;
        }
        let data = serde_json::to_string(self).map_err(|_| Error::Storage)?;
        db.execute("INSERT INTO app_catalog VALUES(?,?)", params![label, data])?;
        Ok(())
    }

    fn values(&self, fields: &Fields, params: &Value) -> Result<BTreeMap<String, Sql>> {
        let mut out = BTreeMap::new();
        for (name, input) in fields {
            let ty = self.field(name)?;
            let v = input.get(params)?;
            if !v.is_null() {
                out.insert(name.clone(), ty.value(v)?);
            }
        }
        Ok(out)
    }

    fn insert(
        &self,
        db: &Connection,
        label: &str,
        mut values: BTreeMap<String, Sql>,
        endpoints: Option<(&Sql, &Sql)>,
    ) -> Result<()> {
        let owner = if let Some((src, dst)) = endpoints {
            let id = match values.remove("eid") {
                Some(x) => x,
                None if self.field("eid").is_ok() => return Err(Error::Invalid),
                None => Sql::Integer(db.query_row(
                    "SELECT coalesce(max(id),0)+1 FROM app_edges WHERE label=?",
                    [label],
                    |r| r.get(0),
                )?),
            };
            db.execute(
                "INSERT INTO app_edges VALUES(?,?,?,?)",
                params![label, id, src, dst],
            )?;
            id
        } else {
            let key = self.key.as_ref().ok_or(Error::Invalid)?;
            let id = values.remove(key).ok_or(Error::Invalid)?;
            let score = values.remove("score");
            db.execute(
                "INSERT INTO app_nodes VALUES(?,?,?)",
                params![label, id, score],
            )?;
            id
        };
        let mut insert = db.prepare_cached("INSERT INTO app_properties VALUES(?,?,?,?)")?;
        for (k, v) in values {
            insert.execute(params![label, owner, k, v])?;
        }
        Ok(())
    }
}

fn load(db: &Connection, label: &str) -> Result<Definition> {
    let s: String = db
        .query_row(
            "SELECT definition FROM app_catalog WHERE label=?",
            [label],
            |r| r.get(0),
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Error::Invalid,
            _ => e.into(),
        })?;
    serde_json::from_str(&s).map_err(|_| Error::Storage)
}

fn present(db: &Connection, label: &str, id: &Sql) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM app_nodes WHERE label=? AND id=?)",
        params![label, id],
        |r| r.get(0),
    )?)
}

impl Anchor {
    fn resolve(&self, db: &Connection, params: &Value) -> Result<Sql> {
        let def = load(db, &self.label)?;
        if def.key.as_ref() != Some(&self.key) {
            return Err(Error::Invalid);
        }
        def.key_type()?.value(self.value.get(params)?)
    }
}

pub(super) fn create(
    db: &Connection,
    label: &str,
    fields: &Fields,
    params: &Value,
) -> Result<bool> {
    let def = load(db, label)?;
    def.insert(db, label, def.values(fields, params)?, None)?;
    Ok(true)
}

pub(super) fn link(
    db: &Connection,
    a: &Anchor,
    b: &Anchor,
    label: &str,
    fields: &Fields,
    params: &Value,
) -> Result<bool> {
    let def = load(db, label)?;
    if !matches!(&def.endpoints,Some((src,dst)) if src==&a.label&&dst==&b.label) {
        return Err(Error::Invalid);
    }
    let values = def.values(fields, params)?;
    let src = a.resolve(db, params)?;
    let dst = b.resolve(db, params)?;
    if !present(db, &a.label, &src)? || !present(db, &b.label, &dst)? {
        return Ok(false);
    }
    def.insert(db, label, values, Some((&src, &dst)))?;
    Ok(true)
}

pub(super) fn set(
    db: &Connection,
    a: &Anchor,
    field: &str,
    value: &Value,
    params: &Value,
) -> Result<bool> {
    let id = a.resolve(db, params)?;
    if field == a.key {
        return Err(Error::Invalid);
    }
    let ty = load(db, &a.label)?.field(field)?;
    let new = if value.is_null() {
        Sql::Null
    } else {
        ty.value(value)?
    };
    if !present(db, &a.label, &id)? {
        return Ok(false);
    }
    if field == "score" {
        db.execute(
            "UPDATE app_nodes SET property=? WHERE label=? AND id=?",
            params![new, a.label, id],
        )?;
    } else if new == Sql::Null {
        db.execute(
            "DELETE FROM app_properties WHERE label=? AND owner=? AND name=?",
            params![a.label, id, field],
        )?;
    } else {
        db.execute("INSERT INTO app_properties VALUES(?,?,?,?) ON CONFLICT(label,owner,name) DO UPDATE SET value=excluded.value",params![a.label,id,field,new])?;
    }
    Ok(true)
}

pub(super) fn delete(db: &Connection, a: &Anchor, params: &Value) -> Result<bool> {
    let id = a.resolve(db, params)?;
    let attached: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM app_edges e JOIN app_catalog c ON c.label=e.label
      WHERE (json_extract(definition,'$.endpoints[0]')=?1 AND e.src=?2)
      OR (json_extract(definition,'$.endpoints[1]')=?1 AND e.dst=?2))",
        params![a.label, id],
        |r| r.get(0),
    )?;
    if attached {
        return Err(Error::Invalid);
    }
    db.execute(
        "DELETE FROM app_properties WHERE label=? AND owner=?",
        params![a.label, id],
    )?;
    Ok(db.execute(
        "DELETE FROM app_nodes WHERE label=? AND id=?",
        params![a.label, id],
    )? != 0)
}

pub(super) fn copy(db: &Connection, label: &str, bytes: &[u8]) -> Result<bool> {
    let def = load(db, label)?;
    let mut headers = vec![];
    let ends = if let Some((a, b)) = &def.endpoints {
        headers.extend(["FROM", "TO"]);
        Some((a, load(db, a)?.key_type()?, b, load(db, b)?.key_type()?))
    } else {
        None
    };
    headers.extend(def.fields.iter().map(|(name, _)| name.as_str()));
    let mut csv = csv::Reader::from_reader(bytes);
    if !csv
        .headers()
        .map_err(|_| Error::Invalid)?
        .iter()
        .eq(headers)
    {
        return Err(Error::Invalid);
    }
    let mut changed = false;
    // CSV cannot tell an empty string from a missing one, so strings stay empty.
    let missing = |ty: Type, s: &str| s.is_empty() && ty != Type::String;
    for record in csv.records() {
        let row = record.map_err(|_| Error::Invalid)?;
        let values = def
            .fields
            .iter()
            .zip(row.iter().skip(if ends.is_some() { 2 } else { 0 }))
            .filter(|((_, ty), s)| !missing(*ty, s))
            .map(|((name, ty), s)| Ok((name.clone(), ty.csv(s)?)))
            .collect::<Result<_>>()?;
        if let Some((a, left, b, right)) = ends {
            let src = left.csv(&row[0])?;
            let dst = right.csv(&row[1])?;
            if !present(db, a, &src)? || !present(db, b, &dst)? {
                return Err(Error::Invalid);
            }
            def.insert(db, label, values, Some((&src, &dst)))?;
        } else {
            def.insert(db, label, values, None)?;
        }
        changed = true;
    }
    Ok(changed)
}

pub(super) fn query(db: &Connection, read: &Read, params: &Value) -> Result<Rows> {
    let label = &read.node_type;
    let nodes = load(db, label)?;
    let (kind, name) = match nodes.key_type()? {
        Type::Integer => (KeyKind::Integer, "integer"),
        Type::String => (KeyKind::Text, "text"),
        _ => return Err(Error::Invalid),
    };
    let step = read
        .steps
        .first()
        .or_else(|| read.optional.as_ref().map(|x| &x.0));
    let relation = step.map(|s| s.edge_type.as_str()).unwrap_or("");
    let edges = if relation.is_empty() {
        None
    } else {
        let def = load(db, relation)?;
        if !matches!(&def.endpoints,Some((a,b)) if a==label&&b==label) {
            return Err(Error::Invalid);
        }
        Some(def)
    };
    db.execute("DELETE FROM temp.graph_catalog", [])?;
    db.execute(
        "INSERT INTO temp.graph_catalog SELECT 'application',generation,?,?,? FROM app_meta",
        params![label, relation, name],
    )?;
    let mut properties = vec![];
    for def in std::iter::once(&nodes).chain(edges.as_ref()) {
        for (name, ty) in &def.fields {
            properties.push(Property {
                edge: def.endpoints.is_some(),
                name,
                kind: ty.kind(),
            });
        }
    }
    let graph = GraphRead::snapshot(db, kind);
    let mut rows = vec![];
    graph
        .bind_scope(read.clone(), params, &properties, true)?
        .execute(|row| {
            rows.push(row);
            Ok(())
        })?;
    Ok(rows)
}
