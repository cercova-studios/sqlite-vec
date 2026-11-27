//! Pure-Rust, platform-independent query, fuzzy matching, vector scoring, RRF
//! fusion, and immutable public snapshot engine shared by native `vecsearch-core`
//! and browser `vecsearch-wasm` workers. Zero C, SQLite, or OS dependencies.

pub mod fuzzy;
pub mod ranking;
pub mod snapshot;

pub use fuzzy::{
    ExpandedToken, FuzzyLexicon, build_fts5_expr, damerau_levenshtein, expand_query_tokens,
    resolve_max_dist, tokenize_text,
};
pub use ranking::{
    distance_to_score, exact_distance, exact_distance_f32, exact_distance_int8, fuse_rrf,
    fuse_rrf_i64, passes_vector_cutoff, quantize_vec_int8, sort_scored_ids,
};
pub use snapshot::{
    FieldHighlight, HighlightSpan, PaletteHit, PaletteQuery, PaletteResponse, PublicSnapshot,
    SnapshotDoc, SnapshotMeta, SnapshotReader, SnapshotVectorMeta, VectorQuantization,
};
