use super::*;
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};

// Only generated slot numbers reach SQL. Names from both frontends are
// resolved in this table, never concatenated into identifiers.
#[derive(Clone, Copy)]
enum Slot {
    Node(usize),
    Edge(usize),
    Path,
    EdgeList,
}

struct Scalar {
    sql: String,
    kind: Kind,
    nullable: bool,
}

struct Binder<'a> {
    schema: &'static str,
    db: &'a Connection,
    plan: Plan,
    slots: HashMap<String, (Slot, bool)>,
    params: &'a serde_json::Map<String, Value>,
    properties: &'a [Property<'a>],
    used: HashSet<String>,
    joins: String,
    depth: usize,
    score_checked: bool,
}

impl Binder<'_> {
    fn insert(&mut self, name: &str, slot: Slot, optional: bool) -> Result<()> {
        if !parse::identifier(name) || self.slots.insert(name.into(), (slot, optional)).is_some() {
            return Err(invalid("invalid or duplicate graph variable"));
        }
        Ok(())
    }

    fn slot(&self, name: &str) -> Result<(Slot, bool)> {
        self.slots
            .get(name)
            .copied()
            .ok_or_else(|| invalid("unknown graph variable"))
    }

    fn check_score(&mut self) -> Result<()> {
        if !self.score_checked {
            let bad: bool = self
                .db
                .query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM {}.graph_nodes
                 WHERE visible=1 AND property IS NOT NULL
                   AND CAST(CAST(property AS INTEGER) AS TEXT)<>property)",
                        self.schema
                    ),
                    [],
                    |r| r.get(0),
                )
                .map_err(sql)?;
            if bad {
                return Err(invalid("score requires a canonical signed integer"));
            }
            self.score_checked = true;
        }
        Ok(())
    }

    fn property(&mut self, slot: Slot, field: &str) -> Result<(String, PropertyType)> {
        let (edge, id) = match slot {
            Slot::Node(i) => (false, format!("n{i}.id")),
            Slot::Edge(i) => (true, format!("e{i}.id")),
            _ => return Err(invalid("expected a node or edge")),
        };
        let mut matches = self
            .properties
            .iter()
            .filter(|p| p.edge == edge && p.name == field);
        let kind = matches
            .next()
            .ok_or_else(|| invalid("unknown graph property"))?
            .kind;
        if matches.next().is_some() {
            return Err(invalid("ambiguous graph property"));
        }
        let name = self.parameter(SqlValue::Text(field.into()));
        Ok((
            format!(
                "(SELECT value FROM {}.graph_properties WHERE edge={} AND owner={id} AND name={name})",
                self.schema,
                u8::from(edge)
            ),
            kind,
        ))
    }

    fn cosine(&mut self, var: &str, field: &str, param: &str) -> Result<Scalar> {
        let (value, kind) = self.property(self.slot(var)?.0, field)?;
        let PropertyType::Vector(dim) = kind else {
            return Err(invalid("expected a vector field"));
        };
        let vector = self
            .params
            .get(param)
            .ok_or_else(|| invalid("missing query vector"))?;
        self.used.insert(param.into());
        let arg = self.parameter(SqlValue::Blob(properties::vector(vector, dim)?));
        Ok(Scalar {
            sql: format!("1.0-vec_distance_cosine({value},{arg})"),
            kind: Kind::Real,
            nullable: true,
        })
    }

    // The evaluation profile provides convenience aliases. Application
    // fields must be declared in the pinned schema, even for empty inputs.
    fn require_declared(&self, edge: bool, field: &str) -> Result<()> {
        if self.schema == "temp"
            && !self
                .properties
                .iter()
                .any(|p| p.edge == edge && p.name == field)
        {
            return Err(invalid("undeclared graph field"));
        }
        Ok(())
    }

    fn field(&mut self, variable: &str, field: &str) -> Result<Scalar> {
        let (slot, optional) = self.slot(variable)?;
        self.require_declared(matches!(slot, Slot::Edge(_)), field)?;
        let (sql, kind, nullable) = match (slot, field) {
            (Slot::Node(i), "id" | "k") => (format!("n{i}.id"), self.plan.key, optional),
            (Slot::Node(i), "property" | "labeltext") => {
                (format!("n{i}.property"), Kind::Text, true)
            }
            (Slot::Node(i), "score") => {
                self.check_score()?;
                (
                    format!("CAST(n{i}.property AS INTEGER)"),
                    Kind::Integer,
                    true,
                )
            }
            (Slot::Edge(i), "id" | "eid") => (format!("e{i}.id"), Kind::Integer, optional),
            _ => {
                let (sql, ty) = self.property(slot, field)?;
                let kind = match ty {
                    PropertyType::Boolean => Kind::Boolean,
                    PropertyType::Text => Kind::Text,
                    PropertyType::Integer => Kind::Integer,
                    PropertyType::Real => Kind::Real,
                    PropertyType::Vector(_) => {
                        return Err(invalid("use a vector similarity expression"));
                    }
                };
                (sql, kind, true)
            }
        };
        Ok(Scalar {
            sql,
            kind,
            nullable,
        })
    }

    fn expression(&mut self, expr: &Expr) -> Result<Scalar> {
        let target = match expr {
            Expr::Field(var, name) => return self.field(var, name),
            Expr::Cosine(var, field, param) => return self.cosine(var, field, param),
            Expr::Count(None) => "*".into(),
            Expr::Count(Some(var)) => match self.slot(var)?.0 {
                Slot::Node(i) => format!("n{i}.id"),
                Slot::Edge(i) => format!("e{i}.id"),
                _ => return Err(invalid("expected a node or edge for count")),
            },
            Expr::CountField(var, name) => self.field(var, name)?.sql,
            Expr::RelIds(path, field) => {
                self.require_declared(true, field)?;
                if !matches!(self.slot(path)?.0, Slot::Path)
                    || !matches!(field.as_str(), "eid" | "id")
                {
                    return Err(invalid(
                        "expected a bound path and its relationship ID field",
                    ));
                }
                let ids = (1..=self.depth)
                    .map(|i| format!("e{i}.id"))
                    .collect::<Vec<_>>();
                return Ok(Scalar {
                    sql: format!("json_array({})", ids.join(",")),
                    kind: Kind::EdgeIds,
                    nullable: false,
                });
            }
        };
        Ok(Scalar {
            sql: format!("count({target})"),
            kind: Kind::Integer,
            nullable: false,
        })
    }

    fn parameter(&mut self, value: SqlValue) -> String {
        self.plan.values.push(value);
        format!("?{}", self.plan.values.len())
    }

    fn predicate(&mut self, pred: &Predicate) -> Result<String> {
        let field = self.field(&pred.variable, &pred.field)?;
        let name = &pred.parameter;
        let value = self
            .params
            .get(name)
            .filter(|_| parse::identifier(name))
            .ok_or_else(|| invalid("missing graph parameter"))?;
        self.used.insert(name.clone());
        let valid = |v: &Value| match field.kind {
            Kind::Integer => v.is_i64(),
            Kind::Text => v.is_string(),
            Kind::EdgeIds | Kind::Boolean | Kind::Real => false,
        };
        if pred.membership {
            let list = value
                .as_array()
                .ok_or_else(|| invalid("expected a list parameter"))?;
            if list.len() > 4096 || !list.iter().all(valid) {
                return Err(invalid("invalid graph membership list"));
            }
            let arg = self.parameter(SqlValue::Text(value.to_string()));
            Ok(format!(
                "{} IN (SELECT value FROM json_each({arg}))",
                field.sql
            ))
        } else {
            if !valid(value) {
                return Err(invalid("wrong graph parameter type"));
            }
            let arg = self.parameter(match value.as_i64() {
                Some(i) => SqlValue::Integer(i),
                None => SqlValue::Text(value.as_str().unwrap().into()),
            });
            Ok(format!("{}={arg}", field.sql))
        }
    }

    fn endpoint(&self, step: &Step, optional: bool) -> Result<usize> {
        let count = usize::from(step.hops.unwrap_or(1));
        if self.depth + count > 4
            || (optional && step.hops.is_some())
            || (step.direction == Direction::Either && count != 1)
        {
            return Err(invalid(
                "expected up to four directed hops or a single undirected edge",
            ));
        }
        if step.edge_type != self.plan.edge_type
            || step
                .node_type
                .as_ref()
                .is_some_and(|t| *t != self.plan.node_type)
        {
            return Err(invalid("graph pattern does not match the catalog"));
        }
        Ok(self.depth + count)
    }

    fn step(&mut self, step: &Step, optional: bool, filter: Option<&Predicate>) -> Result<()> {
        let end = self.endpoint(step, optional)?;
        if let Some(edge) = &step.edge {
            let slot = if step.hops.is_some() {
                Slot::EdgeList
            } else {
                Slot::Edge(end)
            };
            self.insert(edge, slot, optional)?;
        }
        let repeated = match self.slots.get(&step.to) {
            Some((Slot::Node(index), _)) if end > self.depth => Some(*index),
            _ => {
                self.insert(&step.to, Slot::Node(end), optional)?;
                None
            }
        };
        let (src, dst) = if step.direction == Direction::In {
            ("dst", "src")
        } else {
            ("src", "dst")
        };
        let schema = self.schema;
        let edges = match step.direction {
            Direction::Either => {
                format!(
                    "(SELECT id,src,dst,visible FROM {schema}.graph_edges UNION ALL SELECT id,dst,src,visible FROM {schema}.graph_edges)"
                )
            }
            _ => format!("{schema}.graph_edges"),
        };
        if optional {
            return self.optional_step(&edges, src, dst, repeated, filter);
        }
        while self.depth < end {
            let prev = self.depth;
            self.depth += 1;
            let i = self.depth;
            self.joins.push_str(&format!(
                " JOIN ({edges} e{i} JOIN {schema}.graph_nodes n{i}
                  ON n{i}.id=e{i}.{dst} AND n{i}.visible=1)
                  ON e{i}.{src}=n{prev}.id AND e{i}.visible=1"
            ));
        }
        if let Some(index) = repeated {
            self.joins.push_str(&format!(" AND n{end}.id=n{index}.id"));
        }
        Ok(())
    }

    // The entire visible right-hand match is nullable. Filtering rows after
    // the join would drop unmatched source nodes. Test the whole match while
    // joining the edge: SQLite materializes a parenthesized LEFT JOIN operand
    // for the entire graph. The inner n{i} deliberately shadows the outer one.
    // ponytail: an undirected optional step still scans every edge, because its
    // UNION ALL cannot use the anchor. Split the orientations if that matters.
    fn optional_step(
        &mut self,
        edges: &str,
        src: &str,
        dst: &str,
        repeated: Option<usize>,
        filter: Option<&Predicate>,
    ) -> Result<()> {
        let prev = self.depth;
        self.depth += 1;
        let i = self.depth;
        let schema = self.schema;
        let mut matched = format!("n{i}.id=e{i}.{dst} AND n{i}.visible=1");
        if let Some(index) = repeated {
            matched.push_str(&format!(" AND n{i}.id=n{index}.id"));
        }
        if let Some(pred) = filter {
            matched.push_str(" AND ");
            matched.push_str(&self.predicate(pred)?);
        }
        self.joins.push_str(&format!(
            " LEFT JOIN {edges} e{i} ON e{i}.{src}=n{prev}.id AND e{i}.visible=1
               AND EXISTS(SELECT 1 FROM {schema}.graph_nodes n{i} WHERE {matched})
              LEFT JOIN {schema}.graph_nodes n{i} ON n{i}.id=e{i}.{dst}"
        ));
        Ok(())
    }

    fn project(&mut self, read: &Read, condition: &str) -> Result<Vec<Column>> {
        let mut columns = Vec::new();
        let mut names = HashSet::new();
        let mut select = Vec::new();
        let mut groups = Vec::new();
        for (expr, alias) in &read.columns {
            if alias.as_ref().is_some_and(|s| !parse::identifier(s)) {
                return Err(invalid("invalid projection alias"));
            }
            let name = alias.clone().unwrap_or_else(|| expr.name());
            if !names.insert(name.clone()) {
                return Err(invalid("duplicate projection name"));
            }
            let scalar = self.expression(expr)?;
            if !matches!(expr, Expr::Count(_) | Expr::CountField(..)) {
                groups.push((columns.len() + 1).to_string());
            }
            self.plan.types.push((scalar.kind, scalar.nullable));
            select.push(scalar.sql);
            columns.push(Column {
                name,
                kind: scalar.kind,
                nullable: scalar.nullable,
            });
        }
        let distinct = if read.distinct { "DISTINCT " } else { "" };
        let mut sql = format!(
            "SELECT {distinct}{} FROM {}.graph_nodes n0{} WHERE n0.visible=1{condition}",
            select.join(","),
            self.schema,
            self.joins
        );
        if !groups.is_empty() && groups.len() != columns.len() {
            sql.push_str(&format!(" GROUP BY {}", groups.join(",")));
        }
        self.order_and_page(read, &columns, &mut sql)?;
        self.plan.sql = sql;
        Ok(columns)
    }

    fn order_and_page(&mut self, read: &Read, columns: &[Column], sql: &mut String) -> Result<()> {
        for (i, (key, desc)) in read.order.iter().enumerate() {
            let mut matches =
                read.columns
                    .iter()
                    .enumerate()
                    .filter(|(_, (expr, alias))| match key {
                        SortKey::Expr(e) => expr == e,
                        SortKey::Alias(name) => alias.as_ref() == Some(name),
                    });
            let Some((index, _)) = matches.next() else {
                return Err(invalid("ORDER BY requires a projected key"));
            };
            if matches.next().is_some() || columns[index].kind == Kind::EdgeIds {
                return Err(invalid("ambiguous or unsupported sort key"));
            }
            sql.push_str(if i == 0 { " ORDER BY " } else { "," });
            sql.push_str(&(index + 1).to_string());
            sql.push_str(if *desc {
                " DESC NULLS FIRST"
            } else {
                " ASC NULLS LAST"
            });
        }
        if read.limit.is_some() || read.skip > 0 {
            let limit = self.parameter(SqlValue::Integer(read.limit.map(i64::from).unwrap_or(-1)));
            let skip = self.parameter(SqlValue::Integer(read.skip.into()));
            sql.push_str(&format!(" LIMIT {limit} OFFSET {skip}"));
        }
        Ok(())
    }
}

impl Expr {
    fn name(&self) -> String {
        match self {
            Self::Field(v, f) => format!("{v}.{f}"),
            Self::Count(var) => format!("count({})", var.as_deref().unwrap_or("*")),
            Self::CountField(v, f) => format!("count({v}.{f})"),
            Self::RelIds(p, f) => format!("properties(rels({p}),'{f}')"),
            Self::Cosine(v, f, p) => format!("array_cosine_similarity({v}.{f},${p})"),
        }
    }
}

impl Read {
    fn check_shape(&self) -> Result<()> {
        if self.columns.is_empty()
            || self.columns.len() > 64
            || self.order.len() > 64
            || self.steps.len() > 4
        {
            return Err(invalid("expected 1–64 fields and up to four pattern steps"));
        }
        if self.optional.is_some() && (!self.steps.is_empty() || self.path.is_some()) {
            return Err(invalid("optional match requires a single start node"));
        }
        Ok(())
    }
}

impl GraphRead<'_> {
    /// Resolve all names, parameters, types and permissions before streaming.
    pub fn bind(&self, read: Read, params: &Value) -> Result<CheckedRead<'_>> {
        self.bind_with_properties(read, params, &[])
    }

    /// The host owns the typed property mapping and the PROPERTIES table.
    pub fn bind_with_properties(
        &self,
        read: Read,
        params: &Value,
        properties: &[Property<'_>],
    ) -> Result<CheckedRead<'_>> {
        self.bind_scope(read, params, properties, false)
    }

    // Only a trusted application session can select its private projection.
    pub(in crate::graph) fn bind_scope(
        &self,
        read: Read,
        params: &Value,
        properties: &[Property<'_>],
        application: bool,
    ) -> Result<CheckedRead<'_>> {
        let schema = if application { "temp" } else { "main" };
        read.check_shape()?;
        let db = self.db()?;
        let plan = db
            .query_row(
                &format!("SELECT graph,generation,node_type,edge_type,key_kind FROM {schema}.graph_catalog"),
                [],
                |r| {
                    Ok(Plan {
                        graph: r.get(0)?,
                        generation: r.get(1)?,
                        node_type: r.get(2)?,
                        edge_type: r.get(3)?,
                        key: if r.get::<_, String>(4)? == "integer" {
                            Kind::Integer
                        } else {
                            Kind::Text
                        },
                        sql: String::new(),
                        values: vec![],
                        types: vec![],
                    })
                },
            )
            .map_err(sql)?;
        if read.node_type != plan.node_type {
            return Err(invalid("unknown graph node type"));
        }
        let params = params
            .as_object()
            .ok_or_else(|| invalid("expected named graph parameters"))?;
        let mut binder = Binder {
            schema,
            properties,
            db,
            plan,
            slots: HashMap::new(),
            params,
            used: HashSet::new(),
            joins: String::new(),
            depth: 0,
            score_checked: false,
        };
        binder.insert(&read.start, Slot::Node(0), false)?;
        if let Some(path) = &read.path {
            binder.insert(path, Slot::Path, false)?;
        }
        for step in &read.steps {
            binder.step(step, false, None)?;
        }
        let condition = match &read.filter {
            Some(pred) => format!(" AND {}", binder.predicate(pred)?),
            None => String::new(),
        };
        if let Some((step, filter)) = &read.optional {
            binder.step(step, true, filter.as_ref())?;
        }
        let columns = binder.project(&read, &condition)?;
        if binder.used.len() != params.len() {
            return Err(invalid("unexpected graph parameter"));
        }
        Ok(CheckedRead {
            graph: self,
            plan: binder.plan,
            columns,
        })
    }
}
