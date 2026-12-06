use super::{
    Adapter, Corpus, DATABASE_BYTES, OUTPUT_BYTES, Result, identifier, reject,
};
use rusqlite::named_params;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};

const MAX_CANDIDATES: i64 = 4096;
const MAX_SEARCH_LIMIT: i64 = 100;
const MAX_EXPAND_DEPTH: i64 = 8;
const MAX_EXPAND_LIMIT: i64 = 100;
const MAX_EXPAND_SEEDS: usize = 64;
const MAX_GRAPH_EDGES: i64 = 20000;
const MAX_FETCH_LIMIT: usize = 64;
const ALLOWED_FETCH_FIELDS: [&str; 7] = [
    "id",
    "document_id",
    "body",
    "source_id",
    "start_ms",
    "end_ms",
    "span",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryRequest {
    search: SearchRequest,
    #[serde(default)]
    expand: Option<ExpandRequest>,
    #[serde(default)]
    fetch: Option<FetchRequest>,
    #[serde(default)]
    explain: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchRequest {
    #[serde(default = "default_mode")]
    mode: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    vector: Option<Vec<f64>>,
    #[serde(default)]
    embedding_id: Option<i64>,
    #[serde(default = "default_candidates")]
    candidates: i64,
    #[serde(default = "default_search_limit")]
    limit: i64,
    #[serde(default = "default_true")]
    exact: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpandRequest {
    #[serde(default = "default_depth")]
    depth: i64,
    #[serde(default = "default_expand_limit")]
    limit: i64,
    #[serde(default = "default_direction")]
    direction: String,
    #[serde(default = "default_max_edges")]
    max_edges: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchRequest {
    #[serde(default)]
    targets: Option<String>,
    #[serde(default = "default_fetch_fields")]
    fields: Vec<String>,
    #[serde(default = "default_fetch_limit")]
    limit: usize,
}

fn default_mode() -> String {
    "hybrid".to_owned()
}
fn default_candidates() -> i64 {
    50
}
fn default_search_limit() -> i64 {
    10
}
fn default_true() -> bool {
    true
}
fn default_depth() -> i64 {
    1
}
fn default_expand_limit() -> i64 {
    50
}
fn default_direction() -> String {
    "out".to_owned()
}
fn default_max_edges() -> i64 {
    MAX_GRAPH_EDGES
}
fn default_fetch_fields() -> Vec<String> {
    vec!["id".to_owned(), "body".to_owned(), "source_id".to_owned()]
}
fn default_fetch_limit() -> usize {
    MAX_FETCH_LIMIT
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchMode {
    Lexical,
    Dense,
    Hybrid,
}

impl SearchMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Lexical => "lexical",
            Self::Dense => "dense",
            Self::Hybrid => "hybrid",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FetchTargets {
    Search,
    Expand,
    All,
}

/// Private execution plan compiled from a validated `QueryRequest` and host
/// `Corpus` configuration before any SQL runs.
struct QueryPlan<'a> {
    corpus_name: &'a str,
    corpus: &'a Corpus,
    search: SearchPlan,
    expand: Option<ExpandPlan>,
    fetch: Option<FetchPlan>,
    explain: bool,
}

struct SearchPlan {
    mode: SearchMode,
    text: Option<String>,
    vector_arg: Option<Value>,
    embedding_id: Option<i64>,
    candidates: i64,
    limit: usize,
}

struct ExpandPlan {
    depth: i64,
    limit: usize,
    max_edges: i64,
}

struct FetchPlan {
    targets: FetchTargets,
    fields: Vec<String>,
    limit: usize,
    uses_source_spans: bool,
}

impl<'a> QueryPlan<'a> {
    fn compile(corpus_name: &'a str, corpus: &'a Corpus, args: &Map<String, Value>) -> Result<Self> {
        let req: QueryRequest = serde_json::from_value(Value::Object(args.clone()))
            .map_err(|e| reject("invalid_input", format!("invalid composed query: {e}")))?;

        let search = Self::compile_search(corpus, req.search)?;
        let expand = match req.expand {
            Some(exp) => Some(Self::compile_expand(&search, exp)?),
            None => None,
        };
        let fetch = match req.fetch {
            Some(f) => Some(Self::compile_fetch(corpus, expand.is_some(), f)?),
            None => None,
        };

        Ok(Self {
            corpus_name,
            corpus,
            search,
            expand,
            fetch,
            explain: req.explain,
        })
    }

    fn compile_search(corpus: &Corpus, s: SearchRequest) -> Result<SearchPlan> {
        if !s.exact {
            return Err(reject(
                "unsupported",
                "approximate search mode is not supported on this corpus; set exact=true",
            ));
        }
        let mode = match s.mode.as_str() {
            "lexical" => SearchMode::Lexical,
            "dense" => SearchMode::Dense,
            "hybrid" => SearchMode::Hybrid,
            _ => {
                return Err(reject(
                    "invalid_input",
                    "search.mode must be lexical, dense or hybrid",
                ));
            }
        };
        if !(1..=MAX_CANDIDATES).contains(&s.candidates) {
            return Err(reject(
                "invalid_input",
                format!("search.candidates must be an integer in [1, {MAX_CANDIDATES}]"),
            ));
        }
        if !(1..=MAX_SEARCH_LIMIT).contains(&s.limit) {
            return Err(reject(
                "invalid_input",
                format!("search.limit must be an integer in [1, {MAX_SEARCH_LIMIT}]"),
            ));
        }

        if mode != SearchMode::Lexical {
            if s.vector.is_some() == s.embedding_id.is_some() {
                return Err(reject(
                    "invalid_input",
                    "supply exactly one of search.vector or search.embedding_id",
                ));
            }
            if let Some(vec) = &s.vector {
                if vec.len() != corpus.dimensions {
                    return Err(reject(
                        "invalid_vector",
                        "vector length must match configured dimensions",
                    ));
                }
                if vec.iter().any(|n| !n.is_finite() || n.abs() > 1e10) {
                    return Err(reject(
                        "invalid_vector",
                        "vector coordinates must be finite numbers with magnitude <= 1e10",
                    ));
                }
            }
        } else if s.vector.is_some() || s.embedding_id.is_some() {
            return Err(reject(
                "invalid_input",
                "lexical mode does not accept search.vector or search.embedding_id",
            ));
        }

        if mode != SearchMode::Dense {
            let text = s
                .text
                .as_deref()
                .filter(|t| !t.is_empty() && t.chars().count() <= 2048)
                .ok_or_else(|| {
                    reject(
                        "invalid_input",
                        "search.text must contain 1 to 2048 characters of FTS5 query syntax",
                    )
                })?;
            let _ = text;
        } else if s.text.is_some() {
            return Err(reject(
                "invalid_input",
                "dense mode does not accept search.text",
            ));
        }

        Ok(SearchPlan {
            mode,
            text: s.text,
            vector_arg: s.vector.map(|v| json!(v)),
            embedding_id: s.embedding_id,
            candidates: s.candidates,
            limit: s.limit as usize,
        })
    }

    fn compile_expand(search: &SearchPlan, exp: ExpandRequest) -> Result<ExpandPlan> {
        if exp.direction != "out" {
            return Err(reject(
                "unsupported",
                "expand.direction supports only \"out\"",
            ));
        }
        if !(0..=MAX_EXPAND_DEPTH).contains(&exp.depth) {
            return Err(reject(
                "invalid_input",
                format!("expand.depth must be an integer in [0, {MAX_EXPAND_DEPTH}]"),
            ));
        }
        if !(1..=MAX_EXPAND_LIMIT).contains(&exp.limit) {
            return Err(reject(
                "invalid_input",
                format!("expand.limit must be an integer in [1, {MAX_EXPAND_LIMIT}]"),
            ));
        }
        if !(1..=MAX_GRAPH_EDGES).contains(&exp.max_edges) {
            return Err(reject(
                "invalid_input",
                format!("expand.max_edges must be an integer in [1, {MAX_GRAPH_EDGES}]"),
            ));
        }
        if search.limit > MAX_EXPAND_SEEDS {
            return Err(reject(
                "invalid_input",
                format!("search.limit cannot exceed {MAX_EXPAND_SEEDS} when expand is enabled"),
            ));
        }
        Ok(ExpandPlan {
            depth: exp.depth,
            limit: exp.limit as usize,
            max_edges: exp.max_edges,
        })
    }

    fn compile_fetch(corpus: &Corpus, has_expand: bool, f: FetchRequest) -> Result<FetchPlan> {
        let targets = match f.targets.as_deref() {
            None => {
                if has_expand {
                    FetchTargets::All
                } else {
                    FetchTargets::Search
                }
            }
            Some("search") => FetchTargets::Search,
            Some("expand") => {
                if !has_expand {
                    return Err(reject(
                        "invalid_input",
                        "fetch.targets=\"expand\" requires expand",
                    ));
                }
                FetchTargets::Expand
            }
            Some("all") => FetchTargets::All,
            Some(_) => {
                return Err(reject(
                    "invalid_input",
                    "fetch.targets must be search, expand or all",
                ));
            }
        };
        if !(1..=MAX_FETCH_LIMIT).contains(&f.limit) {
            return Err(reject(
                "invalid_input",
                format!("fetch.limit must be an integer in [1, {MAX_FETCH_LIMIT}]"),
            ));
        }
        if f.fields.is_empty() {
            return Err(reject(
                "invalid_input",
                "fetch.fields must contain at least one field",
            ));
        }
        let mut seen = HashSet::new();
        for field in &f.fields {
            if !ALLOWED_FETCH_FIELDS.contains(&field.as_str()) {
                return Err(reject(
                    "invalid_input",
                    format!("unsupported fetch field: {field}"),
                ));
            }
            if !seen.insert(field.as_str()) {
                return Err(reject(
                    "invalid_input",
                    format!("duplicate fetch field: {field}"),
                ));
            }
            if field == "span" && corpus.source_spans.is_none() {
                return Err(reject(
                    "unsupported",
                    "fetch field \"span\" requires source_spans on this corpus",
                ));
            }
        }
        let uses_source_spans =
            corpus.source_spans.is_some() && seen.iter().any(|k| *k == "span" || *k == "body");
        Ok(FetchPlan {
            targets,
            fields: f.fields,
            limit: f.limit,
            uses_source_spans,
        })
    }

    fn explain_json(&self, fallbacks: &[&str]) -> Value {
        let mut operators = vec!["search"];
        if self.expand.is_some() {
            operators.push("expand");
        }
        if self.fetch.is_some() {
            operators.push("fetch");
        }

        let mut filter_placement = Map::new();
        filter_placement.insert(
            "corpus_scope".to_owned(),
            json!("tenant_and_as_of_in_eligible_cte"),
        );
        if self.search.mode != SearchMode::Lexical {
            filter_placement.insert("vector".to_owned(), json!("rowid_in_eligible_cte"));
        }
        if self.search.mode != SearchMode::Dense {
            filter_placement.insert("keyword".to_owned(), json!("exists_in_eligible_cte"));
        }
        if self.expand.is_some() {
            filter_placement.insert("graph".to_owned(), json!("all_endpoints_in_eligible_cte"));
        }
        if self.fetch.is_some() {
            filter_placement.insert("fetch".to_owned(), json!("id_in_eligible_cte"));
        }

        let search_path = match self.search.mode {
            SearchMode::Lexical => "fts5_bm25",
            SearchMode::Dense => "exhaustive_scalar_l2",
            SearchMode::Hybrid => "rrf_60(exhaustive_scalar_l2, fts5_bm25)",
        };
        let mut access_paths = json!({ "search": search_path });
        if self.expand.is_some() {
            access_paths["expand"] = json!("graph_bfs_distinct_min_hops");
        }
        if let Some(fetch) = &self.fetch {
            access_paths["fetch"] = json!(if fetch.uses_source_spans {
                "same_snapshot_span_sha256_verify"
            } else {
                "same_snapshot_document_lookup"
            });
        }

        let mut budgets = json!({
            "candidates": self.search.candidates,
            "search_limit": self.search.limit,
            "database_bytes": DATABASE_BYTES,
            "output_bytes": OUTPUT_BYTES,
        });
        if let Some(exp) = &self.expand {
            budgets["expand_depth"] = json!(exp.depth);
            budgets["expand_limit"] = json!(exp.limit);
            budgets["max_edges"] = json!(exp.max_edges);
        }
        if let Some(fetch) = &self.fetch {
            budgets["fetch_limit"] = json!(fetch.limit);
        }

        json!({
            "operators": operators,
            "snapshot": "single_sqlite_read_transaction",
            "filter_placement": filter_placement,
            "access_paths": access_paths,
            "ranking": {
                "exact": true,
                "score": "rrf_60_higher_is_better",
                "tie_policy": "score desc,id asc; branch score asc,id asc",
            },
            "fallbacks": fallbacks,
            "budgets": budgets,
        })
    }
}

impl Adapter {
    pub(super) fn query(&self, name: &str, c: &Corpus, a: &Map<String, Value>) -> Result<Value> {
        let plan = QueryPlan::compile(name, c, a)?;
        let mut fallbacks: Vec<&'static str> = Vec::new();

        // 1. Search operator inside the shared read transaction.
        let mut search_args = Map::new();
        search_args.insert("mode".to_owned(), json!(plan.search.mode.as_str()));
        search_args.insert("candidates".to_owned(), json!(plan.search.candidates));
        search_args.insert("limit".to_owned(), json!(plan.search.limit));
        if let Some(text) = &plan.search.text {
            search_args.insert("text".to_owned(), json!(text));
        }
        if let Some(vec) = &plan.search.vector_arg {
            search_args.insert("vector".to_owned(), vec.clone());
        }
        if let Some(eid) = plan.search.embedding_id {
            search_args.insert("embedding_id".to_owned(), json!(eid));
        }
        let mut pending = None;
        let mut search_res = self.search(c, &search_args, &mut pending)?;
        if let Some(files) = &c.source_spans {
            for row in search_res["rows"]
                .as_array_mut()
                .expect("search returns rows")
            {
                let id = row["id"].as_i64().expect("document ID");
                row["span"] = self.read_span(name, c, files, id, |span, _| Ok(json!(span)))?;
            }
        }
        let search_ids: Vec<i64> = search_res["rows"]
            .as_array()
            .expect("search returns rows")
            .iter()
            .map(|r| r["id"].as_i64().expect("document ID"))
            .collect();

        // 2. Scoped graph expansion operator in the same snapshot.
        let expand_res = if let Some(exp) = &plan.expand {
            if search_ids.is_empty() {
                fallbacks.push("expand_skipped_empty_search");
                Some(json!({
                    "returned": 0,
                    "rows": [],
                    "missing_ids": [],
                    "missing_reason": "absent_or_ineligible",
                    "requested": exp.limit,
                    "total_reachable": 0,
                    "truncated": false,
                    "complete": true,
                    "direction": "out",
                    "depth": exp.depth,
                }))
            } else {
                let n_edges: i64 = self.db.query_row(
                    &format!(
                        "select count(*) from (select 1 from \"{}\" limit :lim)",
                        c.edges
                    ),
                    named_params! { ":lim": exp.max_edges + 1 },
                    |r| r.get(0),
                )?;
                if n_edges > exp.max_edges {
                    return Err(reject(
                        "workload_limit",
                        format!("graph source exceeds {} edges", exp.max_edges),
                    ));
                }
                let mut trav_args = Map::new();
                trav_args.insert("ids".to_owned(), json!(search_ids));
                trav_args.insert("depth".to_owned(), json!(exp.depth));
                trav_args.insert("limit".to_owned(), json!(exp.limit));
                let mut trav = self.traverse(c, &trav_args)?;
                if let Some(files) = &c.source_spans {
                    for row in trav["rows"]
                        .as_array_mut()
                        .expect("traverse returns rows")
                    {
                        let id = row["id"].as_i64().expect("document ID");
                        row["span"] =
                            self.read_span(name, c, files, id, |span, _| Ok(json!(span)))?;
                    }
                }
                Some(trav)
            }
        } else {
            None
        };

        // 3. Revision-aware / document fetch operator in the same snapshot.
        let fetch_res = if let Some(fetch) = &plan.fetch {
            let target_ids = collect_fetch_ids(
                &search_ids,
                expand_res.as_ref(),
                fetch.targets,
                fetch.limit,
            );
            Some(self.execute_query_fetch(&plan, fetch, &target_ids)?)
        } else {
            None
        };

        let mut truncated = search_res["truncated"].as_bool().unwrap_or(false);
        if let Some(exp) = &expand_res {
            truncated |= exp["truncated"].as_bool().unwrap_or(false);
        }
        if let Some(f) = &fetch_res {
            truncated |= f["truncated"].as_bool().unwrap_or(false);
        }

        let mut out = json!({
            "search": search_res,
            "truncated": truncated,
            "complete": !truncated,
            "approximation": false,
        });
        if let Some(exp) = expand_res {
            out["expand"] = exp;
        }
        if let Some(f) = fetch_res {
            out["fetch"] = f;
        }
        if plan.explain {
            out["plan"] = plan.explain_json(&fallbacks);
        }
        Ok(out)
    }

    fn execute_query_fetch(
        &self,
        plan: &QueryPlan<'_>,
        fetch: &FetchPlan,
        target_ids: &[i64],
    ) -> Result<Value> {
        let mut rows = Vec::with_capacity(target_ids.len());
        let mut missing = Vec::new();
        let mut bytes_used: usize = 0;
        let c = plan.corpus;

        if let (true, Some(files)) = (fetch.uses_source_spans, &c.source_spans) {
            let need_doc_cols = fetch.fields.iter().any(|f| {
                matches!(
                    f.as_str(),
                    "document_id" | "source_id" | "start_ms" | "end_ms"
                )
            });
            for &id in target_ids {
                let doc_meta = if need_doc_cols {
                    let meta = self.rows(
                        &format!(
                            "select id,document_id,source_id,start_ms,end_ms from \"{}\" where id=:id and id in ({})",
                            c.documents,
                            c.eligible()
                        ),
                        named_params! {":id":id,":tenant":c.tenant,":as_of":c.as_of},
                    )?;
                    meta.into_iter().next()
                } else {
                    None
                };
                let row = self.read_span(plan.corpus_name, c, files, id, |span, body| {
                    let mut obj = Map::new();
                    for field in &fetch.fields {
                        match field.as_str() {
                            "id" => {
                                obj.insert("id".to_owned(), json!(span.id));
                            }
                            "span" => {
                                obj.insert("span".to_owned(), json!(span));
                            }
                            "body" => {
                                bytes_used += body.len();
                                if bytes_used > OUTPUT_BYTES {
                                    return Err(reject(
                                        "output_limit",
                                        "source spans exceed the output limit; request fewer spans",
                                    ));
                                }
                                obj.insert("body".to_owned(), json!(body));
                            }
                            other => {
                                if let Some(m) = &doc_meta {
                                    obj.insert(other.to_owned(), m[other].clone());
                                }
                            }
                        }
                    }
                    Ok(Value::Object(obj))
                })?;
                rows.push(row);
            }
        } else {
            let sql_cols: Vec<&str> = fetch
                .fields
                .iter()
                .map(|f| identifier(f).map(|_| f.as_str()))
                .collect::<Result<_>>()?;
            let select_list = sql_cols.join(",");
            let sql = format!(
                "select {select_list} from \"{}\" where id=:id and id in ({})",
                c.documents,
                c.eligible()
            );
            for &id in target_ids {
                let found = self.rows(
                    &sql,
                    named_params! {":id":id,":tenant":c.tenant,":as_of":c.as_of},
                )?;
                if let Some(row) = found.into_iter().next() {
                    if let Some(b) = row.get("body").and_then(Value::as_str) {
                        bytes_used += b.len();
                        if bytes_used > OUTPUT_BYTES {
                            return Err(reject(
                                "output_limit",
                                "fetched rows exceed the output limit; request fewer rows",
                            ));
                        }
                    }
                    rows.push(row);
                } else {
                    missing.push(id);
                }
            }
        }

        let mut out = BTreeMap::new();
        out.insert("returned".to_owned(), json!(rows.len()));
        out.insert("rows".to_owned(), json!(rows));
        out.insert("missing_ids".to_owned(), json!(missing));
        out.insert("missing_reason".to_owned(), json!("absent_or_ineligible"));
        out.insert("requested".to_owned(), json!(target_ids.len()));
        out.insert("truncated".to_owned(), json!(false));
        out.insert("complete".to_owned(), json!(true));
        Ok(Value::Object(out.into_iter().collect()))
    }
}

fn collect_fetch_ids(
    search_ids: &[i64],
    expand_res: Option<&Value>,
    targets: FetchTargets,
    limit: usize,
) -> Vec<i64> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if matches!(targets, FetchTargets::Search | FetchTargets::All) {
        for &id in search_ids {
            if out.len() >= limit {
                return out;
            }
            if seen.insert(id) {
                out.push(id);
            }
        }
    }
    if matches!(targets, FetchTargets::Expand | FetchTargets::All)
        && let Some(rows) = expand_res.and_then(|v| v["rows"].as_array())
    {
        for row in rows {
            if out.len() >= limit {
                return out;
            }
            if let Some(id) = row["id"].as_i64()
                && seen.insert(id)
            {
                out.push(id);
            }
        }
    }
    out
}
