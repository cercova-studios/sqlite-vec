use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, atomic::AtomicBool};
use vecsearch_dsl::{BulkAction, BulkOp, BulkResponse, DslError, IndexInfo, SearchRequest, SearchResponse};

/// Binary fast-path document for zero-JSON-float vector ingestion (used by Rust API & gRPC).
#[derive(Debug, Clone)]
pub struct BinaryDocOp {
    pub action: BulkAction,
    pub id: String,
    /// Metadata/text fields as JSON object (vector fields omitted from JSON to avoid float parsing).
    pub source: Option<Value>,
    /// Pre-packed little-endian binary vector blobs keyed by mapped field name.
    pub vectors: BTreeMap<String, Vec<u8>>,
}

/// Abstraction boundary for local and remote/gRPC shard execution.
pub trait ShardTransport: Send + Sync {
    fn info(&self) -> Result<IndexInfo, DslError>;
    fn get_doc(&self, id: &str) -> Result<Value, DslError>;
    fn bulk(
        &self,
        ops: &[BulkOp],
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError>;
    fn bulk_binary(
        &self,
        ops: &[BinaryDocOp],
        request_id: Option<&str>,
        dry_run: bool,
    ) -> Result<BulkResponse, DslError>;
    fn search(
        &self,
        req: &SearchRequest,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<SearchResponse, DslError>;

    /// Local transports contribute cold scans to the calling engine's query.
    fn search_with_scan_rows(
        &self,
        req: &SearchRequest,
        cancelled: Option<Arc<AtomicBool>>,
        _counts: Option<&crate::tiering::QueryScanRows>,
    ) -> Result<SearchResponse, DslError> {
        self.search(req, cancelled)
    }
}
