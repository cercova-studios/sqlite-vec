pub mod bulk;
pub mod error;
pub mod mapping;
pub mod query;
pub mod render;
mod request_json;
pub use request_json::{strict_json, validate_request_json};

pub use bulk::{BulkAction, BulkItemResult, BulkOp, BulkResponse, parse_bulk_ndjson};
pub use error::{DslError, ErrorBody, ErrorEnvelope};
pub use mapping::{
    CreateIndexRequest, FieldKind, FieldMapping, IndexInfo, IndexSettings, Mappings,
    ModelBackend, RoutingPolicy, StorageMode, VectorIndexKind, VectorIndexOptions, VectorMetric,
    is_valid_identifier,
};
pub use query::{
    AggBucket, AggResult, AggSpec, BoolQuery, DateHistogramAgg, ExistsQuery, Fuzziness, Hit,
    HitsMeta, HybridQuery, KnnQuery, MatchQuery, MultiMatchQuery, NeuralQuery, Query, RangeAgg,
    RangeBound, RangeQuery, RescoreSpec, SearchRequest, SearchResponse, ShardStats, SortOrder,
    SortSpec, SourceFilter, SparseVectorQuery, StatsAgg, StrategyMeta, TermQuery, TermsAgg,
    TermsQuery, TotalHits,
};
pub use render::{OutputFormat, RenderOptions, render_bulk, render_error, render_indices, render_search};
