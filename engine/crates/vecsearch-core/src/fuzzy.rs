//! Re-export of the shared pure-Rust `vecsearch-query` fuzzy lexicon so native
//! `vecsearch-core` and browser `vecsearch-wasm` always share one implementation.
pub use vecsearch_query::fuzzy::*;
