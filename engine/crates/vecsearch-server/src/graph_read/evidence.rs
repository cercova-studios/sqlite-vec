//! Recompute a cited claim in one newly authorized read. A digest checks
//! equality, never permission. No client-provided cursor or coverage is used.
use super::Failure;
use crate::citation::{digest, valid_span};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use vecsearch_core::graph::{
    evidence::Coverage,
    intent::Intent,
    read::{GraphRead, Key, Scope},
    runtime::{Meter, Records},
};

/// Charge each fragment before hashing. Never build a second serialized
/// graph just to bind a citation to the contents of its snapshot.
struct Seal<'a>(&'a Meter, Sha256);
impl Write for Seal<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .charge(bytes.len() as u64)
            .map_err(io::Error::other)?;
        self.1.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Deserialize, Default, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum View {
    #[default]
    Compact,
    Expanded,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Label {
    id: i64,
    name: String,
    zone: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Span {
    edge: i64,
    revision: String,
    start: usize,
    end: usize,
    sha256: String,
    body: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    revision: String,
    #[serde(default)]
    coverage: Coverage,
    #[serde(default)]
    gap: bool,
    #[serde(default)]
    spans: Vec<Span>,
    #[serde(default)]
    labels: Vec<Label>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Citation {
    request: Intent,
    check: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Named {
    name: String,
    zone: Option<String>,
}

pub(super) struct Evaluation<'a> {
    graph: &'a GraphRead<'a>,
    meter: &'a Meter,
    node_type: &'a str,
    nodes: &'a [i64],
    digest: String,
    coverage: Coverage,
    gap: bool,
    labels: HashMap<i64, Label>,
    spans: HashMap<i64, Span>,
    observed: Option<HashSet<i64>>,
}

impl<'a> Evaluation<'a> {
    pub(super) fn new(
        graph: &'a GraphRead<'a>,
        scope: Scope<'a>,
        records: Records<'a>,
        meter: &'a Meter,
    ) -> Result<Self, Failure> {
        let mut seal = Seal(meter, Sha256::new());
        if serde_json::to_writer(&mut seal, &records).is_err() {
            meter.check()?;
            return Err(Failure::Unavailable);
        }
        let mut checked = Self {
            graph,
            meter,
            node_type: scope.node_type,
            nodes: records.nodes,
            digest: format!("{:x}", seal.1.finalize()),
            coverage: Coverage::Unknown,
            gap: false,
            labels: HashMap::new(),
            spans: HashMap::new(),
            observed: None,
        };
        if let Some(data) = records.evidence {
            let metadata = Metadata::deserialize(data).map_err(|_| Failure::Unavailable)?;
            checked.admit(metadata, records.edges, scope.edge_type)?;
        }
        Ok(checked)
    }

    fn admit(
        &mut self,
        metadata: Metadata,
        edges: &[[i64; 3]],
        edge_type: &str,
    ) -> Result<(), Failure> {
        let nodes: HashSet<_> = self.nodes.iter().copied().collect();
        let Metadata {
            revision,
            coverage,
            gap,
            spans,
            labels,
        } = metadata;
        if revision.trim().is_empty() || spans.len() > edges.len() || labels.len() > nodes.len() {
            return Err(Failure::Unavailable);
        }
        self.admit_labels(&nodes, labels)?;
        self.admit_sources(edges, edge_type, revision, spans)?;
        self.gap |= gap;
        self.coverage = if self.gap && coverage == Coverage::Complete {
            Coverage::Partial
        } else {
            coverage
        };
        Ok(())
    }

    fn admit_labels(&mut self, nodes: &HashSet<i64>, labels: Vec<Label>) -> Result<(), Failure> {
        for label in labels {
            self.meter.charge(1)?;
            if !nodes.contains(&label.id)
                || label.name.is_empty()
                || label.name.len() > 128
                || label.zone.len() > 128
                || self.labels.insert(label.id, label).is_some()
            {
                return Err(Failure::Unavailable);
            }
        }
        Ok(())
    }

    fn admit_sources(
        &mut self,
        edges: &[[i64; 3]],
        edge_type: &str,
        revision: String,
        spans: Vec<Span>,
    ) -> Result<(), Failure> {
        for span in spans {
            self.meter.charge(1)?;
            if self.spans.insert(span.edge, span).is_some() {
                return Err(Failure::Unavailable);
            }
        }
        let mut observed = HashSet::new();
        for [edge, src, dst] in edges {
            self.meter.charge(1)?;
            let Some(span) = self.spans.get(edge) else {
                continue;
            };
            if span.revision == revision
                && valid_span(&span.body, span.start, span.end, &span.sha256)
                && span.body == format!("{edge} {src} {edge_type} {dst}\n")
            {
                observed.insert(*edge);
            }
        }
        self.gap = observed.len() != edges.len();
        // Without any source records there is nothing to check edges against.
        // Keep the imported graph visible and report the gap.
        self.observed = (!self.spans.is_empty()).then_some(observed);
        Ok(())
    }

    fn node(&self, id: i64) -> Value {
        self.labels
            .get(&id)
            .map(|label| json!(label))
            .unwrap_or_else(|| json!({"id":id,"type":self.node_type}))
    }

    fn find(&self, args: Value) -> Result<Intent, Failure> {
        let filter = if args == json!({"type":self.node_type}) {
            None
        } else {
            Some(serde_json::from_value::<Named>(args).map_err(|_| Failure::Invalid)?)
        };
        let mut ids = vec![];
        for &id in self.nodes {
            self.meter.charge(1)?;
            if let Some(f) = &filter {
                let Some(label) = self.labels.get(&id) else {
                    continue;
                };
                if label.name != f.name || f.zone.as_ref().is_some_and(|z| *z != label.zone) {
                    continue;
                }
            }
            ids.push(id);
            if ids.len() == 6 {
                break;
            }
        }
        match ids.as_slice() {
            [] => Err(Failure::Empty),
            [id] => Ok(Intent::Find {
                id: Key::Integer(*id),
            }),
            _ => Err(Failure::Candidates(
                ids.iter().take(5).map(|id| self.node(*id)).collect(),
                ids.len() > 5,
            )),
        }
    }

    fn resolve(&self, tool: &str, mut args: Value) -> Result<(Intent, Option<String>), Failure> {
        let name = if tool == "query" {
            args.as_object_mut()
                .and_then(|fields| fields.remove("op"))
                .ok_or(Failure::Invalid)?
        } else {
            json!(tool)
        };
        let op = name.as_str().ok_or(Failure::Invalid)?;
        if tool == "query" && matches!(op, "query" | "explore") {
            return Err(Failure::Invalid);
        }
        if op == "find" && args.get("id").is_none() {
            return Ok((self.find(args)?, None));
        }
        if op == "fetch" && args["ref"].is_object() {
            if args.as_object().map(|obj| obj.len()) != Some(1) {
                return Err(Failure::Invalid);
            }
            let reference: Citation =
                serde_json::from_value(args["ref"].take()).map_err(|_| Failure::Invalid)?;
            return Ok((reference.request, Some(reference.check)));
        }
        Ok((Intent::resolve(op, args)?, None))
    }

    fn sources(&self, evidence: &Value, expanded: bool) -> Vec<Value> {
        let mut sources = vec![];
        for field in ["route", "bypass", "edges", "tree"] {
            if let Some(steps) = evidence[field].as_array() {
                for step in steps {
                    if let Some(span) = step["edge"].as_i64().and_then(|edge| self.spans.get(&edge))
                    {
                        let mut locator = json!(span);
                        if !expanded {
                            locator.as_object_mut().unwrap().remove("body");
                        }
                        sources.push(locator);
                    }
                }
            }
        }
        sources
    }

    pub(super) fn answer(
        &self,
        tool: String,
        args: Value,
        view: View,
        context: bool,
    ) -> Result<Value, Failure> {
        let (intent, expected) = self.resolve(&tool, args)?;
        let missing = match intent {
            Intent::Fetch { .. } | Intent::Verify { .. } => Failure::Unavailable,
            _ => Failure::Empty,
        };
        let mut result = self
            .graph
            .answer_observed(&intent, self.meter, self.coverage, self.observed.as_ref())?
            .ok_or(missing)?;
        let check = digest(&json!(["graph-evidence-v1", self.digest, &result]).to_string());
        if expected.as_ref().is_some_and(|given| *given != check) {
            return Err(Failure::Stale);
        }
        let expanded = view == View::Expanded || expected.is_some();
        let sources = self.sources(&result["evidence"], expanded);
        let mut omitted = vec![];
        if !expanded && !sources.is_empty() {
            omitted.push("source_bodies")
        }
        result["sources"] = Value::Array(sources);
        result["citation"] = json!({"request":intent,"check":check});
        result["checked"] = json!(true);
        result["freshness"] = json!("snapshot");
        result["execution"] = json!("complete");
        result["reason"] = json!(match result["evidence"]["verdict"].as_str() {
            Some("true") => "nonempty_complete_scope_no_bypass",
            Some("false") => "observed_bypass",
            Some("not_applicable") => "complete_scope_no_route",
            Some("unknown") => "insufficient_coverage",
            _ if self.gap && nothing_found(&result["evidence"]) => "insufficient_coverage",
            _ => "observed_records",
        });
        result["gap"] = json!(self.gap);
        result["clipped"] = json!(false);
        result["omitted"] = json!(omitted);
        if let Some(id) = result["evidence"]["id"].as_i64() {
            result["node"] = self.node(id)
        }
        if context {
            self.add_context(&mut result)?;
        }
        Ok(result)
    }

    fn add_context(&self, result: &mut Value) -> Result<(), Failure> {
        let id = result["request"]["id"]
            .as_i64()
            .or_else(|| result["request"]["ref"].as_i64())
            .ok_or(Failure::Invalid)?;
        let neighbors = Intent::Neighbors {
            id: Key::Integer(id),
        };
        match self.graph.answer_observed(
            &neighbors,
            self.meter,
            self.coverage,
            self.observed.as_ref(),
        ) {
            Ok(Some(data)) => result["context"] = data["evidence"].clone(),
            Ok(None) => return Err(Failure::Unavailable),
            Err(vecsearch_dsl::DslError::GraphLimit("output_limit")) => {
                result["clipped"] = json!(true);
                result["omitted"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!("context"));
            }
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

fn nothing_found(evidence: &Value) -> bool {
    evidence.get("route").is_some_and(Value::is_null)
        || ["edges", "tree"]
            .iter()
            .any(|field| evidence[field].as_array().is_some_and(Vec::is_empty))
}

/// Only optional details may be clipped. Preserve the claim, checked
/// witness and exact citation. A smaller envelope still goes through Wire.
pub(super) fn without_details(result: &Value) -> Option<Value> {
    let sources = result.get("sources")?.as_array()?;
    let bodies = sources.first().is_some_and(|s| s.get("body").is_some());
    if !bodies && result.get("context").is_none() {
        return None;
    }
    let mut reduced = result.clone();
    if reduced.as_object_mut()?.remove("context").is_some() {
        reduced["omitted"].as_array_mut()?.push(json!("context"));
    }
    if bodies {
        for span in reduced["sources"].as_array_mut()? {
            span.as_object_mut()?.remove("body");
        }
        reduced["omitted"]
            .as_array_mut()?
            .push(json!("source_bodies"));
    }
    reduced["clipped"] = json!(true);
    Some(reduced)
}
