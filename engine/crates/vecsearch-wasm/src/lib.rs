//! Zero-dependency WebAssembly worker entry point for `vecsearch-query`.
//!
//! Compiles to `wasm32-unknown-unknown` as a plain `cdylib` with a tiny linear-memory
//! ABI that loads directly via `WebAssembly.instantiate()` in Browser Web Workers
//! and Node `worker_threads` without requiring `wasm-bindgen-cli` or a bundler.

use std::cell::RefCell;
use vecsearch_dsl::{DslError, SearchRequest};
use vecsearch_query::{PaletteQuery, SnapshotReader};

struct WorkerState {
    reader: Option<SnapshotReader>,
    last_output: Vec<u8>,
    last_error: Vec<u8>,
}

impl WorkerState {
    const fn new() -> Self {
        Self {
            reader: None,
            last_output: Vec::new(),
            last_error: Vec::new(),
        }
    }

    fn set_output(&mut self, bytes: Vec<u8>) -> u64 {
        self.last_error.clear();
        self.last_output = bytes;
        pack_slice(&self.last_output)
    }

    fn set_error(&mut self, err: &DslError) -> u64 {
        let env = err.envelope();
        self.last_error = serde_json::to_vec(&env).unwrap_or_else(|_| b"{\"error\":\"internal\"}".to_vec());
        0
    }
}

thread_local! {
    static STATE: RefCell<WorkerState> = const { RefCell::new(WorkerState::new()) };
}

fn pack_slice(buf: &[u8]) -> u64 {
    let ptr = buf.as_ptr() as u32 as u64;
    let len = buf.len() as u32 as u64;
    (ptr << 32) | len
}

/// Allocate a linear-memory buffer owned by the host until `vs_dealloc`.
#[unsafe(no_mangle)]
pub extern "C" fn vs_alloc(len: usize) -> *mut u8 {
    let mut v = Vec::<u8>::with_capacity(len);
    let ptr = v.as_mut_ptr();
    std::mem::forget(v);
    ptr
}

/// Free a buffer previously returned by `vs_alloc`.
///
/// # Safety
/// `ptr` and `len` must match an active allocation returned by `vs_alloc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vs_dealloc(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        let _ = unsafe { Vec::from_raw_parts(ptr, 0, len) };
    }
}

/// Load an immutable public `.vsnap` binary snapshot into worker memory.
/// Returns `1` on success, `0` on error (inspect via `vs_last_error`).
///
/// # Safety
/// `ptr` must point to `len` valid bytes in WASM linear memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vs_load_snapshot(ptr: *const u8, len: usize) -> u32 {
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        match SnapshotReader::from_bytes(bytes) {
            Ok(reader) => {
                st.reader = Some(reader);
                st.last_error.clear();
                1
            }
            Err(e) => {
                st.set_error(&e);
                0
            }
        }
    })
}

/// Attach a split `VVEC\x01` vector sidecar (`Float32` or `Int8`) to the loaded snapshot
/// without rebuilding postings or `FuzzyLexicon`. Returns `1` on success, `0` on error.
///
/// # Safety
/// `ptr` must point to `len` valid bytes in WASM linear memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vs_attach_vectors(ptr: *const u8, len: usize) -> u32 {
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let Some(ref mut reader) = st.reader else {
            let err = DslError::invalid("no snapshot loaded", "call vs_load_snapshot first");
            st.set_error(&err);
            return 0;
        };
        match reader.attach_vectors_bytes(bytes) {
            Ok(_) => {
                st.last_error.clear();
                1
            }
            Err(e) => {
                st.set_error(&e);
                0
            }
        }
    })
}

/// Explicitly build the SymSpell `FuzzyLexicon` in the worker and return the
/// vocabulary term count (`0` if no snapshot loaded).
#[unsafe(no_mangle)]
pub extern "C" fn vs_warm_lexicon() -> u32 {
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let Some(ref mut reader) = st.reader else {
            return 0;
        };
        reader.warm_lexicon();
        reader.vocab_term_count() as u32
    })
}

/// Execute a JSON-encoded `PaletteQuery` against the loaded snapshot.
/// Returns packed `(ptr << 32) | len` pointing to UTF-8 JSON `PaletteResponse`,
/// or `0` on error (inspect via `vs_last_error`).
///
/// # Safety
/// `ptr` must point to `len` valid UTF-8 bytes in WASM linear memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vs_search_palette(ptr: *const u8, len: usize) -> u64 {
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let req: PaletteQuery = match serde_json::from_slice(bytes) {
            Ok(q) => q,
            Err(e) => {
                let err = DslError::Parse {
                    reason: e.to_string(),
                    hint: "supply valid PaletteQuery JSON".into(),
                };
                return st.set_error(&err);
            }
        };
        let Some(ref mut reader) = st.reader else {
            let err = DslError::invalid("no snapshot loaded", "call vs_load_snapshot first");
            return st.set_error(&err);
        };
        match reader.search_palette(&req) {
            Ok(resp) => match serde_json::to_vec(&resp) {
                Ok(out) => st.set_output(out),
                Err(e) => st.set_error(&DslError::Storage {
                    reason: e.to_string(),
                }),
            },
            Err(e) => st.set_error(&e),
        }
    })
}

/// Execute a JSON-encoded ES/OS `SearchRequest` against the loaded snapshot.
/// Returns packed `(ptr << 32) | len` pointing to UTF-8 JSON `SearchResponse`,
/// or `0` on error (inspect via `vs_last_error`).
///
/// # Safety
/// `ptr` must point to `len` valid UTF-8 bytes in WASM linear memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vs_search_dsl(ptr: *const u8, len: usize) -> u64 {
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let raw = match std::str::from_utf8(bytes) {
            Ok(s) => s,
            Err(e) => {
                let err = DslError::Parse {
                    reason: e.to_string(),
                    hint: "query JSON must be valid UTF-8".into(),
                };
                return st.set_error(&err);
            }
        };
        let req = match SearchRequest::parse_json(raw) {
            Ok(q) => q,
            Err(e) => return st.set_error(&e),
        };
        let Some(ref mut reader) = st.reader else {
            let err = DslError::invalid("no snapshot loaded", "call vs_load_snapshot first");
            return st.set_error(&err);
        };
        match reader.search_dsl(&req) {
            Ok(resp) => match serde_json::to_vec(&resp) {
                Ok(out) => st.set_output(out),
                Err(e) => st.set_error(&DslError::Storage {
                    reason: e.to_string(),
                }),
            },
            Err(e) => st.set_error(&e),
        }
    })
}

/// Return packed `(ptr << 32) | len` pointing to the last error JSON envelope.
#[unsafe(no_mangle)]
pub extern "C" fn vs_last_error() -> u64 {
    STATE.with(|cell| pack_slice(&cell.borrow().last_error))
}
