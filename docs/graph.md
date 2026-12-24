# Query a scoped graph

Use one engine index per graph snapshot. Before importing, select only the
nodes and edges the client may read for the chosen tenant, time and relation.
The host owns that selection. Every index in the server's data directory is
visible to its clients, including the full graph through `get`. Use a separate
data directory for each trust boundary.

## Try it

Set `vec` to the installed binary. This example writes a disposable index.

```sh
vec=/tmp/my-project/.sqlite-vec/bin/vecsearch
data=$(mktemp -d)
"$vec" --data-dir "$data" create demo '{"mappings":{"properties":{"node_type":{"type":"keyword"}}}}'
"$vec" --data-dir "$data" bulk demo <<'NDJSON'
{"index":{"_id":"graph"}}
{"node_type":"Function","edge_type":"CALLS","nodes":[1,2,3,4],"edges":[[10,1,2],[11,2,4]]}
NDJSON
"$vec" --data-dir "$data" traverse demo '{"ids":[1],"depth":2}'
"$vec" --data-dir "$data" reach demo '{"version":"g1/1","node_type":"Function","edge_type":"CALLS","direction":"out","anchors":[1],"max_depth":2,"limit":50}'
"$vec" --data-dir "$data" witness demo '{"version":"g2/1","node_type":"Function","edge_type":"CALLS","direction":"out","source":1,"target":4,"work":1000000,"bytes":65536}'
```

The witness path is `[[1,null],[2,10],[4,11]]`. Each pair names a node and
the incoming edge. Ties can return any shortest path. Disconnected endpoints
return an empty path. Check `missing_ids` to distinguish absent endpoints.

For MCP, use the command name as the tool name and pass the same JSON in
`query`, for example `{"index":"demo","query":{"ids":[1],"depth":2}}`.
Each response identifies the index and graph document version. Compare
`_version` only within the same index lifetime.

## Input and limits

The document ID must be `graph`. Its two type names must be nonempty.
Supply up to 10,000 unique node IDs and 20,000 edges as
`[edge_id,source,target]`. Use signed 64-bit integers throughout. Edge IDs
must be unique. Every endpoint must occur in the node list. Queries validate
the whole document, including for depth zero. Check a new import before
serving it because ordinary bulk writes do not enforce graph constraints.

- Traversal follows outgoing edges. Supply 1–64 distinct anchors. Depth is
  inclusive from 0 to 8. Limit is 1–100. Only `traverse` defaults depth to 1
  and limit to 50. Rows are `[id,minimum_depth]` ordered by depth then ID.
  The total counts distinct reachable nodes before truncation. Missing IDs
  or truncation set `complete` to false.
- Supply every field in the typed examples. Duplicate keys, unknown graph
  fields and mismatched types fail. CLI query input and the compact MCP
  query object each have a 65,536-byte limit.
- All three accept `work` from 1 to 1,000,000,000 and `bytes` from 128 to
  67,108,864. Both are required for `witness`. Traversals default to
  1,000,000,000 and 65,536 respectively.
- Admission charges one work unit per node and edge. Traversal reserves that
  amount again per requested anchor. Witness passes the remaining work and
  the byte budget to the native path finder for its scans, probes and scratch
  storage. The compact result plus newline must fit both the byte budget and
  262,144 bytes. These limits exclude protocol framing, reading and decoding
  the document, SQLite setup and process memory.
- Budget errors return no partial result. Reduce the graph for
  `admission_limit`, shorten the query for `request_limit`, or raise the
  relevant budget for `work_limit`, `memory_limit` or `output_limit`.

## Rust library reads

Use [the runnable example](../engine/crates/vecsearch-core/src/graph/read.rs)
to read two outgoing hops on a trusted SQLite connection. Choose one source.

- `GraphRead::tables(&mut tx, scope)` borrows an active transaction on a
  database provisioned with `SCHEMA`. Supply one catalog row and select
  `integer` or `text` keys for the whole graph. Set visibility on nodes and
  edges before lending the transaction. Drop the reader before writing,
  committing or rolling back. The reader sees earlier writes in that transaction.
- `GraphRead::document(&engine, scope)` copies one eligible graph document
  into private memory. Supply its index and expected `_version` within the
  same index lifetime. Documents use integer keys and have no node property.
  A later replacement leaves the reader's copy unchanged.

The host supplies the expected graph, generation, node type, edge type and
key kind. For tables, advance the catalog generation when the mapping changes.
Admission checks the strict layout, catalog and complete graph, including
hidden edges. Keep these checks on trusted hosts. A visibility flag cannot
restrict a caller with direct file access.

`two_hop` streams the intermediate and destination keys, both edge IDs and
the nullable destination property. Parallel edges produce distinct rows.
`reach` collects distinct nodes by minimum depth through two hops, then key.
Missing or hidden anchors return no rows. An isolated visible anchor appears
at depth zero. These library methods have no transport work or output limits.
Consumers can stop the binding stream by returning an error from the callback.

### Compile a graph pattern

Use `graph.bind(Read::parse(cypher)?, &params)?` or construct a typed
`Read` in [graph::compiler](../engine/crates/vecsearch-core/src/graph/compiler.rs).
Pass a JSON object with exactly the named parameters. Inspect `columns()`
for names, types and nullability. Stream rows with `execute` and discard the
whole result on error. An alias changes presentation. It does not change
the bound plan. Specify a unique last sort key for repeatable pages.

The parser accepts an ASCII MATCH with one node type, one relationship
type and up to four directed hops. Exact walks can reuse edges. A single
undirected relationship emits both orientations. A one-hop OPTIONAL MATCH
can start at the initial node. Its predicate filters the optional side.
Use equality or IN with named parameters. RETURN supports projected fields,
edge ID lists, counts, DISTINCT, ORDER BY, SKIP and LIMIT. Unsupported
expressions and trailing statements fail. Node keys are `id` or `k`, edge
keys are `id` or `eid`. The text property also has the name `labeltext`.
The `score` view requires canonical signed decimal integers or NULL.

For additional fields, the host can provision [PROPERTIES](../engine/crates/vecsearch-core/src/graph/compiler/properties.rs)
in the same database and supply allowed fields to `bind_with_properties`.
Use edge flag 0 for a node and 1 for an edge. The host must validate the
owner keys, field types and vector dimensions and update properties in the
same transaction. Omit a row for a missing value. Use 0 or 1 for booleans.
For `array_cosine_similarity(n.embedding,$v)`, store finite nonzero native
float32 vectors as blobs and register sqlite-vec once with `enable_cosine`
on a dedicated connection. This table profile is library-only.

## Evaluate a graph read

With the disposable index above, ask for one shortest directed route.

```sh
"$vec" --data-dir "$data" graph_read demo '{"work":1000000,"bytes":4096,"request":{"generation":1,"node_type":"Function","edge_type":"CALLS","tool":"query","args":{"op":"path","id":1,"to":4}}}'
```

For MCP start `mcp --graph-read` and call `graph_read` with `index` and
the same object in `query`. This mode excludes `--allow-writes`. Use only
prefiltered document indexes. Supply the expected document version as
`generation`. Neither transport accepts file paths or SQL for this operation.

| Operation | Arguments | Evidence within the selected snapshot |
| --- | --- | --- |
| find | id, type, or name with optional zone | Visible node or up to five authorized candidates on ambiguity |
| neighbors | id | Outgoing edges, including parallel edges |
| path | id, to | Shortest route, [] for self, null if disconnected |
| impact | id | One discovery edge for each distinct upstream caller |
| verify | id, to, via | Whether every eligible directed route visits via |
| fetch | ref | Visible node by ID or rechecked answer by citation object |

Direct tool names omit `op`. The `explore` group accepts neighbors, path
and impact. For a pattern, replace both `tool` and `args` with
`"cypher":"MATCH (n:Function) WHERE n.id=$k RETURN n.id","params":{"k":1}`.
Pattern responses contain columns and rows. Entity and edge IDs are local
to the graph and generation. Time is unknown. Fetch rechecks visibility.

Allow 1–1,000,000,000 work units and 1–65,536 output bytes. Reserve enough
for the error frame. Work includes request bytes, graph records, private
SQLite progress ticks, probe work and encoding. SQLite ticks approximate
instructions and exclude work inside native functions. Document loading,
JSON decoding, process memory and elapsed time have no physical bound from
this meter. Complete frames include escapes, MCP framing and the final LF.
The encoder can drop optional context and source bodies. If the required
result cannot fit, the response contains only an error with a category,
field and optional action. If the error itself cannot fit, admission fails
on CLI stderr or with an MCP protocol error outside the result allowance.
Every read first admits the whole graph, so allow work for its size. The
example's 1,000,000 units suit small graphs. Start at 5,000,000 for one at
the 10,000-node and 20,000-edge limit.
On stale generation, refresh the scope before retrying. On ambiguity,
supply an authorized ID. Reduce the requested output on exhaustion.

### Check a claim and fetch its evidence

Discover the graph and limits with `{"tool":"describe","args":{}}` in
`request`. Use the returned generation and types for subsequent calls.
For the example above, pass this request inside the same budget envelope.

```json
{"generation":1,"node_type":"Function","edge_type":"CALLS","tool":"query","args":{"op":"verify","id":1,"to":4,"via":2},"view":"compact","context":true}
```

The example has a route through 2 and no coverage record. The verdict is
`unknown`. A verified bypass establishes `false` even on partial data.
Only complete coverage without known gaps can establish `true` for a
nonempty set of routes or `not_applicable` for an empty set. An error
has no verdict. A path citation proves existence alone.

The trusted importer can add an `evidence` object to the graph document.
Supply a nonempty source `revision`, independent `coverage` (`complete`,
`partial` or `unknown`), and `gap: true` for known ingestion loss.
Optional `labels` contain `id`, `name` and `zone`. Each entry in `spans`
contains `edge`, `revision`, zero-based UTF-8 byte offsets `start` and
exclusive `end`, lowercase `sha256`, and the exact record `body` such as
`"10 1 CALLS 2\n"`. The importer owns source identity and positions.
With this metadata, typed investigations use only edges with matching
record bytes, offsets, digest and revision. Missing or invalid records
create a gap. With no spans at all, investigations use every imported edge
and still report the gap. When a gap may explain an empty route or list,
`reason` is `insufficient_coverage`. Raw patterns still see the imported graph. Filter out all
unauthorized records before import, including their labels and spans.

Use `result.checked` and inspect the returned request, evidence, scope,
coverage and freshness. A bare citation is a locator. For detail, replace
the tool with `fetch` and set `args.ref` to the entire `result.citation`
object. The server recomputes the cited operation in a fresh snapshot.
Changing the proposition or graph invalidates the check. A digest grants
no access. `view: "expanded"` requests source bodies. `omitted` lists
missing sections and `clipped` indicates a budget reduction. Time remains
unknown in both views.

For continuity across reads, retain a Rust `Reference` on the host. Bind
the ordered source IDs or last page key into `Stamp.query`. Check it in
the serving transaction using the current policy, time and independent
restore identity. Only `Use::Current` returns the pending state, once.
On `Use::Restart` the reference discards that state. Rerun the root under
the same meter. Without restore authority use one snapshot. The CLI and
MCP issue fresh reads and never accept host continuation state.

## Application transactions

Use [Session](../engine/crates/vecsearch-core/src/graph/application.rs) in
a trusted Rust application with a dedicated new or session-owned SQLite
file. Keep access to this file separate from the read server. This example
uses an in-memory store.

```rust
use serde_json::json;
use vecsearch_core::graph::application::{Error, Session};

fn main() -> Result<(), Error> {
    let mut db = Session::open(":memory:")?;
    let empty = json!({});
    db.execute("CREATE NODE TABLE V(k INT64 PRIMARY KEY, score INT64)", &empty)?;
    let read = db.prepare("MATCH (n:V) WHERE n.k=$k RETURN n.score")?;
    db.execute("BEGIN TRANSACTION", &empty)?;
    db.execute("CREATE (:V {k:$k,score:$s})", &json!({"k":1,"s":7}))?;
    assert_eq!(db.execute_prepared(&read, &json!({"k":1}))?[0][0][0], 7);
    db.execute("ROLLBACK", &empty)?;
    assert!(db.execute_prepared(&read, &json!({"k":1}))?[0].is_empty());
    Ok(())
}
```

The session returns buffered rows per statement. Declare one integer or
string primary key named `k` or `id`. A declared `score` is INT64. A
relationship uses a unique INT64 `eid` or an internal ID when undeclared.
Create relationships by matching two keys. SET changes one non-key field.
DELETE requires an isolated node. The session cannot delete a relationship,
so a connected node stays until the host rebuilds the store. Reads support one node label per pattern.
Raw vector and cross-label projections are outside this profile.

Register trusted bytes with `register_csv("items", bytes)`, then execute
`COPY V FROM 'items' (header=true, delim=',')`. Headers must follow field
order. Relationship files start with FROM and TO. An empty cell is a missing
value, except that a STRING cell is an empty string. Keys cannot be empty. COPY never opens a path.
A failed row rolls back the statement. CHECKPOINT requires autocommit.

Pass an empty parameter object for a batch. The session parses all
statements and checks allowed effects before dispatch. A syntax failure
prevents the batch from starting. Outside a transaction each successful
statement commits separately. A later runtime error preserves prior commits.
Inside a transaction a binding or mutation failure aborts the transaction.
Use the Rust methods `savepoint`, `rollback_to` and `release` for nested
work. A rolled-back generation is never published to other sessions.

Prepare one statement at a time. On `Stale`, inspect the new schema before
preparing again. Use `interrupt_handle` to cancel SQLite execution. A busy
explicit commit leaves the transaction available for rollback. On
`Uncertain`, stop using the session, reopen the store and inspect durable
state before deciding whether to retry. Never blindly replay a commit.
