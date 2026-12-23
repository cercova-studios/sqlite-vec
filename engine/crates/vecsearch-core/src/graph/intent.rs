//! Normalize evaluation tool names before reading a single admitted snapshot.
//! Citations identify visible records within this graph generation only.
use super::{
    evidence::Coverage,
    invalid,
    read::{GraphRead, Key},
    runtime::Meter,
    sql,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet, VecDeque};
use vecsearch_dsl::DslError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Intent {
    Find {
        id: Key,
    },
    Neighbors {
        id: Key,
    },
    Path {
        id: Key,
        to: Key,
    },
    Impact {
        id: Key,
    },
    Verify {
        id: Key,
        to: Key,
        via: Key,
    },
    Fetch {
        #[serde(rename = "ref")]
        reference: Key,
    },
}

impl Intent {
    pub fn resolve(tool: &str, mut args: Value) -> Result<Self, DslError> {
        let fields = args
            .as_object_mut()
            .ok_or_else(|| invalid("expected an argument object"))?;
        match tool {
            "query" => (),
            "explore"
                if matches!(
                    fields.get("op").and_then(Value::as_str),
                    Some("neighbors" | "path" | "impact")
                ) => {}
            "explore" => return Err(invalid("unsupported exploration")),
            _ if !fields.contains_key("op") => {
                fields.insert("op".into(), json!(tool));
            }
            _ => return Err(invalid("unexpected operation")),
        }
        serde_json::from_value(args).map_err(invalid)
    }
}

#[derive(Serialize)]
struct Step {
    src: Key,
    edge: i64,
    dst: Key,
}

struct Probe<'a> {
    db: &'a rusqlite::Connection,
    meter: &'a Meter,
    observed: Option<&'a HashSet<i64>>,
}

impl Probe<'_> {
    fn verify(&self, id: &Key, to: &Key, via: &Key, coverage: Coverage) -> Result<Value, DslError> {
        let bypass = self.search(id, Some(to), Some(via))?;
        Ok(if bypass.is_some() || coverage != Coverage::Complete {
            json!({"verdict":if bypass.is_some() {"false"} else {"unknown"},"bypass":bypass})
        } else if let Some(route) = self.search(id, Some(to), None)? {
            json!({"verdict":"true","bypass":null,"route":route})
        } else {
            json!({"verdict":"not_applicable","bypass":null})
        })
    }

    fn expand(
        &self,
        start: &Key,
        reverse: bool,
        mut visit: impl FnMut(Step) -> Result<bool, DslError>,
    ) -> Result<(), DslError> {
        self.meter.charge(1)?;
        let mut statement = self
            .db
            .prepare_cached(if reverse {
                "SELECT e.id,e.src FROM main.graph_edges e JOIN main.graph_nodes n ON n.id=e.src
             WHERE e.dst=? AND e.visible=1 AND n.visible=1 ORDER BY e.src,e.id"
            } else {
                "SELECT e.id,e.dst FROM main.graph_edges e JOIN main.graph_nodes n ON n.id=e.dst
             WHERE e.src=? AND e.visible=1 AND n.visible=1 ORDER BY e.dst,e.id"
            })
            .map_err(sql)?;
        let mut rows = statement.query([start]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            self.meter.charge(1)?;
            let edge = row.get(0).map_err(sql)?;
            if self.observed.is_some_and(|set| !set.contains(&edge)) {
                continue;
            }
            let other = row.get(1).map_err(sql)?;
            let (src, dst) = if reverse {
                (other, start.clone())
            } else {
                (start.clone(), other)
            };
            if !visit(Step { src, edge, dst })? {
                break;
            }
        }
        Ok(())
    }

    // For impact, emit one discovery edge per caller. For a route, retain one
    // predecessor per key and reconstruct only the requested shortest witness.
    fn search(
        &self,
        start: &Key,
        target: Option<&Key>,
        avoid: Option<&Key>,
    ) -> Result<Option<Vec<Step>>, DslError> {
        if avoid == Some(start) {
            return Ok(None);
        }
        let reverse = target.is_none();
        let mut queue = VecDeque::from([start.clone()]);
        let mut seen = BTreeMap::from([(start.clone(), None)]);
        while let Some(id) = queue.pop_front() {
            if target == Some(&id) {
                break;
            }
            self.expand(&id, reverse, |step| {
                let next = if reverse { &step.src } else { &step.dst };
                if Some(next) != avoid && !seen.contains_key(next) {
                    if reverse {
                        self.check_steps(seen.len())?;
                    }
                    let found = target == Some(next);
                    queue.push_back(next.clone());
                    seen.insert(next.clone(), Some(step));
                    return Ok(!found);
                }
                Ok(true)
            })?;
            if target.is_some_and(|end| seen.contains_key(end)) {
                break;
            }
        }
        let Some(end) = target else {
            return Ok(Some(seen.into_values().flatten().collect()));
        };
        if !seen.contains_key(end) {
            return Ok(None);
        }
        let mut path = vec![];
        let mut cursor = end.clone();
        while let Some(Some(step)) = seen.remove(&cursor) {
            self.meter.charge(1)?;
            self.check_steps(path.len() + 1)?;
            cursor = step.src.clone();
            path.push(step);
        }
        path.reverse();
        Ok(Some(path))
    }

    // Even a one-digit edge and endpoints require 26 bytes. Refuse a
    // provably oversized witness before building the output JSON tree.
    fn check_steps(&self, count: usize) -> Result<(), DslError> {
        if count > self.meter.bytes() / 26 {
            return Err(DslError::GraphLimit("output_limit"));
        }
        Ok(())
    }
}

impl GraphRead<'_> {
    /// None means a required endpoint is unavailable. A missing counterexample
    /// cannot establish a universal claim without an ingestion coverage proof.
    pub fn answer(&self, intent: &Intent, meter: &Meter) -> Result<Option<Value>, DslError> {
        self.answer_with_coverage(intent, meter, Coverage::Unknown)
    }

    /// Coverage is an independent assertion from the host for this exact
    /// snapshot, node and edge domain. It is never inferred from execution.
    pub fn answer_with_coverage(
        &self,
        intent: &Intent,
        meter: &Meter,
        coverage: Coverage,
    ) -> Result<Option<Value>, DslError> {
        self.answer_observed(intent, meter, coverage, None)
    }

    /// Restrict traversal to independently validated edge IDs. The caller
    /// must downgrade coverage if any eligible record failed validation.
    pub fn answer_observed(
        &self,
        intent: &Intent,
        meter: &Meter,
        coverage: Coverage,
        observed: Option<&HashSet<i64>>,
    ) -> Result<Option<Value>, DslError> {
        use Intent::*;
        let keys = match intent {
            Find { id } | Neighbors { id } | Impact { id } | Fetch { reference: id } => vec![id],
            Path { id, to } => vec![id, to],
            Verify { id, to, via } => vec![id, to, via],
        };
        let db = self.db()?;
        for key in keys {
            meter.charge(1)?;
            if !self
                .connection(key)?
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM main.graph_nodes WHERE visible=1 AND id=?)",
                    [key],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(sql)?
            {
                return Ok(None);
            }
        }
        let probe = Probe {
            db,
            meter,
            observed,
        };
        let evidence = match intent {
            Find { id } => json!({"id":id}),
            Fetch { reference } => {
                let value: Option<String> = db
                    .query_row(
                        "SELECT property FROM main.graph_nodes WHERE visible=1 AND id=?",
                        [reference],
                        |r| r.get(0),
                    )
                    .map_err(sql)?;
                json!({"id":reference,"property":value})
            }
            Neighbors { id } => {
                let mut edges = Vec::new();
                probe.expand(id, false, |step| {
                    probe.check_steps(edges.len() + 1)?;
                    edges.push(step);
                    Ok(true)
                })?;
                json!({"edges":edges})
            }
            Impact { id } => json!({"tree":probe.search(id,None,None)?}),
            Path { id, to } => json!({"route":probe.search(id,Some(to),None)?}),
            Verify { id, to, via } => probe.verify(id, to, via, coverage)?,
        };
        let scope = db
            .query_row(
                "SELECT graph,generation,node_type,edge_type FROM main.graph_catalog",
                [],
                |r| {
                    Ok(json!({
                        "graph":r.get::<_,String>(0)?,"generation":r.get::<_,i64>(1)?,
                        "node_type":r.get::<_,String>(2)?,"edge_type":r.get::<_,String>(3)?
                    }))
                },
            )
            .map_err(sql)?;
        meter.check()?;
        Ok(Some(
            json!({"scope":scope,"request":intent,"time":null,"coverage":coverage,"exact_in_snapshot":true,"evidence":evidence}),
        ))
    }
}
