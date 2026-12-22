# Local search tools

Search a small SQLite corpus, expand related nodes, and fetch evidence through
the same read-only operations in a JSON/JSONL CLI or a local stdio MCP server.
The optional Rust binary loads this fork's native extension and bundles SQLite.
Plain search runs without a Python installation, model or embedding service.
A corpus can opt in to a local cascade command for hybrid search.

For graph identity, minimum-hop behavior and reusable conformance fixtures, see
the [graph semantics contract](graph-semantics.md).

## Run the fixture

Run these commands from the repository root with Cargo, a C compiler and a
built `dist/vec0` library. Run `just loadable` to build the library. Use the
actual `.dylib` or `.so` path.

```sh
cargo build --release --locked --manifest-path examples/search-lab/Cargo.toml
examples/search-lab/target/release/search-lab-fixture \
  /tmp/search-lab-demo --extension dist/vec0.dylib
examples/search-lab/target/release/sqlite-vec-search-lab \
  --config /tmp/search-lab-demo/config.json cli <<'JSON'
{"op":"describe","corpus":"demo"}
{"op":"search","corpus":"demo","args":{"text":"deploy","vector":[0,0],"candidates":3,"limit":3}}
{"op":"traverse","corpus":"demo","args":{"ids":[1,2,3],"depth":2}}
{"op":"fetch","corpus":"demo","args":{"ids":[1,2,3,4]}}
JSON
```

The fixture creator requires a new directory without `fixture.db` or
`config.json`. Its text is original test material. Search returns IDs 1, 2 and 3;
expansion returns those seeds at depth zero and ID 4 at depth one. Fetch returns
the text, document/source IDs and millisecond time ranges.

The CLI reads one UTF-8 JSON object per line, including a single final object
without a newline. It returns one result or error per record and continues after
record errors. Exit status is 0 for success, 1 if any record failed, or 2 for a
startup failure. Startup errors go to stderr. It retains one connection until EOF.

## MCP stdio

Configure a local MCP host to start this command, using absolute paths in the host:

```sh
examples/search-lab/target/release/sqlite-vec-search-lab \
  --config /tmp/search-lab-demo/config.json mcp
```

The server exposes the `retrieval` toolset as six named tools: `describe`,
`search`, `traverse`, `reach`, `fetch` and `witness`. Each takes `corpus` and an optional `args` object,
matching the CLI record without `op`. Tool discovery includes argument schemas.
For example, call `search` with:

```json
{"corpus":"demo","args":{"text":"deploy","vector":[0,0],"candidates":3,"limit":3}}
```

Results are in `structuredContent`; errors also set MCP `isError`. Stdout contains
only MCP protocol messages. The SDK calls the shared handlers directly on the
server's persistent SQLite connection. Calls use one serialized connection on a
blocking worker. The protocol loop remains responsive to cancellation and tool
discovery. MCP cancellation interrupts a running witness or cascade helper.
Queued cancellation does not interrupt another request.

## Operations and results

| Operation | Arguments | Result |
|---|---|---|
| `describe` | No arguments | SQLite/extension versions, dimension/metric, ID domain, limits and capability flags |
| `search` | `mode`: `lexical`, `dense`, or default `hybrid`; lexical/hybrid require `text`; dense/hybrid require exactly one of `vector` or `embedding_id`; `candidates` default 50; `limit` default 10 | Stable IDs/source references, one-based branch ranks, vector L2 distance, keyword BM25, RRF score, branch counts and paging status |
| `traverse` | Unique `ids`; `depth` default 1; `limit` default 50 | Distinct nodes and minimum hops from any eligible seed, ordered by depth then ID; eligible seeds included at depth zero |
| `reach` | Typed `g1/1` request described below | Validated minimum-hop reachability in the configured node and edge domain |
| `witness` | Typed `g2/1` request with explicit work and byte budgets, described below | One shortest path with stable incoming edge IDs |
| `fetch` | Unique `ids`, or `spans` for a code corpus | Evidence in request order. ID fetch reports absent or ineligible IDs in `missing_ids`. Span fetch rejects the batch if any citation is stale. |

`text` uses FTS5 query syntax, including phrases and Boolean operators. Malformed
FTS expressions return `database_error`. Supplied vectors must match configured
dimensions and contain finite numeric coordinates with magnitude at most `1e10`.
Stored embedding references use an eligible vector row's signed 64-bit ID. Clients
must preserve integer precision when serializing IDs.

Search uses scalar L2 over eligible flat vectors by default. It ranks each branch
by score ascending, then ID, **before** its candidate limit. This also resolves
equal-distance cutoff ties. Plain search reports RRF with constant 60 over its active
branches; higher RRF is better. Lower L2 and lower BM25 are better. Missing branch
ranks/distances are JSON null. Final order is RRF descending, then ID ascending.
This exact scan deliberately trades ANN speed for deterministic behavior on the
admitted small corpus. The adapter accepts no ANN table configuration.

For exact cutoff ordering on macOS arm64, use the
[exact-flat bundle](../../docs/local-bundle.md) and set `"exact_flat": true`
at the top level of the trusted host config. Dense and hybrid searches report
`dense_strategy: "exact_flat_l2"`. Vector ranks use exact squared L2 then signed
row ID, even when displayed distances tie. Keyword ranking and RRF stay the
same. An incompatible extension fails at startup. Reopen the adapter after
schema changes, `VACUUM`, or the first `ANALYZE` that creates statistics tables.
These operations can change SQLite's `schema_version`. Until you reopen,
dense and hybrid searches return a configuration error.
Remove the setting and reopen to restore scalar ranking.

`complete` describes the declared result domain, and becomes false when `truncated`
is true. For search that domain is the **bounded candidate union**, not every
matching record in the corpus. `boundary_hit` means a branch filled its candidate
allowance; it does not prove exhaustion. Exact distances and `approximation:false`
do not establish semantic relevance or exhaustive lexical/hybrid recall. Traversal
computes `total_reachable` before applying its output row limit. The envelope
records the operation, scope, elapsed handler time and termination reason.

## Opt in to cascade15

Add a `cascade` object to a trusted corpus configuration. Set `title_column` to
a text column in the documents table. The local MiniLM helper expects the
document `body` as the description, unit-normalized L2 vectors and the standard
FTS5 BM25 ranking. The caller supplies the query vector from the same embedding
space or an eligible `embedding_id`.

```json
{
  "title_column": "title",
  "command": ["/path/to/minilm-cascade", "--serve", "/path/to/minilm"],
  "persistent": true
}
```

Build the helper with Rust 1.92 or newer:

```sh
cargo build --release --locked --manifest-path examples/search-lab/Cargo.toml \
  --features minilm --bin minilm-cascade
```

Set the first command argument to the absolute path of the resulting executable.
Set `ORT_DYLIB_PATH` in the adapter's environment to the absolute path of the native
ONNX Runtime 1.24 or newer shared library. The model directory holds `model.onnx` from `onnx/model.onnx`
and `tokenizer.json`. The helper checks their hashes and runs inference locally
on the CPU. With `persistent: true` and `--serve`, the first nonempty cascade
request for each corpus starts one helper and loads MiniLM. Later requests reuse
that process and session. [Pinned MiniLM files](https://huggingface.co/Xenova/ms-marco-MiniLM-L-6-v2/tree/a09144355adeed5f58c8ed011d209bf8ee5a1fec)

Select `preset: "cascade15"` in the existing `search` operation. Keep the FTS5
expression in `text` and supply the natural-language query in `rerank_query`.
Use `preset: "rrf"` or omit `preset` for plain RRF, including scoped searches.
`describe` advertises `search_presets` when the corpus configures a cascade.

```json
{"op":"search","corpus":"demo","args":{"preset":"cascade15","text":"deploy","rerank_query":"How do I deploy safely?","vector":[1,0],"limit":10}}
```

Cascade search ranks up to 25 eligible candidates per branch and keeps the first
25 of the fused list. The helper uses the WANDS-fitted linear ranker on that
list and scores its top 15 with MiniLM. `candidates` defaults to 25 and accepts
only 25 for this preset. `limit` defaults to 10 and accepts 1 through 15.
Results expose the original `rrf_score`, the MiniLM `score`, `shortlist_count`,
and `reranked_count`. Ranks, scores, and source references come from the scoped
SQLite snapshot. The adapter ends the read transaction before calling the helper.

A trusted replacement command takes one JSON object on stdin with `query` and
RRF-ordered `candidates`. Each candidate has the existing search score and branch
fields plus `title` and `body`, clipped to 512 and 2,048 characters. Return a JSON
array of `{id, score}` objects for the linear top 15, or all candidates when fewer
than 15 qualify. Scores must be finite. The adapter validates unique shortlist IDs,
sorts scores descending with ID as the tie-breaker, and applies the result limit.
An empty shortlist returns zero rows without starting the helper.

In persistent mode the command reads one JSON line per request and writes one
flushed JSON line per response. Omit `persistent` and `--serve` to run a
one-shot command as before. Each request has a 15-second helper deadline and a
4 KiB response limit. An error or MCP cancellation ends the persistent helper.
The next nonempty cascade starts a fresh helper. Normal adapter shutdown reaps
persistent helpers. The adapter serializes calls while the helper runs.

The adapter discards helper stderr. To inspect model errors, run the configured
command directly with a fixture input. Keep helper processes under the adapter's
lifetime by using a command that does not launch detached child processes.

## Opt in to revision repair

Use `preset: "revision_repair"` to return a source-backed evidence packet from
a corpus with verified supersession links. Configure `source_spans` on that
corpus and add this object:

```json
{
  "revision_repair": {
    "edge_corpus": "revisions",
    "claims": "claims.json",
    "tokenizer": "tokenizer.json"
  }
}
```

The separate `revisions` corpus uses the same tenant, `as_of`, dimensions and
embedding space as the document corpus. Its configured edge relation must have
one `id, src, dst` row per searchable edge. `id` equals the searchable edge's
document ID, and `src` and `dst` are document IDs in the original corpus.
The host owns link and claim verification.

`claims.json` is an array of verified records with `edge_id` (the link ID),
`claim_id` (a stable unique string), `subject` (a short display label),
`old`, and `approved`. Each anchor contains `repository`, `path`, `revision`,
`file_sha256`, `byte_start`, and `byte_end`. Anchor offsets are half-open byte
ranges in the corresponding indexed file. Both endpoint files belong to the
configured source repository and have distinct revisions. The destination
document must contain the approved anchor. The claims file accepts up to
1,024 records and 1 MiB. Each excerpt is at most 4 KiB. Paths resolve relative
to the adapter configuration.

A claim can include `approved_signature` with `byte_start` and `byte_end`.
Register the exact declaration bytes, up to 4 KiB, before the approved anchor
in the same indexed file and revision. The host verifies that the declaration
belongs to the claim.

Supply the local Hugging Face `tokenizer.json` for the downstream reader
(up to 32 MiB). The adapter counts the serialized evidence with truncation,
padding, and added special tokens disabled. Its cap covers the evidence packet.
Count the rest of your prompt separately.

```json
{"op":"search","corpus":"demo","args":{"preset":"revision_repair","revision_intent":"current","text":"native build command","vector":[1,0]}}
```

The preset uses hybrid search with 12 candidates per branch, packing the first
four document hits in their existing rank order (up to four spans, 128 tokens,
and 16 KiB) before consulting up to six edge hits. Edge hits never reserve
packet slots or enter the packet by themselves; if no edge qualifies, the base
packet, citations and order are byte-identical to repair-off packing. Supply a
vector or a document-corpus `embedding_id`, and set `revision_intent` to
`current` or `compare` (missing or invalid intent is rejected before searching).
If specified, `candidates` must equal 12 and `limit` must equal 4.

A top-six edge hit qualifies only when it is registered in `claims`, its
`subject` or a configured `subject_aliases` entry matches a contiguous sequence
of whole query tokens (lowercased, split on non-alphanumeric characters), and
its verified anchor matches repository, path, revision, full-file SHA-256 and
full byte-range containment. Duplicate chunks for the same claim are collapsed;
multiple distinct qualifying claims preserve the base packet and report
`ambiguous`.

- **`current` mode:** repairs only when the obsolete anchor is present and the
  approved anchor is absent (an already-delivered approval stays byte-identical).
  Places the approval at the first obsolete slot, removes duplicate obsolete
  chunks, and preserves remaining order. Tries the full approved passage first,
  then the exact registered approved anchor; if neither fits, drops the matched
  obsolete spans and reports `dropped_old` (`budget_outcome: "approved_overflow"`).
- **`compare` mode:** requires at least one side already packed; if both sides
  are present, preserves the base packet. Otherwise inserts `old` followed by
  `approved` at the first matched slot. Protects both sides and all other base
  spans by default; callers may pass up to four `evictable_span_ids` (only in
  `compare` mode) to allow eviction from lowest to highest base rank. Tries full
  and registered-anchor forms before evicting, and returns the original packet
  with `comparison_incomplete` if the pair still cannot fit.

When the counterpart document is outside the base shortlist, the adapter
performs at most one supplemental read in the same SQLite snapshot with
ordinary eligibility, full source validation and a per-transaction digest cache.
Unavailable or changed evidence returns `stale_span` with no partial packet.

Set `enrich_signature: true` on a `revision_repair` search to request the
registered signature after a successful repair. The adapter reads it from the
validated approved file in the same SQLite snapshot. It prepends the signature
to the approved passage only when the existing packet plus the signature fits
within 128 tokens and 16 KiB. A missing signature, overlap with delivered
evidence, or overflow leaves the repaired packet intact. The default is
`false`. The inserted signature's file-relative range appears as `signature`
on the approved row. It can refer to bytes outside the document span, which
remains the handle for public `fetch`.

Use `packet` as the exact evidence text and `packet_tokens` as its exact count.
`rows` gives the delivered citations in packet order. Each `span` is the full
document span accepted by public `fetch`. An optional `excerpt` gives the
absolute byte range rendered from that span. `revision_repair` reports `intent`,
`action` (`unchanged`, `ambiguous`, `replaced`, `dropped_old`, `paired`, or
`comparison_incomplete`), `supplemental_fetch`, `bytes_hashed`, `packet_encodes`,
and (when applicable) `claim_id`, `approved_form`, `old_form`, `budget_outcome`,
and `evicted_span_ids`. `candidate_ids` and `edge_hit_ids` show the two bounded
candidate lists. `describe` advertises the preset and its limits for configured
corpora. Plain RRF remains the default.

## Configure a corpus

Treat the config, database and extension as trusted host inputs. The fixture
generator writes a complete config example. Relative filesystem paths resolve
against the config directory. A config names `database`, `extension`, and one to
four named `corpora`; each corpus supplies:

```json
{
  "documents":"documents", "vectors":"vectors", "fts":"lexical",
  "edges":"admitted_edges", "tenant":"ours", "as_of":100, "dimensions":2,
  "graph":{"node_type":"Function","edge_type":"CALLS"}
}
```

Mappings accept simple SQL identifiers. Column names are fixed for this slice:

- Documents: `id INTEGER PRIMARY KEY`, `document_id`, `tenant`, `valid_from`,
  `valid_to`, `invalidated_at`, `source_id`, `body`, `start_ms`, `end_ms`.
- Vectors: `vec0(embedding float[N])`, with no additional options and the same
  rowids as documents. `N` must equal configured `dimensions`.
- FTS: an FTS5 table with document rowids and searchable text.
- Edges: a trusted table/view with integer `src` and `dst` columns.

The optional `graph` mapping enables `reach` for one logical node type and one
edge type. The host is responsible for mapping that edge type to a source already
filtered to the intended relationship and scope. Existing configurations without
`graph` continue to support the other operations. `describe` returns the
configured types, or null when absent.

For example, the following CLI record requests distinct nodes whose minimum hop
distance from either eligible anchor is at most two:

```json
{"op":"reach","corpus":"demo","args":{"version":"g1/1","node_type":"Function","edge_type":"CALLS","direction":"out","anchors":[1,5],"max_depth":2,"limit":50}}
```

All seven arguments are required. Anchors are unique signed 64-bit IDs (1–64),
`max_depth` is 0–8, and `limit` is 1–100. Only `g1/1` and outgoing traversal are
supported. Unknown types, versions or directions return `unsupported`; unknown
fields and malformed values return `invalid_input`. The binder checks the node
table's single `INTEGER PRIMARY KEY` and eligibility columns, plus edge `src` and
`dst` columns, in the same read transaction used for traversal. An incompatible
mapping returns `schema_error`. Edge endpoint values and scope are validated by
the existing traversal handler. A missing or ineligible anchor is listed in
`missing_ids`; an eligible isolated anchor appears at depth zero.

Results preserve the existing depth/ID ordering, truncation and completeness
fields and add `version`, `node_type` and `edge_type`. This operation does not
accept arbitrary SQL, lower hop bounds, path predicates or relationship witnesses.
Minimum distance is not the same as the existence of a longer path.

The host fixes tenant and Unix-second `as_of`. Eligibility requires
`invalidated_at IS NULL`, `valid_from <= as_of`, and `valid_to > as_of` or NULL.
Every search branch applies it before its candidate limit. Fetch and embedding
references use the same predicate. Traversal validates that **all** configured
edge endpoints are eligible before native BFS runs. Configure a scoped edge view,
as in the fixture; an unscoped source is rejected rather than traversed and filtered
afterward. Unknown anchors are listed as missing instead of inventing nodes.
Traversal returns node reachability, not edge witnesses or path enumeration.

Scope is retrieval eligibility, not authentication. All callers of one process can
select any configured corpus. The local host must control which users/processes
can launch it and protect config/database files. There is no remote endpoint or
per-caller authorization service. Requests cannot select files, extensions or SQL.

SQLite opens the database with `SQLITE_OPEN_READ_ONLY`. After native loading, a
scoped guard disables further loading, `query_only` is enabled, and an authorizer rejects writes,
ATTACH, unsafe functions and configuration changes. The tests exercise each layer,
including a disk write after removing the other two protections. Database errors
remain structured errors; their messages may expose trusted schema names.

Each operation establishes one read transaction across admission checks and its
queries. Four calls do not share a snapshot. Parity tests use an unchanged fixture;
a separate WAL test commits evidence during an operation and checks that only the
next operation sees it. A persistent connection can retain native adjacency caches;
it does not freeze the database revision.

### Fetch exact lines from a code index

Add `"source_spans":{"repository":"my-project","files":"source_files"}` to the
corpus configuration. Use a stable repository identifier. The index producer
supplies these additional columns and publishes related changes in one
transaction with the document, FTS and vector rows.

| Table | Columns for source spans |
|---|---|
| Configured files table | `id INTEGER PRIMARY KEY`, repository-relative `path TEXT`, `revision TEXT` (pinned commit or worktree generation), `content BLOB` (original file bytes) |
| Configured documents table | `file_id INTEGER` referencing the files table, `byte_start INTEGER`, `byte_end INTEGER`. The existing UTF-8 `body` must equal the nonempty byte slice. |

`describe.source_spans` identifies a code corpus. Each row from `search`,
`traverse` or `reach` carries a `span`. Pass those objects back verbatim in
`fetch.args.spans` (1–64 unique document IDs). For example, pipe a successful
JSONL search result through `jq` to build a fetch request:

```sh
jq -c '{op:"fetch",corpus,args:{spans:[.rows[].span]}}'
```

The citation includes the corpus, document ID, repository, revision, path and
SHA-256 of the entire file. Byte offsets are zero-based with an exclusive end.
Display lines are one-based and inclusive. LF ends a line, including in CRLF,
and a trailing newline belongs to the cited line. Fetch returns each citation
and its exact UTF-8 `body`, preserving line endings.

An edit on disk leaves the indexed snapshot readable. After the producer indexes
the edit, a change anywhere in the file invalidates the old citation, even if
the commit label and cited text stayed the same. Fetch returns `stale_span`
with no partial evidence for a changed, removed or ineligible citation. Repeat
the search to obtain current coordinates. ID-only fetch is available for corpora
without this mapping. Hashing reads the whole indexed file for each returned
span, so include file size and repeated hits when measuring code-search latency.

## Limits and failure handling

| Admission/output bound | Maximum |
|---|---:|
| CLI input record / canonical operation request | 65,536 bytes |
| Canonical result object | 262,144 bytes |
| Rows per document/vector/FTS mapping | 10,000 |
| Database logical pages | 64 MiB |
| Configured edge-source rows | 20,000 |
| Dimensions / branch candidates | 4,096 each |
| Search/traversal output rows | 100 |
| Input IDs / traversal depth | 64 / 8 |

`describe` reports these limits. Oversized output returns an `output_limit` error
with no partial evidence; request fewer rows. Missing fetch IDs remain explicit in
a successful result. Invalid requests, missing embeddings, rejected graph scope,
admission exhaustion and SQLite failures have distinct error codes.

These bounds restrict admitted workloads and returned data. Graph construction
scans the configured edge source. The native `graph_bfs` cursor streams visits
and can stop early for an unordered SQL `LIMIT` or `EXISTS`. Adapter traversal
computes the full reachable count before applying its output limit. The resident
cache holds at most eight graphs and 16 MiB. The `witness` operation supplies native payload/work
limits and MCP cancellation as described below. Deadlines and continuation remain
unsupported.
The SDK parses MCP messages before handler validation, so the request bound is not
a transport allocation cap. Protocol framing adds bytes to the bounded result
object. Trusted views may themselves be expensive; review them before admission.

## Verify and measure

```sh
cargo test --release --locked --manifest-path examples/search-lab/Cargo.toml
```

Tests run the complete journey through real CLI and MCP subprocesses and compare
against independent direct SQL, including scalar distances, window-ranked RRF and
recursive minimum-hop reachability. Rust unit tests exercise the connection's
read-only layers, cache invalidation, failed-operation rollback and WAL snapshots.
Add `--features minilm` to include the MiniLM shortlist tests. These tests use a
stub for model inference in the adapter and a deterministic fixture for the linear
ranker. Run the helper with the pinned model to check local inference.

To replay queries, save a JSON array containing query records with `id`, `text`
and either `vector` or `embedding_id`. For the fixture, one query array is
`[{"id":"deploy","text":"deploy","vector":[0,0]}]`.

```sh
examples/search-lab/target/release/search-lab-receipt \
  --config /tmp/search-lab-demo/config.json --queries /tmp/queries.json
```

The receipt reports per-query timings and candidate counts, with one cold
warmup query before the warm replay. Use `--cascade` and `--revision-repair` to
include configured presets. Use `--output PATH` to write the JSON report to a file.
Cascade receipts include an offline threshold sweep. The sweep does not change
live search behavior.

[Recorded measurements and validation](https://github.com/cercova-studios/sqlite-vec/issues/28)
describe the tested environment and remaining gaps. They do not claim an agent
task-success or production performance benefit.

The design borrows named parameterized tools/toolsets from
[Google MCP Toolbox](https://github.com/googleapis/mcp-toolbox#quick-start-custom-tools).
It uses the official [MCP Rust SDK](https://github.com/modelcontextprotocol/rust-sdk)
for local protocol handling. Toolbox is not a runtime dependency, and no assumption
about its pure-Go SQLite driver's native-extension loading is needed here.

Removing this optional directory and its architecture entry rolls back the adapter.
The adapter makes no database-format change; fixture creation is a separate write tool.


## Bounded graph evidence

To enable `witness`, add a stable ID column to the trusted graph mapping:
`"graph":{"node_type":"Function","edge_type":"CALLS","edge_id":"id"}`.
The selected edge table/view must expose that column, plus `src` and `dst`.
The host owns ID stability across updates and database maintenance. IDs must be
unique non-NULL signed integers within the configured corpus. Parallel edges
need distinct IDs. The existing demo edge view has no ID column; configure an
ID-bearing source before using this operation.

```json
{"op":"witness","corpus":"demo","args":{"version":"g2/1","node_type":"Function","edge_type":"CALLS","direction":"out","source":1,"target":4,"work":1000000,"bytes":65536}}
```

All eight arguments are required. `work` is 1–1,000,000,000 native units;
`bytes` is 128–67,108,864. Source and target are signed 64-bit IDs. The adapter
validates configured types, schema and endpoint eligibility in one read snapshot.
The result's `path` contains `[node, incoming_edge_id]` pairs; the first edge is
null. It returns one shortest directed path, any shortest tie in scan order.
Disconnected or missing endpoints return an empty path; missing/ineligible
endpoints also appear in `missing_ids`. Equal eligible endpoints return one node.

Budget exhaustion returns `work_limit` or `memory_limit`; MCP interruption returns
`cancelled` when a response is delivered. No partial witness is returned. A client
may stop waiting after sending MCP cancellation; the server still cleans up the
operation before reusing its connection. Invalid edge IDs return `database_error`.

The byte budget covers native edge rows, queue/parents and JSON construction.
SQLite admission/VM/preparation memory, allocator bookkeeping and returned-text
copies are excluded. Native work units cover scanned rows and loop visits or
comparisons after admission. These are not process memory or wall-clock limits.
Temporary indexes speed edge validation and traversal within the same payload
budget. Hash collisions can still consume quadratic work; every probe checks the
work limit and cancellation. Index scratch may require a larger byte budget than
earlier scan-based builds. Choose budgets suitable for the corpus.
`describe.witness_limits` reports these operation-specific capabilities. Existing
`reach`/`traverse` requests retain their prior budgets and behavior.

Separately, the native BFS cache retains at most 16 MiB across eight entries.
Oversized graphs are used uncached. Build scratch and cursor output are outside
that resident bound; `graph_cache_bytes()` reports current retained bytes.
