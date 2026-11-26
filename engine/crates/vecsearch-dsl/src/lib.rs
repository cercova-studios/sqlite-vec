pub mod bulk;
pub mod error;
pub mod mapping;
pub mod query;
pub mod render;

pub use bulk::{BulkAction, BulkItemResult, BulkOp, BulkResponse, parse_bulk_ndjson};
pub use error::{DslError, ErrorBody, ErrorEnvelope};
pub use mapping::{
    CreateIndexRequest, FieldKind, FieldMapping, IndexInfo, IndexSettings, Mappings,
    RoutingPolicy, StorageMode, VectorIndexKind, VectorMetric, is_valid_identifier,
};
pub use query::{
    AggBucket, AggResult, AggSpec, BoolQuery, DateHistogramAgg, ExistsQuery, Fuzziness, Hit,
    HitsMeta, HybridQuery, KnnQuery, MatchQuery, MultiMatchQuery, Query, RangeAgg, RangeBound,
    RangeQuery, RescoreSpec, SearchRequest, SearchResponse, ShardStats, SortOrder, SortSpec,
    SourceFilter, StatsAgg, StrategyMeta, TermQuery, TermsAgg, TermsQuery, TotalHits,
};
pub use render::{OutputFormat, RenderOptions, render_bulk, render_error, render_indices, render_search};
