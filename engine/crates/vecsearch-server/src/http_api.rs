use bytes::Bytes;
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use vecsearch_core::Engine;
use vecsearch_dsl::{
    CreateIndexRequest, DslError, OutputFormat, RenderOptions, SearchRequest, parse_bulk_ndjson,
    render_bulk, render_error, render_indices, render_search,
};

fn parse_query_params(query: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(q) = query else {
        return map;
    };
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        } else if !pair.is_empty() {
            map.insert(pair.to_string(), "true".to_string());
        }
    }
    map
}

fn pick_format(headers: &http::HeaderMap, params: &HashMap<String, String>) -> OutputFormat {
    if let Some(f) = params.get("format") {
        if f.eq_ignore_ascii_case("toon") {
            return OutputFormat::Toon;
        }
        if f.eq_ignore_ascii_case("json") {
            return OutputFormat::Json;
        }
    }
    if let Some(accept) = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()) {
        if accept.contains("text/toon") {
            return OutputFormat::Toon;
        }
    }
    OutputFormat::Json
}

fn content_type(format: OutputFormat) -> &'static str {
    match format {
        OutputFormat::Json => "application/json",
        OutputFormat::Toon => "text/toon; charset=utf-8",
    }
}

fn respond(status: u16, format: OutputFormat, body: String) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header(header::CONTENT_TYPE, content_type(format))
        .body(Full::new(Bytes::from(body)))
        .expect("build HTTP response")
}

fn respond_err(err: &DslError, format: OutputFormat) -> Response<Full<Bytes>> {
    let env = err.envelope();
    respond(env.status, format, render_error(&env, format))
}

pub async fn dispatch(
    engine: Arc<Engine>,
    method: Method,
    path: &str,
    query: Option<&str>,
    headers: &http::HeaderMap,
    body_bytes: Bytes,
) -> Response<Full<Bytes>> {
    let params = parse_query_params(query);
    let format = pick_format(headers, &params);
    let dry_run = params
        .get("dry_run")
        .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
    let full = params
        .get("full")
        .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
    let request_id = params.get("request_id").cloned();
    let body_str = match std::str::from_utf8(&body_bytes) {
        Ok(s) => s.to_string(),
        Err(e) => {
            return respond_err(
                &DslError::Parse {
                    reason: format!("request body is not valid UTF-8: {e}"),
                    hint: "send UTF-8 encoded JSON or NDJSON".into(),
                },
                format,
            );
        }
    };

    let path_owned = path.to_string();
    let result: Result<(u16, String), DslError> = tokio::task::spawn_blocking(move || {
        let segs: Vec<&str> = path_owned.split('/').filter(|s| !s.is_empty()).collect();
        match (method, segs.as_slice()) {
            (Method::GET, ["_health"]) => {
                let mut health = json!({"status":"ok","engine":"sqlite-vec","version":env!("CARGO_PKG_VERSION")});
                if let Some(counters) = engine.cold_search_counters() {
                    health["cold_search_counters"] = json!(counters);
                }
                Ok((200, health.to_string()))
            }
            (Method::GET, ["_cat", "indices"]) => {
                let list = engine.list_indices()?;
                Ok((200, render_indices(&list, format)))
            }
            (Method::PUT, [index]) => {
                let req = if body_str.trim().is_empty() {
                    CreateIndexRequest::default()
                } else {
                    CreateIndexRequest::parse_json(&body_str)?
                };
                let info = engine.create_index(index, &req)?;
                Ok((
                    200,
                    json!({"acknowledged": true, "index": info.index, "info": info}).to_string(),
                ))
            }
            (Method::DELETE, [index]) => {
                let res = engine.delete_index(index, dry_run)?;
                Ok((200, serde_json::to_string(&res).expect("serialize")))
            }
            (Method::PUT, [index, "_doc", id]) => {
                let doc: Value = vecsearch_dsl::strict_json(&body_str).map_err(|e| DslError::Parse {
                    reason: e.to_string(),
                    hint: "provide a valid JSON document object".into(),
                })?;
                let res = engine.put_doc(index, id, doc, request_id.as_deref(), dry_run)?;
                Ok((200, render_bulk(&res, format)))
            }
            (Method::GET, [index, "_doc", id]) => {
                let doc = engine.get_doc(index, id)?;
                Ok((200, serde_json::to_string(&doc).expect("serialize")))
            }
            (Method::DELETE, [index, "_doc", id]) => {
                let res = engine.delete_doc(index, id, request_id.as_deref(), dry_run)?;
                Ok((200, render_bulk(&res, format)))
            }
            (Method::POST, [index, "_bulk"]) => {
                let ops = parse_bulk_ndjson(&body_str, Some(index))?;
                let res = engine.bulk(index, &ops, request_id.as_deref(), dry_run)?;
                Ok((200, render_bulk(&res, format)))
            }
            (Method::POST, [index, "_search"]) | (Method::GET, [index, "_search"]) => {
                let req = if body_str.trim().is_empty() {
                    SearchRequest::default()
                } else {
                    SearchRequest::parse_json(&body_str)?
                };
                let resp = engine.search(index, &req, None)?;
                let rendered = render_search(
                    &resp,
                    &RenderOptions {
                        format,
                        full,
                        index_hint: Some((*index).to_string()),
                        ..Default::default()
                    },
                );
                Ok((200, rendered))
            }
            (Method::POST, [index, "_undo", req_id]) => {
                let res = engine.undo(index, req_id, dry_run)?;
                Ok((200, serde_json::to_string(&res).expect("serialize")))
            }
            (Method::POST, [index, "_optimize"]) => {
                let res = engine.optimize(index, dry_run)?;
                Ok((200, serde_json::to_string(&res).expect("serialize")))
            }
            _ => Err(DslError::unsupported(
                path_owned,
                "route is not in v1 ES/OS REST subset",
                "supported routes: GET /_health, GET /_cat/indices, PUT/DELETE /{index}, PUT/GET/DELETE /{index}/_doc/{id}, POST /{index}/_bulk, POST /{index}/_search, POST /{index}/_undo/{request_id}, POST /{index}/_optimize",
            )),
        }
    })
    .await
    .unwrap_or_else(|e| {
        Err(DslError::Storage {
            reason: format!("worker join error: {e}"),
        })
    });

    match result {
        Ok((status, body)) => respond(status, format, body),
        Err(err) => respond_err(&err, format),
    }
}

pub async fn serve_http(engine: Arc<Engine>, addr: SocketAddr) -> Result<(), String> {
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("bind {addr}: {e}"))?;
    eprintln!("vecsearch HTTP listening on http://{addr}");

    loop {
        let (stream, _) = listener
            .accept()
            .await
            .map_err(|e| format!("accept: {e}"))?;
        let io = TokioIo::new(stream);
        let eng = engine.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req: Request<Incoming>| {
                let eng = eng.clone();
                async move {
                    let (parts, body) = req.into_parts();
                    let collected = body
                        .collect()
                        .await
                        .map(|c| c.to_bytes())
                        .unwrap_or_default();
                    let path = parts.uri.path().to_string();
                    let query = parts.uri.query().map(ToOwned::to_owned);
                    let resp = dispatch(
                        eng,
                        parts.method,
                        &path,
                        query.as_deref(),
                        &parts.headers,
                        collected,
                    )
                    .await;
                    Ok::<_, std::convert::Infallible>(resp)
                }
            });
            let _ = http1::Builder::new().serve_connection(io, service).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn health_only_exposes_counters_when_enabled() {
        let dir = tempdir().unwrap();
        for enabled in [false, true] {
            let mut engine = Engine::open(dir.path()).unwrap();
            if enabled {
                engine.enable_cold_search_counters();
            }
            let response = dispatch(
                Arc::new(engine),
                Method::GET,
                "/_health",
                None,
                &http::HeaderMap::new(),
                Bytes::new(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let health: Value = serde_json::from_slice(&body).unwrap();
            let zero = json!({"queries":0, "known_sparse_queries":0,
                "cold_rows_scanned":0, "known_sparse_rows_scanned":0});
            assert_eq!(health.get("cold_search_counters"), enabled.then_some(&zero));
        }
    }

    #[tokio::test]
    async fn http_es_rest_and_toon_content_negotiation() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(Engine::open(dir.path()).unwrap());
        let empty_headers = http::HeaderMap::new();

        // Create index
        let mapping = r#"{
            "settings": { "versioned": true },
            "mappings": {
                "properties": {
                    "title": { "type": "text" },
                    "tag": { "type": "keyword" },
                    "vec": { "type": "knn_vector", "dimension": 2 }
                }
            }
        }"#;
        let r = dispatch(
            engine.clone(),
            Method::PUT,
            "/articles",
            None,
            &empty_headers,
            Bytes::from(mapping),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);

        // Bulk ingest
        let bulk = "{\"index\":{\"_id\":\"1\"}}\n{\"title\":\"SQLite vector search\",\"tag\":\"db\",\"vec\":[1,0]}\n";
        let r = dispatch(
            engine.clone(),
            Method::POST,
            "/articles/_bulk",
            Some("request_id=b1"),
            &empty_headers,
            Bytes::from(bulk),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);

        // Search JSON default
        let query = r#"{"query":{"match":{"title":"vector"}}}"#;
        let r = dispatch(
            engine.clone(),
            Method::POST,
            "/articles/_search",
            None,
            &empty_headers,
            Bytes::from(query),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()[header::CONTENT_TYPE], "application/json");
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["hits"]["hits"][0]["_id"], "1");

        // Search TOON via Accept header
        let mut toon_headers = http::HeaderMap::new();
        toon_headers.insert(header::ACCEPT, "text/toon".parse().unwrap());
        let r = dispatch(
            engine.clone(),
            Method::POST,
            "/articles/_search",
            None,
            &toon_headers,
            Bytes::from(query),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            r.headers()[header::CONTENT_TYPE],
            "text/toon; charset=utf-8"
        );
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(text.contains("hits[1]{id,score,"));

        // Unsupported ES clause fails fast with 400
        let bad = r#"{"query":{"percolate":{}}}"#;
        let r = dispatch(
            engine.clone(),
            Method::POST,
            "/articles/_search",
            None,
            &empty_headers,
            Bytes::from(bad),
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn http_phase2_hnsw_sparse_and_subprocess_neural() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(Engine::open(dir.path()).unwrap());
        let empty_headers = http::HeaderMap::new();

        let py_embed = concat!(
            "import sys, json\n",
            "for line in sys.stdin:\n",
            "    req = json.loads(line)\n",
            "    vecs = [[1.0 if 'rust' in t.lower() else 0.0, 1.0 if 'sqlite' in t.lower() else 0.0] for t in req['inputs']]\n",
            "    print(json.dumps({'embeddings': vecs}), flush=True)\n"
        );
        let mapping = format!(
            r#"{{
                "settings": {{
                    "embedders": {{
                        "py-emb": {{
                            "type": "subprocess",
                            "command": ["python3", "-c", {}],
                            "dimensions": 2,
                            "persistent": true
                        }}
                    }}
                }},
                "mappings": {{
                    "properties": {{
                        "title": {{ "type": "text" }},
                        "emb": {{
                            "type": "knn_vector",
                            "dimension": 2,
                            "index_kind": "hnsw",
                            "model_id": "py-emb",
                            "source_field": "title"
                        }},
                        "sparse": {{ "type": "sparse_vector" }}
                    }}
                }}
            }}"#,
            serde_json::to_string(py_embed).unwrap()
        );
        let r = dispatch(
            engine.clone(),
            Method::PUT,
            "/hybrid_api",
            None,
            &empty_headers,
            Bytes::from(mapping),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);

        let bulk = concat!(
            "{\"index\":{\"_id\":\"h1\"}}\n",
            "{\"title\":\"Rust SQLite search engine\",\"sparse\":{\"7\":3.0}}\n",
            "{\"index\":{\"_id\":\"h2\"}}\n",
            "{\"title\":\"Java cluster notes\",\"sparse\":{\"9\":1.0}}\n"
        );
        let r = dispatch(
            engine.clone(),
            Method::POST,
            "/hybrid_api/_bulk",
            None,
            &empty_headers,
            Bytes::from(bulk),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);

        let search = r#"{
            "query": {
                "hybrid": {
                    "queries": [
                        { "neural": { "field": "emb", "query_text": "rust sqlite", "k": 2 } },
                        { "sparse_vector": { "field": "sparse", "tokens": { "7": 2.0 }, "k": 2 } }
                    ]
                }
            }
        }"#;
        let mut toon_headers = http::HeaderMap::new();
        toon_headers.insert(header::ACCEPT, "text/toon".parse().unwrap());
        let r = dispatch(
            engine.clone(),
            Method::POST,
            "/hybrid_api/_search",
            None,
            &toon_headers,
            Bytes::from(search),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        let body = r.into_body().collect().await.unwrap().to_bytes();
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("strategy: hybrid_rrf"));
        assert!(text.contains("approximate: true"));
        assert!(text.contains("h1,"));
    }
}
