//! Optional gRPC/Protobuf binary ingest & remote `ShardTransport` (`--features grpc`).
//!
//! Wire-compatible with `engine/proto/vecsearch.proto` using `#[derive(prost::Message)]`,
//! requiring zero `protoc` binary at build time.

use crate::engine::Engine;
use crate::transport::{BinaryDocOp, ShardTransport};
use hyper::server::conn::http2;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::service::TowerToHyperService;
use prost::Message;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, atomic::AtomicBool};
use std::task::{Context, Poll};
use tokio::net::TcpListener;
use tonic::body::Body;
use tonic::server::UnaryService;
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Response, Status};
use tonic_prost::ProstCodec;
use tower::Service;
use vecsearch_dsl::{BulkAction, BulkOp, BulkResponse, DslError, IndexInfo, SearchRequest, SearchResponse};

pub const SERVICE_NAME: &str = "vecsearch.v1.VecSearch";
const PATH_BULK_INGEST: &str = "/vecsearch.v1.VecSearch/BulkIngest";
const PATH_SEARCH: &str = "/vecsearch.v1.VecSearch/Search";
const PATH_INFO: &str = "/vecsearch.v1.VecSearch/Info";
const PATH_GET_DOC: &str = "/vecsearch.v1.VecSearch/GetDoc";

#[derive(Clone, PartialEq, Message)]
pub struct BinaryDocProto {
    #[prost(string, tag = "1")]
    pub action: String,
    #[prost(string, tag = "2")]
    pub id: String,
    #[prost(bytes = "vec", tag = "3")]
    pub source_json: Vec<u8>,
    #[prost(map = "string, bytes", tag = "4")]
    pub vectors: HashMap<String, Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
pub struct BulkBinaryRequest {
    #[prost(string, tag = "1")]
    pub index: String,
    #[prost(string, tag = "2")]
    pub request_id: String,
    #[prost(bool, tag = "3")]
    pub dry_run: bool,
    #[prost(message, repeated, tag = "4")]
    pub docs: Vec<BinaryDocProto>,
}

#[derive(Clone, PartialEq, Message)]
pub struct BulkBinaryResponse {
    #[prost(bytes = "vec", tag = "1")]
    pub response_json: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SearchRpcRequest {
    #[prost(string, tag = "1")]
    pub index: String,
    #[prost(bytes = "vec", tag = "2")]
    pub request_json: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SearchRpcResponse {
    #[prost(bytes = "vec", tag = "1")]
    pub response_json: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct IndexInfoRpcRequest {
    #[prost(string, tag = "1")]
    pub index: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct IndexInfoRpcResponse {
    #[prost(bytes = "vec", tag = "1")]
    pub info_json: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct GetDocRpcRequest {
    #[prost(string, tag = "1")]
    pub index: String,
    #[prost(string, tag = "2")]
    pub id: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct GetDocRpcResponse {
    #[prost(bytes = "vec", tag = "1")]
    pub doc_json: Vec<u8>,
}

fn dsl_to_status(err: DslError) -> Status {
    match err {
        DslError::UnsupportedClause { .. }
        | DslError::InvalidInput { .. }
        | DslError::Parse { .. } => Status::invalid_argument(err.to_string()),
        DslError::IndexNotFound { .. } | DslError::DocNotFound { .. } => {
            Status::not_found(err.to_string())
        }
        DslError::IndexAlreadyExists { .. } => Status::already_exists(err.to_string()),
        DslError::Conflict { .. } | DslError::SpaceMismatch { .. } => {
            Status::failed_precondition(err.to_string())
        }
        DslError::GraphLimit(_) => Status::resource_exhausted(err.to_string()),
        DslError::Cancelled => Status::cancelled(err.to_string()),
        DslError::Storage { .. } => Status::internal(err.to_string()),
    }
}

fn status_to_dsl(st: Status) -> DslError {
    match st.code() {
        tonic::Code::NotFound => DslError::DocNotFound {
            index: "remote".into(),
            id: st.message().to_string(),
        },
        tonic::Code::InvalidArgument => DslError::invalid(st.message(), "check remote RPC request"),
        tonic::Code::Cancelled => DslError::Cancelled,
        _ => DslError::Storage {
            reason: format!("remote gRPC error ({:?}): {}", st.code(), st.message()),
        },
    }
}

#[derive(Clone)]
pub struct VecSearchGrpcService {
    engine: Arc<Engine>,
}

impl VecSearchGrpcService {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self { engine }
    }
}

impl tonic::server::NamedService for VecSearchGrpcService {
    const NAME: &'static str = SERVICE_NAME;
}

struct BulkSvc(Arc<Engine>);
impl UnaryService<BulkBinaryRequest> for BulkSvc {
    type Response = BulkBinaryResponse;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Self::Response>, Status>> + Send>>;

    fn call(&mut self, request: Request<BulkBinaryRequest>) -> Self::Future {
        let engine = self.0.clone();
        let req = request.into_inner();
        Box::pin(async move {
            let resp = tokio::task::spawn_blocking(move || -> Result<BulkBinaryResponse, DslError> {
                let mut ops = Vec::with_capacity(req.docs.len());
                for d in req.docs {
                    let action = match d.action.as_str() {
                        "" | "index" => BulkAction::Index,
                        "create" => BulkAction::Create,
                        "delete" => BulkAction::Delete,
                        other => {
                            return Err(DslError::invalid(
                                format!("invalid gRPC bulk action '{other}'"),
                                "use index, create, or delete",
                            ));
                        }
                    };
                    let source = if d.source_json.is_empty() {
                        None
                    } else {
                        Some(
                            serde_json::from_slice::<Value>(&d.source_json).map_err(|e| {
                                DslError::Parse {
                                    reason: format!("invalid BinaryDoc.source_json: {e}"),
                                    hint: "send valid JSON object bytes".into(),
                                }
                            })?,
                        )
                    };
                    let vectors: BTreeMap<String, Vec<u8>> = d.vectors.into_iter().collect();
                    ops.push(BinaryDocOp {
                        action,
                        id: d.id,
                        source,
                        vectors,
                    });
                }
                let req_id = if req.request_id.is_empty() {
                    None
                } else {
                    Some(req.request_id.as_str())
                };
                let bulk_resp = engine.bulk_binary(&req.index, &ops, req_id, req.dry_run)?;
                Ok(BulkBinaryResponse {
                    response_json: serde_json::to_vec(&bulk_resp).expect("serialize BulkResponse"),
                })
            })
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .map_err(dsl_to_status)?;
            Ok(Response::new(resp))
        })
    }
}

struct SearchSvc(Arc<Engine>);
impl UnaryService<SearchRpcRequest> for SearchSvc {
    type Response = SearchRpcResponse;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Self::Response>, Status>> + Send>>;

    fn call(&mut self, request: Request<SearchRpcRequest>) -> Self::Future {
        let engine = self.0.clone();
        let req = request.into_inner();
        Box::pin(async move {
            let resp = tokio::task::spawn_blocking(move || -> Result<SearchRpcResponse, DslError> {
                let raw = std::str::from_utf8(&req.request_json).map_err(|e| DslError::Parse {
                    reason: e.to_string(),
                    hint: "send UTF-8 JSON search request".into(),
                })?;
                let parsed = SearchRequest::parse_json(raw)?;
                let out = engine.search(&req.index, &parsed, None)?;
                Ok(SearchRpcResponse {
                    response_json: serde_json::to_vec(&out).expect("serialize SearchResponse"),
                })
            })
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .map_err(dsl_to_status)?;
            Ok(Response::new(resp))
        })
    }
}

struct InfoSvc(Arc<Engine>);
impl UnaryService<IndexInfoRpcRequest> for InfoSvc {
    type Response = IndexInfoRpcResponse;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Self::Response>, Status>> + Send>>;

    fn call(&mut self, request: Request<IndexInfoRpcRequest>) -> Self::Future {
        let engine = self.0.clone();
        let req = request.into_inner();
        Box::pin(async move {
            let resp =
                tokio::task::spawn_blocking(move || -> Result<IndexInfoRpcResponse, DslError> {
                    let info = engine
                        .list_indices()?
                        .into_iter()
                        .find(|i| i.index == req.index)
                        .ok_or_else(|| DslError::IndexNotFound {
                            index: req.index.clone(),
                        })?;
                    Ok(IndexInfoRpcResponse {
                        info_json: serde_json::to_vec(&info).expect("serialize IndexInfo"),
                    })
                })
                .await
                .map_err(|e| Status::internal(e.to_string()))?
                .map_err(dsl_to_status)?;
            Ok(Response::new(resp))
        })
    }
}

struct GetDocSvc(Arc<Engine>);
impl UnaryService<GetDocRpcRequest> for GetDocSvc {
    type Response = GetDocRpcResponse;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Self::Response>, Status>> + Send>>;

    fn call(&mut self, request: Request<GetDocRpcRequest>) -> Self::Future {
        let engine = self.0.clone();
        let req = request.into_inner();
        Box::pin(async move {
            let resp =
                tokio::task::spawn_blocking(move || -> Result<GetDocRpcResponse, DslError> {
                    let doc = engine.get_doc(&req.index, &req.id)?;
                    Ok(GetDocRpcResponse {
                        doc_json: serde_json::to_vec(&doc).expect("serialize doc"),
                    })
                })
                .await
                .map_err(|e| Status::internal(e.to_string()))?
                .map_err(dsl_to_status)?;
            Ok(Response::new(resp))
        })
    }
}

impl Service<http::Request<hyper::body::Incoming>> for VecSearchGrpcService {
    type Response = http::Response<Body>;
    type Error = std::convert::Infallible;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<hyper::body::Incoming>) -> Self::Future {
        let engine = self.engine.clone();
        let req = req.map(Body::new);
        match req.uri().path() {
            PATH_BULK_INGEST => Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(
                    ProstCodec::<BulkBinaryResponse, BulkBinaryRequest>::default(),
                );
                Ok(grpc.unary(BulkSvc(engine), req).await)
            }),
            PATH_SEARCH => Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(
                    ProstCodec::<SearchRpcResponse, SearchRpcRequest>::default(),
                );
                Ok(grpc.unary(SearchSvc(engine), req).await)
            }),
            PATH_INFO => Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(
                    ProstCodec::<IndexInfoRpcResponse, IndexInfoRpcRequest>::default(),
                );
                Ok(grpc.unary(InfoSvc(engine), req).await)
            }),
            PATH_GET_DOC => Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(
                    ProstCodec::<GetDocRpcResponse, GetDocRpcRequest>::default(),
                );
                Ok(grpc.unary(GetDocSvc(engine), req).await)
            }),
            _ => Box::pin(async move {
                Ok(Status::unimplemented("unknown gRPC method").into_http())
            }),
        }
    }
}

pub async fn serve_grpc_listener(engine: Arc<Engine>, listener: TcpListener) -> Result<(), String> {
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .map_err(|e| format!("gRPC accept: {e}"))?;
        let io = TokioIo::new(stream);
        let svc = TowerToHyperService::new(VecSearchGrpcService::new(engine.clone()));
        tokio::spawn(async move {
            let _ = http2::Builder::new(TokioExecutor::new())
                .serve_connection(io, svc)
                .await;
        });
    }
}

pub async fn serve_grpc(engine: Arc<Engine>, addr: SocketAddr) -> Result<(), String> {
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("gRPC bind {addr}: {e}"))?;
    eprintln!("vecsearch gRPC listening on http://{addr}");
    serve_grpc_listener(engine, listener).await
}

/// Remote gRPC client implementing `ShardTransport` so `ShardRouter` can scatter-gather
/// across remote nodes using the exact same merge logic as local SQLite shards.
pub struct RemoteShardTransport {
    index: String,
    channel: Channel,
    rt: tokio::runtime::Handle,
}

impl RemoteShardTransport {
    pub fn from_channel(index: impl Into<String>, channel: Channel) -> Self {
        Self {
            index: index.into(),
            channel,
            rt: tokio::runtime::Handle::current(),
        }
    }

    pub async fn connect(
        index: impl Into<String>,
        endpoint: impl Into<String>,
    ) -> Result<Self, DslError> {
        let ep = Endpoint::from_shared(endpoint.into()).map_err(|e| DslError::invalid(
            format!("invalid gRPC endpoint: {e}"),
            "use http://127.0.0.1:50051",
        ))?;
        let channel = ep.connect().await.map_err(|e| DslError::Storage {
            reason: format!("connect gRPC shard: {e}"),
        })?;
        Ok(Self::from_channel(index, channel))
    }

    fn unary<Req, Resp>(&self, path: &'static str, msg: Req) -> Result<Resp, DslError>
    where
        Req: Message + Default + 'static,
        Resp: Message + Default + 'static,
    {
        let ch = self.channel.clone();
        self.rt.block_on(async move {
            let mut client = tonic::client::Grpc::new(ch);
            client.ready().await.map_err(|e| DslError::Storage {
                reason: format!("gRPC channel not ready: {e}"),
            })?;
            let codec = ProstCodec::<Req, Resp>::default();
            let path = http::uri::PathAndQuery::from_static(path);
            let resp = client
                .unary(Request::new(msg), path, codec)
                .await
                .map_err(status_to_dsl)?;
            Ok(resp.into_inner())
        })
    }
}

impl ShardTransport for RemoteShardTransport {
    fn info(&self) -> Result<IndexInfo, DslError> {
        let resp: IndexInfoRpcResponse = self.unary(
            PATH_INFO,
            IndexInfoRpcRequest {
                index: self.index.clone(),
            },
        )?;
        serde_json::from_slice(&resp.info_json).map_err(|e| DslError::Storage {
            reason: e.to_string(),
        })
    }

    fn get_doc(&self, id: &str) -> Result<Value, DslError> {
        let resp: GetDocRpcResponse = self.unary(
            PATH_GET_DOC,
            GetDocRpcRequest {
                index: self.index.clone(),
                id: id.to_string(),
            },
        )?;
        serde_json::from_slice(&resp.doc_json).map_err(|e| DslError::Storage {
            reason: e.to_string(),
        })
    }

    fn bulk(
        &self,
        ops: &[BulkOp],
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        let bin_ops: Vec<BinaryDocOp> = ops
            .iter()
            .map(|o| BinaryDocOp {
                action: o.action,
                id: o.id.clone(),
                source: o.source.clone(),
                vectors: BTreeMap::new(),
            })
            .collect();
        self.bulk_binary(&bin_ops, request_id, dry_run)
    }

    fn bulk_binary(
        &self,
        ops: &[BinaryDocOp],
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError> {
        let docs: Vec<BinaryDocProto> = ops
            .iter()
            .map(|o| BinaryDocProto {
                action: match o.action {
                    BulkAction::Index => "index".into(),
                    BulkAction::Create => "create".into(),
                    BulkAction::Delete => "delete".into(),
                },
                id: o.id.clone(),
                source_json: o
                    .source
                    .as_ref()
                    .map(|v| serde_json::to_vec(v).expect("serialize source"))
                    .unwrap_or_default(),
                vectors: o
                    .vectors
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            })
            .collect();
        let resp: BulkBinaryResponse = self.unary(
            PATH_BULK_INGEST,
            BulkBinaryRequest {
                index: self.index.clone(),
                request_id: request_id.unwrap_or_default().to_string(),
                dry_run,
                docs,
            },
        )?;
        serde_json::from_slice(&resp.response_json).map_err(|e| DslError::Storage {
            reason: e.to_string(),
        })
    }

    fn search(
        &self,
        req: &SearchRequest,
        _cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<SearchResponse, DslError> {
        let resp: SearchRpcResponse = self.unary(
            PATH_SEARCH,
            SearchRpcRequest {
                index: self.index.clone(),
                request_json: serde_json::to_vec(req).expect("serialize SearchRequest"),
            },
        )?;
        serde_json::from_slice(&resp.response_json).map_err(|e| DslError::Storage {
            reason: e.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ShardRouter;
    use serde_json::json;
    use tempfile::tempdir;
    use vecsearch_dsl::{AggResult, CreateIndexRequest};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grpc_binary_vector_ingest_and_remote_scatter_gather() {
        let dir1 = tempdir().unwrap();
        let dir2 = tempdir().unwrap();
        let eng1 = Arc::new(Engine::open(dir1.path()).unwrap());
        let eng2 = Arc::new(Engine::open(dir2.path()).unwrap());

        let mapping = CreateIndexRequest::parse_json(
            r#"{
                "settings": { "number_of_shards": 2, "routing": "hash" },
                "mappings": {
                    "properties": {
                        "title": { "type": "text" },
                        "cat": { "type": "keyword" },
                        "price": { "type": "double" },
                        "emb": { "type": "knn_vector", "dimension": 4, "index_kind": "flat" }
                    }
                }
            }"#,
        )
        .unwrap();
        let mut single_map = mapping.clone();
        single_map.settings.number_of_shards = 1;
        eng1.create_index("remote_idx", &single_map).unwrap();
        eng2.create_index("remote_idx", &single_map).unwrap();

        // Connect over in-memory HTTP/2 duplex pipes (full gRPC + Protobuf wire stack, sandbox-safe).
        let connect_duplex = |eng: Arc<Engine>| async move {
            let eng_srv = eng.clone();
            let ch = Endpoint::from_static("http://[::]:50051")
                .connect_with_connector(tower::service_fn(move |_: http::Uri| {
                    let eng_conn = eng_srv.clone();
                    async move {
                        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                        let svc = TowerToHyperService::new(VecSearchGrpcService::new(eng_conn));
                        tokio::spawn(async move {
                            let _ = http2::Builder::new(TokioExecutor::new())
                                .serve_connection(TokioIo::new(server_io), svc)
                                .await;
                        });
                        Ok::<_, std::io::Error>(TokioIo::new(client_io))
                    }
                }))
                .await
                .unwrap();
            Arc::new(RemoteShardTransport::from_channel("remote_idx", ch))
                as Arc<dyn ShardTransport>
        };

        let t1 = connect_duplex(eng1).await;
        let t2 = connect_duplex(eng2).await;

        let mut transports = BTreeMap::new();
        transports.insert("shard-0".to_string(), t1);
        transports.insert("shard-1".to_string(), t2);
        let router = Arc::new(ShardRouter::from_transports("remote_idx", mapping, transports));

        // Binary-packed little-endian float32 vectors (zero JSON float parsing!)
        let pack = |v: [f32; 4]| -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() };
        let docs = vec![
            BinaryDocOp {
                action: BulkAction::Index,
                id: "g1".into(),
                source: Some(json!({"title":"gRPC binary vector","cat":"rpc","price":10.0})),
                vectors: BTreeMap::from([("emb".into(), pack([1.0, 0.0, 0.0, 0.0]))]),
            },
            BinaryDocOp {
                action: BulkAction::Index,
                id: "g2".into(),
                source: Some(json!({"title":"gRPC remote shard","cat":"rpc","price":30.0})),
                vectors: BTreeMap::from([("emb".into(), pack([0.0, 1.0, 0.0, 0.0]))]),
            },
            BinaryDocOp {
                action: BulkAction::Index,
                id: "g3".into(),
                source: Some(json!({"title":"SQLite local shard","cat":"db","price":20.0})),
                vectors: BTreeMap::from([("emb".into(), pack([0.9, 0.1, 0.0, 0.0]))]),
            },
        ];

        let router_clone = router.clone();
        let bulk_res =
            tokio::task::spawn_blocking(move || router_clone.bulk_binary(&docs, None, false))
                .await
                .unwrap()
                .unwrap();
        assert!(!bulk_res.errors);
        assert_eq!(bulk_res.items.len(), 3);

        // Scatter-gather KNN + global terms & stats aggs across BOTH remote gRPC shards!
        let req = SearchRequest::parse_json(
            r#"{
                "knn": { "field": "emb", "vector": [1.0, 0.0, 0.0, 0.0], "k": 3 },
                "aggs": {
                    "cats": { "terms": { "field": "cat", "size": 5 } },
                    "prices": { "stats": { "field": "price" } }
                },
                "size": 3
            }"#,
        )
        .unwrap();
        let router_clone2 = router.clone();
        let resp = tokio::task::spawn_blocking(move || router_clone2.search(&req, None))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(resp.shards.total, 2);
        assert_eq!(resp.shards.successful, 2);
        assert_eq!(resp.hits.total.value, 3);
        assert_eq!(resp.hits.hits[0].id, "g1");
        assert_eq!(resp.hits.hits[1].id, "g3");
        match &resp.aggregations["prices"] {
            AggResult::Stats {
                count,
                min,
                max,
                sum,
                ..
            } => {
                assert_eq!(*count, 3);
                assert_eq!(*min, Some(10.0));
                assert_eq!(*max, Some(30.0));
                assert_eq!(*sum, 60.0);
            }
            _ => panic!("expected stats"),
        }
    }
}
