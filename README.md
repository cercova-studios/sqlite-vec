# `sqlite-vec`

Extends the dependency-free C vector extension into a **SQLite-first local datastore and hybrid search engine** — with native ANN indexes, bounded graph traversal, optional Lance storage, a multi-shard Rust search engine, and a zero-bundler WebAssembly browser search worker.

> [!NOTE]
> Public registry packages (`pip install sqlite-vec`, `cargo add sqlite-vec`, `npm install sqlite-vec`) track upstream `asg017/sqlite-vec`. Install directly from `cercova-studios/sqlite-vec` or build a local bundle for the components below.

## Components

[Search committed code with vecsearch](docs/code-search.md) and fetch the
indexed text behind a citation. The CLI and MCP server report incomplete results.

Use the [native Rust trace store](docs/trace-store.md) to investigate Codex and
Claude Code sessions together through read-only SQL or the
[local MCP server](docs/trace-store.md#connect-an-mcp-client). For journals with
explicit retry links, the [retry report](docs/trace-report.md) measures recovery
and token usage.

| Layer | Location | Highlights |
| --- | --- | --- |
| **Native C core** | `sqlite-vec.c`, `sqlite-vec-*.c` | Pure C, **SQLite-only dependency**. Exact flat KNN (`float32`, `int8`, `bit`), native **HNSW**, **DiskANN**, experimental **IVF**, binary/int8 **rescore**, sparse vectors, zone-map metadata pruning, bounded graph BFS/witnesses, `vec_rrf()`, and Storage Provider ABI v3. |
| **Rust search engine** | `engine/` | Modular workspace (`vecsearch-dsl`, `vecsearch-query`, `vecsearch-core`, `vecsearch-server`, `vecsearch-wasm`): hash/tenant/time sharding, FTS5 + vector hybrid search, hot/cold `.vseg` tiering, Session undo, ES/OS HTTP REST, CLI, read-only by default stdio MCP, [graph queries](docs/graph.md), and immutable snapshot export. |
| **Browser WASM worker** | `engine/crates/vecsearch-wasm/` | Zero-bundler `wasm32-unknown-unknown` worker (~145 KiB gzipped) with split text/vector snapshots, int8 quantization, coordinated disjunctive BM25 + SymSpell fuzzy search, per-field boosts, and UTF-16 highlight snippets. |
| **Hybrid Lance storage** | `lance/` | Optional `dist/vec0_lance` build adding `lance0` virtual tables for vectors and large blobs backed by [Lance](https://lancedb.github.io/lance/) inside SQLite transactions. |
| **Bindings & bundles** | `bindings/{rust,python}/`, `scripts/` | Self-contained Cargo package (with vendored amalgamation), Python package, and relocatable project-local bundles (`scripts/local_bundle.py`). |

## Architecture

Dependencies flow downward into the SQLite-only C core: Rust, Lance, and browser components build on top of it, never the reverse. See [ARCHITECTURE.md](ARCHITECTURE.md) for shadow-table schemas, transaction semantics, and build contracts.

```mermaid
flowchart TB
  subgraph Workspace["Rust Workspace (engine/)"]
    direction TB
    Server["vecsearch-server (CLI, HTTP REST, MCP)"]
    Core["vecsearch-core (Shards, FTS5 + Vector, Tiering, Undo, Graph)"]
    Query["vecsearch-query (Query Planner, BM25, Snapshots)"]
    DSL["vecsearch-dsl (Query & Schema DSL)"]
    Wasm["vecsearch-wasm (Zero-Bundler Browser Worker)"]
    TraceMCP["trace-mcp (Trace MCP)"]
    TraceStore["trace-store (Session Analytics)"]
    Ledger["evidence-ledger"]

    Server --> Core
    Server --> DSL
    Core --> Query
    Core --> DSL
    Query --> DSL
    Wasm --> Query
    Wasm --> DSL
    TraceMCP --> TraceStore
    TraceStore --> Ledger
  end

  subgraph Integration["Bindings & Hybrid Extension"]
    direction LR
    RustBind["bindings/rust (sqlite-vec crate)"]
    PyBind["bindings/python (loadable wheel)"]
    Lance["lance/ (dist/vec0_lance: lance0 + Provider)"]
  end

  subgraph Native["Native C Core (SQLite-only dependency)"]
    direction LR
    CCore["sqlite-vec.c / sqlite-vec-*.c (vec0: Flat, HNSW, DiskANN, IVF, Sparse, Graph BFS, vec_rrf)"]
    StorageABI["Storage Provider ABI (sqlite3_vec_storage_methods)"]
    CCore --> StorageABI
  end

  subgraph Storage["Persistence & Snapshots"]
    direction LR
    SQLite[("SQLite DB (Shadow Tables, FTS5, Sessions)")]
    Segments[("Cold .vseg & Browser .vsnap / .vvec")]
    LanceDS[("Lance Datasets")]
  end

  Core --> RustBind
  Core --> Segments
  Server -. "export-snapshot" .-> Segments
  Wasm -. "loads" .-> Segments
  TraceStore --> SQLite

  RustBind --> CCore
  PyBind --> CCore
  Lance --> CCore
  Lance --> StorageABI
  Lance --> LanceDS
  CCore --> SQLite
```

## Quick Start

### 1. Native C Core

Check prerequisites (read-only) and run the native contributor bootstrap into a fresh directory:

```sh
python3 scripts/bootstrap.py
# On a fresh checkout without vendor/, fetch SQLite 3.45.3 explicitly first:
bash scripts/vendor.sh

python3 scripts/bootstrap.py dev --output /tmp/sqlite-vec-dev
/tmp/sqlite-vec-dev/sqlite3 :memory: 'SELECT sqlite_version(), vec_version();'
```

Or run C unit tests directly:

```sh
just test-unit
```

For deterministic cutoff ties on macOS arm64, see
[adaptive exact flat retrieval](ARCHITECTURE.md#adaptive-exact-flat-retrieval).
It orders float32 L2 matches by exact squared distance and signed row ID.

### 2. SQL Example (`vec0` + HNSW + RRF Hybrid)

```sql
.load ./dist/vec0

CREATE VIRTUAL TABLE vec_docs USING vec0(
  embedding float[768] indexed by hnsw()
);
CREATE VIRTUAL TABLE fts_docs USING fts5(body);

WITH knn AS (
  SELECT rowid, row_number() OVER (ORDER BY distance) AS r
  FROM vec_docs WHERE embedding MATCH :q_vec AND k = 50
),
fts AS (
  SELECT rowid, row_number() OVER (ORDER BY rank) AS r
  FROM fts_docs WHERE fts_docs MATCH :q_text LIMIT 50
)
SELECT coalesce(knn.rowid, fts.rowid) AS rowid,
       vec_rrf(knn.r, fts.r) AS score
FROM knn FULL OUTER JOIN fts ON knn.rowid = fts.rowid
ORDER BY score DESC
LIMIT 10;
```

See the [Hybrid Search Guide](https://github.com/cercova-studios/sqlite-vec/wiki/Hybrid-Search-Guide) on the wiki for scoped eligibility filtering with `EXISTS` and `rowid IN`.

### 3. Rust Engine & Browser WASM Worker

```sh
# Run the Rust workspace test suite (offline)
cargo test --manifest-path engine/Cargo.toml --offline

# Build the size-optimized zero-bundler WASM browser worker (~145 KiB gzip)
cargo build --manifest-path engine/Cargo.toml -p vecsearch-wasm   --target wasm32-unknown-unknown --profile wasm-release --offline

# Export a split text + int8 vector snapshot for browser search
cargo run --manifest-path engine/Cargo.toml -p vecsearch-server --   export-snapshot <index> --fields kind,title,url,passage   --out site.vsnap --vectors-out site-vec.vvec --quantize int8
```

### 4. Hybrid Extension (`vec0` + `lance0`)

Requires Rust and `protoc`. `just hybrid` builds `dist/vec0_lance`, letting `vec0`, `lance0`, and ordinary SQLite tables share one database and transaction:

```sql
CREATE VIRTUAL TABLE emb USING vec0(v float[768] indexed by hnsw());
CREATE VIRTUAL TABLE docs USING lance0('/data/docs.lance', 768);

SELECT d.rowid, length(d.payload), e.distance
FROM emb e JOIN docs d ON d.rowid = e.rowid
WHERE e.v MATCH :query AND e.k = 10;
```

See [lance/README.md](lance/README.md) for build and transaction details.

### 5. Installation & Packaging

- **Rust:** Pin `cercova-studios/sqlite-vec` as a Git dependency — see [bindings/rust/README.md](bindings/rust/README.md).
- **Python:** Install from Artifact Registry, a wheel, or a pinned Git revision — see [bindings/python/README.md](bindings/python/README.md).
- **Standalone CLI / MCP bundle:** Build a relocatable bundle from committed `HEAD` — see [docs/local-bundle.md](docs/local-bundle.md).

## Documentation & Tracking

| Resource | Purpose |
| --- | --- |
| [ARCHITECTURE.md](ARCHITECTURE.md) | Internal C/Rust/Lance boundaries, shadow tables, and build contracts |
| [AGENTS.md](AGENTS.md) & [docs/agent-onboarding.md](docs/agent-onboarding.md) | Contributor setup, verification routes, and project skills (`.agents/skills/`) |
| [Project Wiki](https://github.com/cercova-studios/sqlite-vec/wiki) | Design rationales (`Technical-Decisions`), [Roadmap](https://github.com/cercova-studios/sqlite-vec/wiki/Roadmap), [Development Handoff Archive](https://github.com/cercova-studios/sqlite-vec/wiki/Development-Handoff-Archive), and [Reproducing Experiments](https://github.com/cercova-studios/sqlite-vec/wiki/Reproducing-Experiments) |
| [GitHub Issues](https://github.com/cercova-studios/sqlite-vec/issues) (`gh issue artifact`) | Tracked experiments (`label:experiment`), bug/fuzzing queues (`label:bug`, `label:fuzzing`), and roadmap slices (`label:roadmap`) using `.github/ISSUE_TEMPLATE/` |
| [experiments/](experiments/README.md) | Reusable micro-benchmarks (`experiments/micro/`) |

## License

Dual-licensed under [Apache-2.0](LICENSE-APACHE) and [MIT](LICENSE-MIT). Derived from [`asg017/sqlite-vec`](https://github.com/asg017/sqlite-vec) by Alex Garcia.
