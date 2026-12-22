# `sqlite-vec` Architecture

Internal documentation for how `sqlite-vec` works under-the-hood. Not meant for
users of the `sqlite-vec` project, consult
[the official `sqlite-vec` documentation](https://alexgarcia.xyz/sqlite-vec) for
how-to-guides. Rather, this is for people interested in how `sqlite-vec` works
and some guidelines to any future contributors.

Very much a WIP.

## Builds

The root `justfile` defines contributor, test and release build commands.
`scripts/build_native.py` generates the extension header and builds native
artifacts. The optional Nix shell supplies just, Python, Git, a C compiler,
curl and unzip on Linux and macOS. The lock pins tool inputs. Host SIMD
selection, vendor SQLite and working-tree sources remain separate inputs.

`scripts/bootstrap.py` reports prerequisites by default. Its `dev --output PATH`
route uses just to build working-tree C sources in a fresh output directory.
It enables FTS5 and runs C unit and in-memory vector/FTS5 checks. Existing
destinations are rejected, and a failed build retains the log. See
[portable agent onboarding](docs/agent-onboarding.md).

The explicit `scripts/vendor.sh` setup downloads SQLite 3.45.3 into a temporary
directory, fails on download/HTTP/extraction errors, and copies extracted files
into `vendor/` only after extraction succeeds. It resolves the checkout from its
own path and removes its temporary download on exit.

- **C core** (`sqlite-vec.c`, `sqlite-vec-*.c`): `just loadable`, `static`,
  `amalgamation`. It depends only on SQLite, so it can ship as a single file.
- **Hybrid** (`lance/`, `just hybrid` → `dist/vec0_lance`): a Rust crate whose
  `build.rs` compiles the C core in, so one library registers `vec0` and
  `lance0`. Dependencies point only one way: Rust may use the C core, but the
  C core never depends on Rust, Lance or protoc.

The hybrid build also compiles `lance/src/vtab.c`, a private bridge for the
variadic `sqlite3_vtab_config` call. The loadable Rust FFI wrapper omits its
variadic argument; the bridge enables SQLite constraint handling for `lance0`.

`just test-unit` compiles and runs the C tests with bundled SQLite and
experimental IVF. The harness includes the C core directly and rejects
`NDEBUG` builds so assertions run.

The native builder watches the modular C sources and each artifact's input
headers and vendor sources. It checks file timestamps and publishes each
artifact after its build succeeds. Directory timestamps do not trigger
rebuilds. Use a fresh `prefix` when changing the compiler, flags or profile.
`just static` stages `dist/sqlite-vec.h` beside the archive, and `just cli`
produces `dist/sqlite3` with automatic extension registration.

`just rust-deps` refreshes the committed Cargo package's amalgamation, headers
and licenses. The same sources also serve the fork's Python package. Cargo
consumers need Cargo and a C compiler. `just test-packaging` exercises isolated
C consumers and incremental invalidation. `just test-rust-packaging` checks
freshness, registration, archive contents, a pinned Git consumer and flat
vec0 file interchange with 0.1.9.

`just wasm` builds the extension archive with Emscripten and invokes SQLite's
own generated Make rules to produce `dist/.wasm/sqlite3.mjs` and `sqlite3.wasm`.

The Rust binding exposes the C initializer with its three pointer arguments and
SQLite result code. Callers can register on each live connection from their linked
SQLite runtime. The static archive contains no SQLite implementation; the
application supplies one runtime, including through rusqlite's bundled feature.
Apple system SQLite rejects process-global `sqlite3_auto_extension`;
per-connection registration works without dynamic extension loading. Tests retain
auto-extension registration on hosts that support it. See
[Rust registration](bindings/rust/README.md).

The root Python package builds a SQLite loadable library from the same committed
`bindings/rust` C amalgamation and headers. `setup.py` uses setuptools to compile
portable scalar kernels, with no Python C API or bundled SQLite runtime. Wheels
carry `py3-none` plus a platform tag; `bindings/python` provides the existing
serialization helpers and explicit per-connection `load`/`get_loadable_path` API.
The application enables and disables extension loading. The package retains the
`sqlite-vec` distribution name with a `+cercova.1` local version suffix; consumers
select an explicit fork source. Native input refresh is shared with Rust.
`tests/python-packaging.py` builds a source archive and wheel, checks the wheel's
platform/ABI tags, and verifies installation, extension loading and one HNSW query
in a disposable Python environment. Shared-source freshness remains covered by
`tests/rust-packaging.py`. See the
[Python package guide](bindings/python/README.md).

`scripts/local_bundle.py` builds a project-local bundle from committed HEAD in a
temporary source tree and fresh Cargo target directory. It stages the native
SQLite CLI (vendor SQLite with FTS5), the existing read-only Rust CLI/MCP adapter,
loadable/static libraries, C amalgamations/headers, licenses and usage documents.
The default and experimental IVF profiles use isolated builds. Core dependencies
remain SQLite-only; the adapter continues to bundle its own SQLite version.
The manifest records both SQLite versions, native flags/capabilities, compiler
versions, exact source/vendor input hashes and installed artifact hashes/sizes.
The builder, guide and `examples/bundle-consumer/app.py` starter are copied from
the invoking checkout; their artifact hashes identify those bytes separately from
the compiled source revision. The installed `examples/app.py` runs from beside
the bundle, using its native CLI against fresh project-local fixtures. Independent
Python distances check KNN results; reopen, rollback and backup/restore are checked
without a model, Python SQLite extension loading or source-checkout dependency.
Existing destinations are rejected; a manifest is written last as the completion
marker. Failed builds retain their log. Installed verification reads hashes only;
it does not authenticate an untrusted bundle. See [local bundles](docs/local-bundle.md)
and `tests/bundle.py` for relocation, failure and backup/restore checks.

`lance0` follows the same transaction rules as the vec0 index caches: rollback
and `xRollbackTo` undo pending state, and SQLite's shadow table
`<name>_lance` records which Lance version is committed (see `lance/README.md`).
`tests/test-hybrid.py` checks the shared vector format, queries that join both
table types, and transactions that write to both.

### Storage providers

`sqlite3_vec_storage_methods` (in `sqlite-vec.h`) lets a vec0 table keep its
auxiliary columns outside the `<table>_auxiliary` shadow table, declared with
`storage=<name>` and an optional `storage_uri='...'`. A provider registers per
connection with `sqlite3_set_clientdata(db, "sqlite-vec-storage:<name>", ...)`
(SQLite 3.44+), so the C core has no global state and no link-time dependency
on any provider. Without a registered provider, CREATE fails with a message
naming the build that has one.

vec0 forwards all writes, reads (`xColumn`, plus `xPrefetch` with a KNN
query's result rowids) and transaction callbacks (`xSync`, `xCommit`,
`xRollback`, `xSavepoint`, `xRelease`, `xRollbackTo`) to the provider. vec0 sets
`xSavepoint`/`xRelease` so SQLite reports statement rollbacks to it.

The Lance provider (`lance/src/provider.rs`) and `lance0` share
`lance/src/store.rs` (`LanceStore`), the one implementation of the Lance commit
rules. Its shadow table `<table>_storage` records the committed Lance version and
the dataset location.

`lance0` checks rowid uniqueness against pending changes and the recorded Lance
version before changing rows. Its ID-only lookup does not read vector/BLOB payloads.
SQLite handles ABORT, IGNORE, FAIL and ROLLBACK conflicts; REPLACE overwrites the
existing identity. Rowid-changing updates preserve unchanged column values. vec0
already enforces identity through its SQLite rowid map and needs no extra lookup.
Rowid filter literals use an explicit integer cast for `i64::MIN`, which Lance's
parser otherwise rounds through floating point.

The provider checks SQLite conversion buffers before constructing Rust slices,
preserves `SQLITE_NOMEM`, and rejects invalid UTF-8 TEXT. SQL NULL, empty TEXT and
empty BLOB remain distinct. Conversion failure stages no provider mutation.
When SQLite first enlists a store inside nested savepoints, the store records the
unannounced outer savepoints too. Releasing the inner scope cannot discard the undo
history needed by an outer rollback.

Both entrypoints route DROP through `LanceStore::destroy`: only the SQLite version
table is removed, so rollback and WAL readers retain their dataset files. Committed
DROP also retains local/remote files; no automatic filesystem cleanup is performed.
DROP refuses uncommitted writes/maintenance to that store because a recreated vtab
cannot recover its pending map. vec0 calls the provider before changing other shadow
tables so that refusal cannot invalidate pending state. A failed `vec0Destroy`
retains the live vtab; only successful destruction frees it. `lance0` removes its
`<table>_lance` version table through the same lifecycle method.

Storage ABI version 2 adds the optional `xCommand` callback. The C core checks
`iVersion >= 2` before reading it; providers using version 1 still support their
original operations. Commands unknown to the C indexes are forwarded to storage.
The Lance provider and `lance0` accept `optimize`, which requests file compaction
and rowid-index maintenance during `xSync`. Savepoint rollback restores the
request state, and transaction rollback discards it. Maintenance retains old
Lance versions so readers and failed commits can still use the recorded version.

For `lance0`, `optimize` also builds an IVF_HNSW_SQ index named `vector_idx` on
`vector` at 16,384 rows, or updates that index if it already exists. This is
opt-in: writes alone never create it. `LanceStore::ann_column` is set only by
`lance0`; vec0 storage providers keep their existing C index behavior. Vector
maintenance follows compaction in `xSync` and shares its recorded-version rules.
Lance scans unindexed changes alongside indexed data; the virtual table merges
pending writes as before.

The index uses L2, 8-bit scalar quantization, Lance's default HNSW construction
parameters, and `clamp(rows / 256, 1, 256)` IVF partitions. Search starts at 32
partitions, permits adaptive expansion for prefilters, and reranks four times
the requested candidates using original vectors (`ef >= max(128, 4*k)`). Returned
distances remain L2; indexed neighbor selection is approximate. Small tables and
tables without a vector index continue to scan exactly.

## Experiments & benchmarks

Reusable micro-benchmarks live under `experiments/` (for example `experiments/micro/`).
Experiment reports, protocols, and receipts are tracked on
[GitHub Issues (`label:experiment`)](https://github.com/cercova-studios/sqlite-vec/issues?q=label%3Aexperiment)
with attachments managed via `gh issue artifact`, and indexed in the wiki's
[Reproducing-Experiments](https://github.com/cercova-studios/sqlite-vec/wiki/Reproducing-Experiments)
page. Active experiments keep their scratch inputs outside tracked source directories.

## Engine MCP tools

`vecsearch mcp` exposes `indices`, `search`, `identifier`, `fetch`, `get`,
`traverse`, `reach` and `witness` by default. For a trusted client,
start `vecsearch mcp --allow-writes` to also enable `create_index`, `bulk`,
`undo` and `optimize`. The flag applies to the whole server process.
`engine/crates/vecsearch-server/src/mcp.rs` checks each call against the same
catalog it lists, before starting a worker. Disabled and unknown tools return
JSON-RPC error `-32602`.

This controls tool access. The engine still opens its storage normally and
can create its data directory. CLI data commands and HTTP routes retain their
own behavior.

The [local bundle](docs/local-bundle.md) ships the engine as `bin/vecsearch`.
The DSL checks decoded JSON keys before building request maps. The stdio
transport checks raw MCP frames before SDK dispatch. Duplicate keys fail
even when the second spelling uses a Unicode escape.

### Scoped graph queries

The CLI and MCP use `vecsearch-core/src/graph.rs` for
[graph queries](docs/graph.md). The host imports one eligible node catalog
and edge relation as document `graph` per index. A single document read pins
both lists and their version. The engine validates all endpoints, charges
admission work and registers the static extension on a private in-memory
connection per call. Traversal merges minimum depths from native `graph_bfs`.
Witness passes remaining work and scratch bytes to `graph_witness`.
Cancellation interrupts only that call. No application database is attached.

### Indexed code citations

The [code search CLI](docs/code-search.md) imports a committed Git subtree.
`engine/crates/vecsearch-server/src/ingest.rs` pins HEAD once, reads regular
blobs by object ID and stores UTF-8 spans as ordinary versioned documents.
Each ID combines the repository-relative path and starting byte offset.
The server stores the revision, file and span SHA-256 digests, byte range and
line numbers with the text. Only the local CLI selects a folder.

`Engine::replace_documents` requires a nonempty snapshot and an exact schema
match on one local SQLite shard. In `vecsearch-core/src/shard.rs`, replacement
finds absent IDs inside the immediate write transaction. Upserts and deletes
use the same derived-index maintenance, Session capture and receipt as bulk.
Index creation is separate. A failed initial load can leave an empty index.

`vecsearch-server/src/citation.rs` checks each citation against the indexed
document and recomputes the span digest. One terms query reads a span batch in
one snapshot. A changed citation fails the batch before delivery. Missing
documents produce incomplete coverage. The host trusts the importer and index
writers for file identity. Fetch never opens paths supplied by the client.

For a simple single-term `body` match over code, the CLI and MCP server
select literal matching lines from the checked spans after ranking. Compact
citations bind the index and document ID to the SHA-256 digest of the full
serialized citation. Fetch recomputes the digest from the current span and
returns the full citation with its bytes. The digest detects changes and
does not authenticate writers. Detailed searches still return full citations.

`vecsearch-server/src/identifier.rs` uses `Engine::visit_sources` to read
all live documents in one local SQLite statement. The visitor holds the
reader lock. It collects the bounded code snapshot, then releases the lock
before file assembly and matching. The server checks span continuity, a
common revision and each file digest. Exact identifier search and file
fetch both use this path. The file check is SHA-256 over the compact JSON
array of index, path, revision and file SHA-256. Missing or changed files
reject the entire file batch.

For bounded identifier pages the cursor binds the line offset to the query
and the ordered file checks. A refreshed snapshot invalidates the cursor.
Each request still scans the bounded index. Before returning a bounded page,
`identifier` checks each file citation and numbered line against the same
assembled snapshot and reports verified counts. Passing the files and lines
to `fetch` runs the same check against a new snapshot.
Line pages limit cited text, line count and file count. Byte pages instead
count serialized rows and file citations, then trim trailing rows until
the full compact JSON response plus a newline fits. The server checks
the final encoded size before delivery. The byte budget excludes MCP
framing and its duplicate text representation. Neither mode bounds scan work.

For a Python `kind` filter, `vecsearch-server/src/python_sites.rs` parses
each indexed `.py` file with Tree-sitter in the Rust server. The parser
walks one tree at a time and counts matching identifier tokens per line.
The server includes the filter in cursor identity and scope in page sizing.
It rejects a syntax error before returning evidence. Lexical requests
skip parsing. The native SQLite extension has no parser dependency.

`vecsearch-server/src/evidence.rs` reports ranked pagination separately
from answer completeness. Known remaining hits set `has_more` to true.
Only a reliable exact end sets it to false. Offset pagination across
separate ranked calls does not pin a snapshot.

Single-shard top-level lexical queries probe one extra candidate. When it
exists, `hits.total.relation` is `gte` and the count is a lower bound. The
probe stays out of the ranked page and aggregates. Scatter/gather preserves
the lower bound when any contributing shard reports one.

## Native cold-search counters

Start the native HTTP server with `VECSEARCH_COLD_SEARCH_COUNTERS=1 vecsearch serve`.
Read `cold_search_counters` from `GET /_health`. Embedded callers can use
`Engine::enable_cold_search_counters` before sharing the engine, then call
`Engine::cold_search_counters` for a consistent snapshot. Collection defaults to off.

| Counter | What it counts |
| --- | --- |
| `queries` | Successful search requests, including searches that visit no cold segments. |
| `known_sparse_queries` | Requests where a cached sparse-field marker caused at least one local cold segment to switch from the bounded heap to full sort. |
| `cold_rows_scanned` | Physical document rows visited by local cold vector scans, including rows skipped by a filter, tombstone or missing vector. Repeated visits count again. |
| `known_sparse_rows_scanned` | Rows visited by those known-sparse fallback scans. |

Subtract two snapshots from the same engine instance to measure a traffic window.
Divide the known-sparse query and row deltas by their respective total deltas
when the denominator is positive. Each search counts once across clauses and
shards. The scan that first discovers a sparse field still uses the heap.
Filters, tombstones, other metrics and large `k` can select full sort independently
of sparsity and contribute only to the totals. Failed requests contribute nothing.
Counters live in memory for the lifetime of the engine. Remote shard scans belong
to the engine executing them.

## Local trace analytics

`engine/crates/trace-store` owns journal ingestion, read-only investigation
and retry reports. Its Codex and Claude Code adapters retain source offsets
and digests. Only the writer imports new records. The CLI and
`engine/crates/trace-mcp` share the same read operations.
For `trace_query`, `compact: true` omits the duplicate text on success.
The client still accounts for the full exchange.

`WindowReader` checks the requested snapshot and linked records before
returning an evidence window or direct citations. Event IDs are local to
a snapshot. Missing evidence leaves recovery unknown. Direct delivery counts
the request and final citations against one budget. The optional MCP
`trace_cite` tool projects only complete checked windows. It accounts for
the request and delivery plus both stdio frames. Client boundaries use
compact JSON in v1 or length-prefixed binary in v2. Both retain every
observation. V2 also checks the ordered IDs on the server. The client must
count its actual bytes and verify the ordered IDs before delivery. See the
[trace store guide](docs/trace-store.md) for scope and byte accounting.

`trace_store::diagnostics::inspect` reads one pinned JSONL prefix directly.
It checks Codex timing or Claude Code ancestry, matches requests and
compares successful same-target reads. The optional second `boundary`
line declares a Codex target. The reader separates declarations from
observed evidence and returns citations without raw payloads.
`diagnostics/target.rs` resolves relative paths against recorded absolute
POSIX directories or local file URIs. It labels literal command fallbacks
separately from harness-parsed reads. Script operands and single pytest
selectors identify command targets. Neither can serve as a read.
Literal Git and GitHub query selectors describe the failed command only.
They never supply a file identity or diagnostic output. This path
does not persist diagnostic content or change the agent store schema.

`trace_store::Request::Investigate` discovers failures across imported v4
sessions. The CLI and MCP call the same read path in
`engine/crates/trace-store/src/window/investigate.rs`. One read transaction
selects failed command completions and failed tool spans, checks applicable
links and projects only the cited observations. An unlinked command supplies
evidence about itself alone. Pages advance by run and event ID within one
snapshot. Each page cap covers one serialized result. For general
investigations, `window/investigate/compact.rs` encodes the same checked
citations as `f1`, sharing record coordinates and retaining every SHA-256.
The cursor binds the representation so a continuation cannot switch it.

For `Request::Delivery`, the trusted host can supply a journal manifest
and a cumulative exchange budget. `window/investigate/groups.rs` verifies
the imported prefixes and projects repeat chains from the diagnostic
reader. The MCP host chooses the manifest at launch. No tool argument
selects a path. `window/investigate/page.rs` binds the run selection and
cumulative debit to the continuation. For a cumulative budget, the shared
Rust `evidence-ledger` checks prior spend, framing and the serialized page
before delivery. Compact grouped delivery binds the
tuple format to the cursor and preserves whole groups, source pins and
diagnostic comparisons. The host must serialize calls and
prevent cursor replay. This read-only path stores no spending ledger.

## Local trace checkpoints

`engine/crates/trace-store/src/checkpoint.rs` persists a bounded read plan
and its ordered results in a separate, trusted SQLite file. The Rust host
supplies the scope and retains the SHA-256 ID of the original plan bytes.
Creation and resume set `synchronous=EXTRA` on the checkpoint connection.
In DELETE mode SQLite requests a directory sync after deleting the rollback
journal. Durability depends on the filesystem and device honoring sync requests.
Each advance takes an immediate transaction on that file, checks the
committed position and uses the existing pinned read path. The stored
prefix reconstructs `evidence-ledger` under the plan ID. Each slot represents
one requested read. A repeated event can occur in several reads. Slots never
identify events across runs or plans. The ledger charges the original plan
and one serialized answer. Answer delivery rechecks
the source and preserves incomplete coverage. A step error that the pinned
source reproduces ends the job with a recorded `failed` step. If checkpoint
initialization, persistence or commit fails after file creation, the host
receives `checkpoint_reopen_required`. The failed handle drops its connection.
Resume verifies the original job, source and committed progress before
returning a usable handle. A separate acknowledgement
allows at-least-once delivery across process exits. See the
[restart contract](docs/trace-store.md#resume-a-rust-investigation-after-a-crash).

The optional `linked_failures` policy orders named windows before context
reads on creation and resume. Only complete checked windows with an error
on every requested anchor can stop the plan early. The checkpoint derives
satisfaction from the committed prefix. Skipped context keeps coverage
incomplete and recovery stays unknown. Ordered plans remain the default.

## Optional search adapter

`examples/search-lab/src/lib.rs` exposes one host-side `Adapter::call` boundary
through JSON/JSONL CLI records and local stdio MCP tools in `src/main.rs`.
The optional Rust binary uses `rusqlite` with bundled SQLite and the official
`rmcp` SDK. Its dependencies are isolated from the C and hybrid builds.
Plain retrieval runs without a model runtime. Trusted host configuration
selects the database, native extension, corpus tables and fixed tenant/time scope.
The adapter loads the extension once per process, disables further loading and
enforces read-only access with SQLite read-only open flags, `query_only` and an
authorizer. A scoped extension-loading guard disables further loading even when
loading fails. One serialized connection serves both transports. MCP executes handlers on a blocking worker so the protocol loop can receive cancellation.

Each operation uses one explicit read transaction. Separate calls may observe
different commits. By default, search ranks eligible flat float/L2 vectors with scalar distance
SQL for deterministic cutoff ties. The optional top-level `exact_flat` setting
requires the [exact flat path](#adaptive-exact-flat-retrieval) on all configured
vector tables. The adapter validates the schema in one snapshot and rechecks its
generation in the query transaction. Reopen the adapter whenever SQLite changes
`schema_version`, including after `VACUUM` or the first `ANALYZE` that creates
statistics tables. Dense and hybrid requests use the native ordinals as vector branch
ranks. Callers cannot override the strategy. Keyword eligibility uses correlated `EXISTS`
inside the FTS branch before its candidate limit; vector eligibility retains
`IN`. The adapter combines branch ranks with RRF and fetches
evidence by stable corpus/document IDs. Traversal reuses distinct-node native BFS
over a configured edge source after checking its size and endpoint eligibility in
the same snapshot. Admission limits restrict supported workloads; they do not
provide hard native memory or work budgets for BFS. The typed `witness` operation uses the bounded native evidence helper with per-call budgets and MCP cancellation. See the adapter
[contract and runnable example](examples/search-lab/README.md).

A corpus can configure a trusted external command for the opt-in `cascade15`
search preset. The adapter bounds each hybrid branch and the fused shortlist
to 25 candidates. It copies scoped candidate text in the search snapshot and
ends the read transaction before spawning the command. The optional Rust
`minilm-cascade` executable uses the WANDS-fitted linear weights and runs pinned MiniLM on at most 15
candidates. The adapter validates the returned IDs and scores, and limits
command time and response size. MCP cancellation terminates the helper process.
Only the helper loads ONNX Runtime. The adapter, receipt replay and fixture
creator build without the `minilm` feature or model files.
With `persistent: true`, each corpus keeps one JSONL helper process and reuses its
loaded model across requests. It starts on the first nonempty cascade and is
reaped on adapter shutdown, cancellation, or helper error. The next use restarts
it without replaying the failed request.
The adapter still serializes operations on its connection. Plain RRF remains
available for every corpus. See the [preset contract](examples/search-lab/README.md#opt-in-to-cascade15).

`search-lab-receipt` measures retrieval, optional cascade scoring and revision
repair over the adapter's public JSONL CLI. It records cold and warm runs
separately and evaluates reranking thresholds offline. Receipt replay cannot
activate a live reranking gate.

Code corpora can opt into revision-aware source spans. The host indexes file
bytes and their revision in ordinary SQLite tables. Search and traversal attach
the repository, path, revision, full-file SHA-256 and byte/line coordinates to
each returned document. Fetch checks the complete span and current eligibility
in its own read transaction. It returns the cited bytes or rejects the batch.
The adapter reads source bytes only from the index.

Corpora with source spans can configure the opt-in `revision_repair` search
preset. It packs the first four hybrid document hits in rank order (up to four
spans and 128 tokens) before consulting a separately configured edge corpus
with the same scope and embedding space; edge hits never reserve packet slots.
Callers must set explicit `revision_intent` (`current` or `compare`), with
optional `evictable_span_ids` (up to four) in `compare` mode. A top-six edge
qualifies only when registered, its subject or configured `subject_aliases`
matches a contiguous sequence of whole query tokens, and its verified anchor
matches repository, path, revision, full-file SHA-256 and byte containment.
In `current` mode, the adapter replaces matched obsolete spans in place with
the full approved passage or registered anchor excerpt (or drops obsolete spans
on overflow). In `compare` mode, it preserves both sides or returns the base
packet with `comparison_incomplete` after trying allowed evictions from lowest
to highest base rank. Supplemental counterpart reads use the same source
validation, eligibility, per-transaction digest cache and SQLite snapshot as
search, and return `stale_span` with no partial packet on mismatch.
The request can opt into a registered approved signature after a successful
repair. It is a range in the same validated approved file. The adapter adds it
only if the existing evidence plus the signature fits the packet budget.
See the [preset contract](examples/search-lab/README.md#opt-in-to-revision-repair).

## Experimental task writer

`examples/write-prototype` is a separate Rust library over fresh ordinary SQLite
task fixtures. `Writer` owns one write connection; it does not share or weaken the
read-only adapter connection. `BEGIN IMMEDIATE` serializes revision checks, task
mutations, monotonic sidecar versions/tombstones, Session capture, changed-row
indexes and immutable retry receipts. Undo inverts canonical ordinary values only and
allocates a new revision. Uncertain commit/rollback outcomes discard the connection.
Its schema marker/version checks reject unsupported fixtures; they are not an audit
security boundary. Byte/row limits bound admitted data and capture output, not SQLite
RSS. The library has no transport routes.

Fresh schema-version-2 indexed fixtures opt into host-selected model identity and
dimensions through unsafe constructors that load a trusted ABI-compatible vec0
library. Prepared embeddings are computed outside the transaction. Canonical
`source_vectors` records little-endian float32 values/model IDs beside task text;
Session captures these two ordinary tables only. FTS5 `lexical`, exact L2 vec0
`vectors` and `index_state` are rebuilt per source change in the same transaction,
including selective undo. Logical derived rows are validated before managed writes
and source reads. Source epochs advance on content/vector/liveness changes, while
claim/undo-claim changes only task revision and never rewrites indexes. Derived
state has no foreign key into transient Session application; canonical foreign keys
remain checked. There is no existing-data migration or model runner.

The prototype pins rusqlite 0.40.2 because the adapter's 0.41 Session feature currently
cannot resolve bindgen 0.73. The adapter's dependencies and default tools remain
unchanged. See [prototype scope and checks](examples/write-prototype/README.md) for
the version-split removal condition, failure behavior and resource limits.

## Graph traversal

`sqlite-vec-graph.c` registers `graph_bfs` and `graph_shortest_path` over a selected
ordinary edge table/view. Native node IDs are signed 64-bit integers scoped by the
selected source and columns; no catalog or type binder is implied. BFS emits each
reachable node once with minimum hop distance and includes its anchor at zero,
even when absent from the edge source. The path helper returns one shortest node
sequence, including a zero-step sequence for equal endpoints. Neither helper
returns edge identities or path multiplicities.

Each connection caches up to eight CSR graphs with at most 16 MiB of resident adjacency allocations, measured with `sqlite3_msize`. LRU eviction enforces both bounds; an oversized graph is used uncached. Build scratch, the new graph before admission and cursor output are outside the resident-cache bound. `graph_cache_bytes()` reports retained adjacency bytes. Write transactions rebuild rather
than reuse cached adjacency so own writes and savepoint rollback remain visible.
The `graph_bfs` cursor emits rows as it visits nodes, so SQLite can stop
traversal early for queries such as an unordered `LIMIT` or `EXISTS`.
This can save traversal work after the graph is loaded. The search-lab
[graph contract and fixtures](examples/search-lab/graph-semantics.md) distinguish
these native semantics from catalog admission, typed fixture identities, scoped
subgraphs and SQL bag/optional-binding behavior. Its independent all-pairs oracle
is test-only. Optional corpus graph mappings enable the `g1/1` typed `reach`
operation, which binds one node and edge type to the configured tables, checks
their schema in the operation's read transaction, and lowers to scoped native BFS.
It supports outgoing minimum-hop reachability only; it is not a general GraphIR
compiler and adds no dependency to the C core.

## `vec0`

### Shadow Tables

#### `xyz_chunks`

- `chunk_id INTEGER`
- `size INTEGER`
- `validity BLOB`
- `rowids BLOB`

#### `xyz_rowids`

- `rowid INTEGER`
- `id`
- `chunk_id INTEGER`
- `chunk_offset INTEGER`

#### `xyz_vector_chunksNN`

- `rowid INTEGER`
- `vector BLOB`

#### `xyz_auxiliary`

- `rowid INTEGER`
- `valueNN [type]`

#### `xyz_metadatachunksNN`

- `rowid INTEGER`
- `data BLOB`

#### `xyz_metadatatextNN`

- `rowid INTEGER`
- `data TEXT`

### Numeric metadata zone maps

For tables with the modern hidden command column, the existing
`xyz_info(key TEXT PRIMARY KEY, value ANY)` table also holds
`zonemap_<metadata-index:02d>_<chunk-id>` entries for INTEGER, FLOAT and BOOLEAN
metadata in new chunks. Each populated entry is a 16-byte native-format BLOB:
minimum and maximum as two int64 values, or two doubles for FLOAT. A NULL entry
marks a new empty chunk until its first metadata write. TEXT keeps its normal
filtering path; partition predicates already filter `xyz_chunks` in SQL.

`vec0_new_chunk` seeds these entries, `vec0_write_metadata_value` widens them,
and whole-chunk deletion removes them. Ordinary deletes leave bounds unchanged:
the validity bitmap removes deleted rows, so wider bounds only cost pruning
opportunities. The stats writes share SQLite's statement, savepoint and transaction
rollback. No stats values are cached in memory; the two cached prepared statements
are finalized by `vec0_free_resources`, including on rename.

`vec0Filter_knn_chunks_iter` rejects a chunk before opening metadata blobs only
when a bound proves a numeric comparison or integer IN filter cannot match.
Integer comparisons retain all 64 bits. Missing, NULL, invalid-length or reversed
bounds use normal filtering. Existing chunks without stats are not backfilled,
and writes never initialize missing stats from a single row of an existing chunk.
This pruning applies to the flat chunk scan; index-specific ANN paths are unchanged.

Before writing a database with an older extension that does not maintain zone
maps, remove its `zonemap_*` entries from each vec0 `_info` table. Otherwise a
later reader could trust bounds made stale by those writes. Direct shadow-table
metadata writes likewise bypass maintenance and are unsupported.

#### `xyz_hnsw_nodesNN`

One row per vector in an `indexed by hnsw(...)` column.

- `rowid INTEGER PRIMARY KEY`
- `level INTEGER`: the node's top HNSW layer
- `vector BLOB`
- `UNIQUE (level, rowid)`: the entry point is the first row of this index in
  descending order, so it is never stored separately

#### `xyz_hnsw_edgesNN`

`WITHOUT ROWID`, one row per node per layer.

- `rowid INTEGER`, `level INTEGER` (primary key)
- `neighbors BLOB`: packed `i64` rowids

Connections cache these rows in memory (`cache_mb`). Node/vector writes remain
immediate. Neighbor-list edits update the cache and mark the list dirty, so
queries and subsequent graph edits see uncommitted changes without replaying a
separate operation queue. Each dirty list is written once per flush, during
`xSync`, `xSavepoint`, before eviction or a cache-setting change,
and when a rebuild finishes. `cache_mb=0` retains immediate neighbor writes.
The cache budget is checked between operations, so one operation can exceed it.

`xSavepoint` flushes older dirty lists before the new SQLite rollback boundary;
statement savepoints therefore bound batching too. Full transaction rollback
and ordinary `ROLLBACK TO` clear the cache after SQLite restores shadow tables,
including flushed lists. A nested edge-write rollback during an active flush
retains every HNSW column's cache, so retry preserves all pending lists.
Full rollback always clears caches, including during a flush; cache objects
remain allocated while their contents are reset. Flush errors propagate to
the caller; a failed `xSync` aborts the transaction. Dirty flags are cleared
only after the entire cache flush succeeds. The pager's data version
invalidates cached rows after another connection commits. Deleted nodes have
their pending lists canceled, so a
later flush cannot recreate their edges. This changes write scheduling, not
the persisted graph format or neighbor-selection algorithm.

`xRelease` leaves dirty lists pending: SQLite has already released its
shadow-table savepoint before this callback, so it is too late for a fallible
flush there. Opening a new savepoint flushes prior edits before that boundary.

### DiskANN search visits

`diskann_search` bounds its candidate list by the search-list size, but can
visit more unique nodes than that size. Its per-search `DiskannVisitedSet`
grows when half full and retains every visited rowid, including zero. Search
records a visit before reading the node's edges, so dropped candidates and
missing nodes cannot cause repeated expansion.

Visited-set memory grows with unique visits. Resizing temporarily holds both
slot arrays; allocation failure returns `SQLITE_NOMEM` and frees the search
state. Failed growth leaves the existing set intact. This state is local to
one search and does not change the persisted graph format or SQL options.

### Flat-vector write batching

For vector columns stored in `xyz_vector_chunksNN`, `Vec0FlatWrite` buffers
one contiguous byte range per column, up to 64 KiB. Consecutive writes to the
same chunk append to that range. A chunk switch, gap, overlap or full buffer
flushes the prior range through one blob write. Chunk/rowid validity, rowid
mappings, metadata and auxiliary writes remain immediate SQLite writes.
Blob lengths are checked when a range starts and again when it flushes.

Reads (`xFilter` and `xColumn`), commands, `xSavepoint`, `xSync`, rename and
deletion flush pending vector bytes before using the existing read/write
paths. This preserves read-your-writes; a read can incur flush latency or
report a write error. `xRelease` leaves pending ranges alone. SQLite rolls
back flushed bytes, while `xRollback` and `xRollbackTo` discard later buffered
bytes. An active flush owns its detached range across SQLite callbacks, and
a transaction generation prevents restoring data after a full rollback.

The existing limit of 16 vector columns bounds payload memory to 1 MiB per
table; smaller chunks allocate smaller buffers. Buffers are cleared after
successful flushes and do not cache other connections' committed data.
Storage providers, rescore, IVF and graph indexes keep their own write paths.
The persisted vector/chunk format and public SQL options are unchanged.

### Flat-vector KNN reads

The flat chunk scan applies validity, rowid and metadata filters before reading
vector payloads. Empty candidate chunks are skipped. `vec0_read_vector_chunk`
uses the resulting bitmap to read contiguous runs of surviving vectors through
SQLite's incremental BLOB API, keeping each vector at its normal buffer offset.
Distance calculation, distance predicates and top-k merging use the same bitmap
and ranking code as whole-chunk reads. Partition predicates still select chunks
in SQL, and text IDs still resolve through the shared rowid-IN collection.

The reader keeps whole-chunk reads when more than one-eighth of slots survive,
or when surviving bytes plus 64 KiB per read run reach the full chunk size.
This private cost heuristic avoids many small BLOB calls; it is not a SQLite
page-size assumption or a runtime option. The existing full-chunk scratch buffer
is retained. No new cache, rowid mapping or persisted state is introduced.
`xFilter` flushes pending flat writes before either read strategy, so own writes,
savepoints and rollback continue through the existing SQLite transaction path.
BLOB length checks and read failures retain the whole-chunk error path.

### Adaptive exact flat retrieval

Build on macOS arm64 with SQLite 3.38 or later using
`CFLAGS=-DSQLITE_VEC_ENABLE_EXACT_FLAT=1 just prefix=exact loadable`.
Default builds and other production targets omit the extra hidden columns.
This feature is independent of the bounded `vec_strict_knn` aggregate.

```sql
CREATE VIRTUAL TABLE items USING vec0(embedding float[2]);
INSERT INTO items(rowid, embedding) VALUES (20, '[1,0]'), (10, '[1,0.000000001]');
SELECT rowid, distance, exact_rank FROM items
WHERE embedding MATCH x'0000000000000000' AND exact_k = 1
ORDER BY exact_rank;
```

Row 20 wins even though both distances round to 1. Bind a finite float32 BLOB
and an integer `exact_k` from 1 through 4096. Use one native flat L2 float32
column (1–4096 dimensions), implicit signed rowid and no additional columns.
Names that collide with `exact_k` or `exact_rank` disable the feature for that
table. To filter before cutoff, use one integer ID with `rowid = ?` or an
integer set with `rowid IN (...)` or `rowid IN (SELECT id FROM eligible)`.
SQLite rewrites a singleton list as equality. NULLs contribute no IDs.
With an explicit multi-value IN or subquery, SQLite applies a lookup join
on rowid after cutoff. Other filters, MMR and ordinary `k`
cannot be combined with this plan. Apply pagination outside a materialized
result and order by the one-based rank. Distance is for display only. A
selected distance outside float32 range fails the query.

The MATCH payload in `idxStr` starts with `R` only for explicit `exact_k`.
Projection alone leaves ordinary queries unchanged and returns NULL for rank.
The existing chunk bitmap and transaction path feed `sqlite-vec-exact.c`.
Its max-heap retains at most k keys (88 bytes each on arm64) ordered by exact
squared distance then signed rowid. Binary64 estimates discard only candidates
separated from the cutoff by a conservative margin. Other candidates use
integer arithmetic in units of 2^-298. Unsupported floating-point modes
disable pruning. No persisted index or migration is required.

### IVF cell write batching

The experimental IVF build stores up to 64 vectors per packed cell in
`xyz_ivf_cellsNN`, with validity bits, rowids and quantized or original vectors.
`IvfWriteBuffer` holds at most 64 changed cells and 8 MiB per table across vector
columns. Inserts choose an unused validity bit; deletions clear that bit and
decrement the live count. The count is not a slot offset. Rowid mappings and
quantized columns' original-vector KV writes remain immediate SQLite writes.

During centroid training, each new cell fills consecutive slots from zero.
`ivf_train_write_cell` clears unused vector bytes before storing the full cell
so a partial cell cannot retain bytes from a previous use of the buffer.
After deletion, live slots can have gaps. Readers must use the validity bits.

`ivf_flush` writes each buffered cell with one UPDATE and clears the buffer
after success. It runs in `xSync`, before opening savepoints, before reads,
before rename, around centroid commands and when a new cell would exceed the
buffer limit. Reads therefore see pending writes through the existing query
paths. A read can incur write latency or report a flush error. No cell values
remain cached after a successful flush, so other connections' commits require
no separate cell-cache invalidation protocol.

`xRollback` and `xRollbackTo` discard pending cells after SQLite restores shadow
tables. `xRelease` does not flush. A flush owns its detached buffer while nested
SQLite statements run: a nested statement rollback preserves the pending
logical writes for retry, while a transaction rollback advances the buffer
generation and discards them. Flush failures cannot leave freed cells in use
or silently discard earlier pending vectors. Persisted cell formats, centroid
selection and quantizers are unchanged.

### idxStr

The `vec0` idxStr is a string composed of single "header" character and 0 or
more "blocks" of 4 characters each.

The "header" charcter denotes the type of query plan, as determined by the
`enum vec0_query_plan` values. The current possible values are:

| Name                       | Value | Description                                                            |
| -------------------------- | ----- | ---------------------------------------------------------------------- |
| `VEC0_QUERY_PLAN_FULLSCAN` | `'1'` | Perform a full-scan on all rows                                        |
| `VEC0_QUERY_PLAN_POINT`    | `'2'` | Perform a single-lookup point query for the provided rowid             |
| `VEC0_QUERY_PLAN_KNN`      | `'3'` | Perform a KNN-style query on the provided query vector and parameters. |

Each 4-character "block" is associated with a corresponding value in `argv[]`.
For example, the 1st block at byte offset `1-4` (inclusive) is the 1st block and
is associated with `argv[1]`. The 2nd block at byte offset `5-8` (inclusive) is
associated with `argv[2]` and so on. Each block describes what kind of value or
filter the given `argv[i]` value is.

A KNN plan needs its arguments: the MATCH on a vector column, `k`, and any
hidden parameter column declared after `k`. When one of them reads another table
of the query, SQLite also weighs plans that scan `vec0` before that table, in
which the argument is unusable. `xBestIndex` returns `SQLITE_CONSTRAINT` for
such a plan (`vec0_constraint_is_knn_argument`), so the planner takes one that
gives `vec0` every argument.

Filters on rowid, partition key, metadata and distance columns are left to the
plan. A filter whose value comes from another table is unusable in a plan that
scans `vec0` first, and SQLite takes such a plan whenever the query allows it,
in either FROM order, applying the filter to the k rows `vec0` returns. That
keeps a lookup join at k rows, and `vec0` cannot tell a lookup join from a
filter join: in

```sql
select v.rowid, c.name from v join categories c on c.id = v.category
where v.embedding match ? and k = 10
```

refusing the plan without `v.category = c.id` would run one KNN per
`categories` row and return 10 rows per category. A query that reads the other
table first, because that table supplies a KNN argument, a `CROSS JOIN` names it
first, or `vec0` is on the right of a `LEFT JOIN` with the filter in `ON`, has
the filter usable in every plan, so `vec0` runs once per row of that table and
applies the filter before the k. So does a correlated subquery, whose outer
columns are constants to `vec0`.

#### `VEC0_IDXSTR_KIND_KNN_MATCH` (`'{'`)

`argv[i]` is the query vector of the KNN query.

The remaining 3 characters of the block are `_` fillers.

#### `VEC0_IDXSTR_KIND_KNN_K` (`'}'`)

`argv[i]` is the limit/k value of the KNN query: the `k` of a `k = n`
constraint, or the `LIMIT n` of an `ORDER BY distance LIMIT n` query
(`SQLITE_INDEX_CONSTRAINT_LIMIT`, SQLite 3.38+; the planner only offers it
to a solitary `vec0` scan, so in joins use `k = n`). Exactly one of the two
must be present: both given, or neither, is an error at plan time — a KNN
query is never silently unbounded. A negative value (`LIMIT -1`) and a
`LIMIT + OFFSET` sum over the 4096 cap are errors at filter time.

The remaining 3 characters of the block are `_` fillers.

#### `VEC0_IDXSTR_KIND_KNN_OFFSET` (`'('`)

`argv[i]` is the `OFFSET m` of a `LIMIT n OFFSET m` KNN query, present only
after a `VEC0_IDXSTR_KIND_KNN_K` block sourced from `LIMIT`. `vec0` fetches
`n + m` rows; the constraint is passed with `omit = 0` so SQLite itself
skips the first `m` rows of the result.

The remaining 3 characters of the block are `_` fillers.

#### `VEC0_IDXSTR_KIND_KNN_ROWID_IN` (`'['`)

`argv[i]` is the optional `rowid in (...)` value, and must be handled with
[`sqlite3_vtab_in_first()` / `sqlite3_vtab_in_next()`](https://www.sqlite.org/c3ref/vtab_in_first.html).
The suffix is `___` for a list. In an exact plan, `=__` instead marks a
scalar rowid argument that bypasses the list iterator.

#### `VEC0_IDXSTR_KIND_KNN_PARTITON_CONSTRAINT` (`']'`)

`argv[i]` is a "constraint" on a specific partition key.

The second character of the block denotes which partition key to filter on,
using `A` to denote the first partition key column, `B` for the second, etc. It
is encoded with `'A' + partition_idx` and can be decoded with `c - 'A'`.

The third character of the block denotes which operator is used in the
constraint. It will be one of the values of `enum vec0_partition_operator`, as
only a subset of operations are supported on partition keys.

The fourth character of the block is a `_` filler.

#### `VEC0_IDXSTR_KIND_POINT_ID` (`'!'`)

`argv[i]` is the value of the rowid or id to match against for the point query.

The remaining 3 characters of the block are `_` fillers.

#### `VEC0_IDXSTR_KIND_METADATA_CONSTRAINT` (`'&'`)

`argv[i]` is the value of the `WHERE` constraint for a metdata column in a KNN
query.

The second character of the block denotes which metadata column the constraint
belongs to, using `A` to denote the first metadata column column, `B` for the
second, etc. It is encoded with `'A' + metadata_idx` and can be decoded with
`c - 'A'`.

The third character of the block is the constraint operator. It will be one of
`enum vec0_metadata_operator`, as only a subset of operators are supported on
metadata column KNN filters.

The foruth character of the block is a `_` filler.

## Bounded native graph evidence

`graph_witness(table, src_column, dst_column, id_column, source, target,
work, bytes)` returns a JSON array of `[node, incoming_edge_id]` pairs for one
unweighted shortest directed path. The first incoming edge is JSON null;
unreachable targets return `[]`. Equal endpoints return one node after validating
the source. Edge IDs must be unique non-NULL signed integers in the selected
relation; endpoints must also be non-NULL integers. Ties follow source scan order.
IDs are supplied by the host, which owns their persistence and graph scope.

The operation requires SQLite 3.41+, checks `sqlite3_interrupt` during native
loops, and consumes one work unit per scanned row or native comparison/visit,
including hash probes, index initialization and path output.
Budget exhaustion fails the entire result (`SQLITE_FULL` for work,
`SQLITE_TOOBIG` for memory); interruption returns `SQLITE_INTERRUPT`.
A single arena holds edge rows, hash/list indexes, BFS queue/parents and JSON construction, bounded
by `bytes` (128 through 64 MiB). SQLite VM/schema/SQL preparation memory, allocator
bookkeeping and the caller's returned-text copy are outside this payload limit.
This is not a process RSS limit. Source SQL work requires the host's SQLite
progress handler if a separate VM budget is needed.

This direct-only scalar function rebuilds from the current statement snapshot
and keeps no adjacency cache. Failure releases its state and writes no database
rows. Temporary indexes use the cached graph module's ID hash to validate edge
identity, locate outgoing edge lists and find visited nodes. The edge-ID lookup
scratch becomes the visited-node lookup after validation. Lists retain source
scan order; the selected parent chain is reversed for linear output construction.
Expected build/traversal work is linear in scanned edges and reached nodes;
adversarial hash collisions still consume the explicit work budget. Index scratch
uses additional payload bytes, so a graph may require a larger byte budget than
the former scan-based implementation. The payload ceiling and error codes remain
unchanged; no state is retained between calls.
The existing BFS/path helpers retain their traversal contracts. Their resident cache is byte-bounded separately; query work and temporary allocations remain outside that cache bound. The Rust adapter exposes this helper through typed `witness` requests. Existing `reach` and `traverse` operations keep their admission limits and output behavior.


The adapter `witness` operation requires a trusted `graph.edge_id` column mapping,
`g2/1`, the configured node/edge types, outgoing direction, source/target integers,
and explicit work/byte budgets. It reuses typed schema and scope admission in the
same read transaction. Missing or ineligible endpoints produce `missing_ids` and
an empty path. The native work/byte budgets apply to witness execution after SQL
admission; they do not bound SQLite admission work or process RSS.

MCP cancellation uses SQLite interruption during native witness execution and a
per-request progress hook for SQLite VM execution. A cancellation gate protects
queued and later requests from a stale interrupt. Cancelled operations remove the
hook and roll back any surviving read transaction before releasing the serialized
connection. CLI remains sequential JSONL with the same result/error envelopes;
its process can be stopped by the host. Legacy BFS native loops do not poll for
cancellation and may delay a cancelled legacy traversal until they return.

## Optional pair reduction

Build into a fresh output directory with
`CFLAGS=-DSQLITE_VEC_ENABLE_REDUCE=1 python3 scripts/build_native.py --prefix pairs loadable`.
The build cache tracks source timestamps. Use separate prefixes for different flags.
Omitting the flag or setting it to zero disables the direct-only SQLite
aggregate in `sqlite-vec-reduce.c`.

```sql
SELECT vec_reduce_pairs(id, month_key, rate_key, cost, 12, 5)
FROM candidates WHERE available_at <= :cutoff;
```

Supply unique integer IDs and integer keys. The caller enforces ID uniqueness.
The left key must be in [0, groups). Keep groups (1–4096) and k (1–64)
constant within an aggregate. Cost must be a nonnegative signed 64-bit integer
or an exactly integral REAL in the same range. Choose an exact scale before
calling the function. Invalid arguments raise a query error.

The result is JSON text containing rows [id, left, right, cost] ordered by
left key, cost and ID. Empty input yields []. Each left key retains the cheapest
row per right key and at most k distinct right keys. The query reads every
eligible row. State holds groups × k triples and one count byte per group,
plus aggregate and output overhead.

The caller still solves the minimum additive cost matching for up to k picks
with distinct left and right keys. At most k−1 other picks can occupy the k
retained right keys. Extra constraints such as time spacing invalidate this
argument. Pass all eligible rows to the full solver for those queries.

Run `python3 tests/reduce_pairs.py ENABLED_LIBRARY DEFAULT_LIBRARY ZERO_LIBRARY`
with extension loading available to check all three builds.
For the loadable pytest suite, set `SQLITE_VEC_TEST_REDUCE=1` only when
testing the enabled library in dist. The suite checks the exact function list.

## Optional strict nearest neighbors

Build in a fresh directory with
`CFLAGS=-DSQLITE_VEC_ENABLE_STRICT=1 just prefix=strict loadable`.
Omitting the flag or setting it to zero disables `vec_strict_knn`.
For the loadable pytest suite, set `SQLITE_VEC_TEST_STRICT=1` only when the
library in dist has this aggregate enabled.

```sql
SELECT vec_strict_knn(id, embedding, :query, 5)
FROM candidates WHERE available_at <= :cutoff;
```

Supply every eligible row exactly once with a unique signed 64-bit integer ID.
Use a primary key and a filter such as EXISTS when a join could duplicate IDs.
The direct-only aggregate in `sqlite-vec-strict.c` scans all supplied rows.
It does not deduplicate IDs, check availability or query a vector index.

Use equal-width float32 BLOBs of 1–256 integer-valued coordinates in
[−1048576, 1048576]. A visible non-float32 subtype raises an error. SQLite
can discard subtypes during storage or query evaluation, so validate the
encoding before storing or passing untagged bytes. Keep the query bytes
and integer k (1–64) constant within each group. Validate both before
execution if the group could be empty. With no rows, SQLite skips argument
checks and the aggregate returns `[]`.

The result is JSON text with up to k pairs `[id, squared_distance]`, sorted
by exact squared L2 distance and then ascending ID, including cutoff ties.
The maximum sum is 2^50. Use a JSON reader that preserves signed 64-bit IDs.
