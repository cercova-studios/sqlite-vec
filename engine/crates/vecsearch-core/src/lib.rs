pub mod engine;
pub mod fuzzy;
pub mod graph;
#[cfg(feature = "grpc")]
pub mod grpc;
#[cfg(feature = "immutable-flat")]
pub mod immutable_flat;
pub mod models;
pub mod router;
pub mod shard;
pub mod tiering;
pub mod transport;

pub use engine::{DeleteIndexResult, Engine, UndoResult};
pub use models::{
    Embedder, HttpEmbedder, ModelRegistry, Reranker, SubprocessEmbedder, SubprocessReranker,
};
pub use router::ShardRouter;
pub use shard::{LocalShard, PublicSnapshotOptions};
pub use tiering::{ColdSegmentDoc, ColdSegmentStats, ColdSegmentStore, LocalColdStore, OptimizeResult};
pub use transport::{BinaryDocOp, ShardTransport};
pub use vecsearch_query::{
    FieldHighlight, HighlightSpan, PaletteHit, PaletteQuery, PaletteResponse, PublicSnapshot,
    SnapshotDoc, SnapshotMeta, SnapshotReader, SnapshotVectorMeta, VectorQuantization,
};
