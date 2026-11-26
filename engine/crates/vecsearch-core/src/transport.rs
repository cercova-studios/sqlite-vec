use std::sync::{Arc, atomic::AtomicBool};
use vecsearch_dsl::{BulkOp, BulkResponse, DslError, IndexInfo, SearchRequest, SearchResponse};

/// Abstraction boundary for local and future remote/gRPC shard execution.
pub trait ShardTransport: Send + Sync {
    fn info(&self) -> Result<IndexInfo, DslError>;
    fn get_doc(&self, id: &str) -> Result<serde_json::Value, DslError>;
    fn bulk(
        &self,
        ops: &[BulkOp],
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError>;
    fn search(
        &self,
        req: &SearchRequest,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<SearchResponse, DslError>;
}
