# Investigate a growing trace

Use `trace-store` to investigate Codex and Claude Code sessions in a local
SQLite database. Agents can join events and cite source lines without reading
prompts or tool output. Journals with explicit retry links use a separate
[single-journal store](#try-two-imports).
The CLI and MCP server call the [same Rust library](../engine/crates/trace-store/src/lib.rs)
and bundle SQLite. Each executable runs independently without Python. Existing
`trace-store/v1` databases can be opened and extended in place.

From the repository root, build the two command-line tools with Cargo.

```sh
cargo build --release --locked --manifest-path engine/Cargo.toml -p trace-store
export PATH="$PWD/engine/target/release:$PATH"
```

## Investigate failures across sessions

For an imported `agent-traces/v4` store, start without SQL or event IDs.

```sh
trace-store investigate --db agents.db --scope project --budget 4096
```

Use `trace_investigate` with `{"budget":4096}` over MCP. In Rust, pass
`Request::Investigate { budget: 4096, limit: None, cursor: None }` to
`trace_store::read`. The first call can select the current snapshot.
Use `--snapshot` to require a specific one.

The reader selects the latest completion for each Codex command ID if it
failed, plus failed Claude Code tool spans and linked Codex MCP failures.
It orders findings by run and event ID. A nonzero shell receipt alone,
an unlinked MCP completion or a missing result cannot establish tool
failure. Use the SQL queries below for other event classes.

Each finding includes the run, anchor event ID, harness, event kind,
source journal digest, available tool or exit code, and citations in
`[event_id, kind, line, offset, size, sha256]` order. Offsets and sizes
are bytes. An unlinked command cites only its completion. A verified
nested command includes its parent call, result and receipt, but the
parent outcome stays unknown. Recovery always stays unknown.

1. Set `--limit` to stop after 1–32 findings per page (default 32).
   The budget of 1,024–16,384 bytes covers one compact JSON result.
   Requests, newlines, MCP framing, text copies and later pages cost extra.
2. If `next_cursor` is present and non-null, pass `source_sha256` as
   `--snapshot` and `next_cursor` as `--cursor`. MCP uses `snapshot` and
   `cursor`. Increase the budget if one complete finding cannot fit.
3. Stop when `next_cursor` is null. `complete` means the selected failure
   classes are exhausted from this position. On `stale_snapshot`, restart
   from page one. Keep results from different snapshots separate.

### Choose evidence for one small exchange

Use `--selection packet` when the recipient needs citations without
access to the journal. For example, run

```sh
trace-store investigate --db demo.db --scope demo --selection packet --budget 1024
```

For MCP, call `trace_investigate` with
`{"selection":"packet","budget":1024}`. Add `snapshot` to require a
specific store revision. Omit the cursor, compact flag and repeat grouping.
The finding limit defaults to 32. The budget is 1,024–16,384 bytes.
If you also supply `total_budget`, use the same value.

Choose the order with `--selection` or the MCP `selection` argument.
All three modes charge the same plan and include the mode in the request.

* `oldest` visits failures in run and event ID order.
* `packet` visits linked failures first. Both batch modes stop at the first
  finding that exceeds the remaining budget.
* `chains` uses the same linked order. It skips oversized findings while
  another whole finding could fit. The limit bounds candidates examined,
  including skips. Once a linked finding fits, the reader stops at the
  first standalone failure. Otherwise it can return standalone failures.

Use `chains` with an updated decoder. Coverage `satisfied` means the reader
stopped before standalone failures. Earlier budget gaps take precedence
and return `budget`. Neither status means the page covers all failures.
Older decoders reject the new coverage code. Use `packet` with those clients.

The result is `{"p1":"…"}` in CLI JSON or MCP `structuredContent`.
The string encodes the binary delivery as unpadded base64url.
`trace_store::decode_packet` takes those decoded bytes. It returns the
named findings, source and journal pins, full citations, coverage,
unknown recovery and total bytes spent. It needs neither a database nor
a journal. Trust the server for the source checks. The packet contains
record hashes and locations, so checking the original text still requires
the source.

For a bounded exchange, use the Rust client as follows.

1. Serialize the request. Count CLI arguments including the executable and
   each terminating NUL, or count the MCP request including its line ending.
   Call `PacketRequest::admit(scope, pin, limit, budget, request_bytes, error_bound)`
   before sending. Supply a trusted upper bound for the entire error reply
   and any error delivery. Stop on refusal. The server cannot recover
   bytes already sent by a caller that skips this check.
2. Charge `plan()` once. Its bytes are ASCII `p1`, the unsigned LEB128
   length of the UTF-8 scope, the scope, a one-byte limit, a big-endian
   two-byte budget and the optional 32-byte snapshot digest.
3. Check the response envelope and request ID. Count the full response
   including its line ending. On success, call
   `finish(&result, response_bytes)` with the CLI object or MCP structured
   result. Forward the returned bytes once. On failure, count the actual
   error and stop. Never reset the budget for a retry.

The cap includes that plan, one exchange and one binary delivery.
Setup and discovery are separate. Expanding to named JSON is local.
Sending expanded JSON or a second copy costs extra. Longer arguments,
MCP metadata, whitespace and request IDs reduce space for evidence.
The server takes whole findings in selection order. Check `coverage`
for `complete`, `limit`, `budget` or `satisfied`. A partial page can be empty and
cannot establish absence. A larger investigation needs its own budget.

### Fit more failures when you have the journal

If the store contains one journal and the recipient has the exact indexed
prefix, use `local` to transfer a compact failure index. For example, with
the snapshot from `describe` in `$PIN`, run

```sh
trace-store investigate --db demo.db --scope demo --selection local --snapshot "$PIN" --budget 1024
```

For MCP, pass `selection` set to `local`, the snapshot and the budget to
`trace_investigate`. Omit the limit, cursor, compact flag and journal
manifest. The server considers up to 128 failures in event order. A partial
result can miss linked failures later in the journal.

1. Before sending, use `PacketRequest::admit_local` with the same framing
   checks as above. The plan uses the `i2` tag, a fixed limit of 128 and a
   required snapshot. Charge the plan once.
2. Check the envelope and pass the `{"i2":"…"}` result and actual response
   length to `finish`. Deliver the returned bytes once.
3. At the recipient, call `trace_store::resolve_local(&bytes, journal)`.
   Supply the exact prefix, including line endings. Stop on any error.
   Reading and hashing the local journal costs work outside the transfer
   budget. If you lack those bytes, choose `packet` before sending.

The resolved findings include full citations. Check coverage before acting.
The result cannot establish recovery, and the transfer cap excludes later
model calls, actions and any further delivery.

### Filter a verified delivery for a question

Keep the binary bytes returned by `PacketRequest::finish` in `page.i2`.
Use the same scope and expected snapshot you supplied to the client.
The following command reads the trusted binary delivery on stdin and
checks it against the local journal. It does not open the database.

```sh
trace-store focus --scope demo --snapshot "$PIN" --journal session.jsonl \
  --question 'tool:Bash' < page.i2
```

For either a CLI or MCP delivery, Rust callers can use
`trace_store::focus_local(&bytes, journal, scope, pin, question)`.
The recipient reads the journal locally. The question and journal path
stay off the wire. Treat the original server and the saved delivery as
trusted. Checking the journal alone cannot authenticate the page.

| Question | Selected findings |
|---|---|
| `anchor:42` | The failure at event 42 in this snapshot |
| `tool:Bash` | All failures with this exact tool name |
| `service:api and worker` | Failed command completions explicitly naming either service |
| `Report the exit code for api as a JSON map from service to code.` | The same selection as `service:api` |

Service names start with a lowercase ASCII letter and may also contain
digits, underscores and hyphens. Join names with ` and `. Only a recorded
`payload.item.service` supplies a service name. Ordinary command text
does not. Prefer the explicit selectors when generating requests.
The question must use 1–4,096 UTF-8 bytes.

Check `question_coverage` before using the findings.

* `covered` means the anchor matched, the complete page contained the
  named tool, or each requested service had one failure with an exit code
  on a complete page.
* `partial` leaves the request unresolved. A missing match can reflect
  missing metadata or a retrieval limit.
* `ambiguous` retains repeated service matches. Use an anchor to distinguish them.
* `unsupported` returns all available findings for unrecognized wording.

`available` counts findings before filtering. `coverage` and `spent` still
describe the original delivery. The filtered JSON is a local view, and
forwarding it consumes additional bytes.

### Choose linked citations or a local journal index

Use `--selection linked` to prioritize failures with a verified call or
parent link. The server ranks candidates before the row limit, verifies
each selected chain and returns full `f1` citations. A linked failure can
take more bytes than a standalone failure. Use chronological paging when
you need every finding.

If your Rust client already has the exact journal bytes, use
`--selection index` to locate more failures in one exchange.

```sh
trace-store investigate --db demo.db --scope demo --selection index --budget 1024 --total-budget 1024
```

For MCP, call `trace_investigate` with
`{"selection":"index","budget":1024,"total_budget":1024}`.
The linked and index selections require a cumulative budget and return one page. Omit the
cursor and repeat grouping. You can include a snapshot pin. Selection
determines the output format even when `compact` is set. Rust callers
constructing `Investigation` explicitly can use
`selection: Selection::Chronological` to keep the default behavior.

The index accepts no `limit`. It covers at most 128 failures in 32 runs,
in run and event order. Each entry in `findings` represents one run.
Check `coverage` even when `next_cursor` is null. Both `budget` and
`limit` indicate a partial result. Recovery remains unknown.

1. Check the response scope, snapshot and coverage on the trusted connection.
2. For each item, read `i1` as `[run, harness, encoded]`. Select the local
   journal prefix for that run. The harness codes are 0 for Codex and
   1 for Claude Code.
3. Call `trace_store::resolve_index(&item, &journal_bytes)?` for the named
   findings. The reader hashes the entire prefix and decodes events through
   the last referenced record. It rejects changed or appended bytes and
   mismatched findings. Use only the original prefix for a growing journal.

The exchange budget includes the successful request and response. Local
journal reads and expanded results stay in the client. Transferring a
journal or forwarding the expanded answer costs additional bytes.

The unpadded base64url payload starts with the 32-byte journal SHA-256
and the 32-byte SHA-256 of the concatenated compact named finding objects
in server field order, without separators. Each subsequent unsigned LEB128
tag encodes the positive anchor ID delta from the previous anchor (initially
zero) in the high bits and the number of other events in the low two bits.
Read that many ZigZag-encoded unsigned LEB128 offsets relative to the
anchor, in event order. These checks detect mismatches. They do not
authenticate the server.

### Fit general findings into a small exchange

Use `investigate --compact --budget 1024 --total-budget 1024` with your
usual database and scope. On MCP, pass `{"compact":true,"budget":1024,
"total_budget":1024}` to `trace_investigate`. Keep the same representation
when continuing. The cumulative cap covers successful exchanges, including
the request. A long request or large finding can still leave an empty page.
Check `coverage` before interpreting an empty result.

Without a journal manifest or `group_repeats`, each compact finding has
one `f1` array in this order.

1. Run and anchor event ID.
2. Harness code (0 Codex, 1 Claude Code), exit code or null, parent status
   (0 unknown, 1 ok, 2 error) and tool name or null.
3. An ordered array of records. Each record starts with line, byte offset
   and byte size, followed by one or more event ID and kind code pairs.
   Kind codes 0–4 mean call, result, command, command completion and MCP
   completion. The pair matching the anchor gives the finding kind.
4. One unpadded base64url string. For the first finding of each run on
   each page, read the first 32 bytes as the journal SHA-256. Later findings
   in that run reuse it. Read exactly one 32-byte SHA-256 per record in
   order from the remaining bytes. All events in a record share its
   coordinates and digest. Reset the journal digest at every page boundary.

The default named form and the compact form include the same evidence.
Both leave recovery unknown. The compact repeat-group format below is
separate.

### Group repeated requests and compare diagnostic reads

The store omits raw commands and read output. To compare them locally,
give the host a private JSON file containing pairs of imported run numbers
and absolute journal paths. For example, save this as `journals.json`.

```json
[[1,"/data/codex.jsonl"],[2,"/data/claude.jsonl"]]
```

Use the run numbers returned by ingestion. Protect the manifest against
untrusted changes. Each page reads the selected prefixes again and checks
their hashes against the store. Appended bytes are outside the snapshot.
Select 1–256 distinct runs, up to 64 MiB combined and 4,096 calls per
journal. The manifest itself can contain up to 64 KiB.

```sh
trace-store investigate --db agents.db --scope project --journals journals.json \
  --budget 4096 --total-budget 16384
```

For MCP, start `trace-mcp agents.db project --journals journals.json`.
Call `trace_investigate` with
`{"group_repeats":true,"budget":4096,"total_budget":16384}`.
Omit grouping for ordinary indexed failure discovery.

Groups contain failed requests followed by matching requests in the
same session. Codex matches the recorded working directory, source and
command arguments in time order. Claude Code matches the tool and input
on one ancestry chain. A later request can succeed or have no known result.
Only failures count toward group size. Groups with more failures come first.
The `observed` counts cover the selected journals, including failures
without a verified repeat. This mode covers Codex commands and Claude Code
tool calls. Use ordinary discovery for linked Codex MCP failures.

Each attempt cites its request, failed result and next matching request,
if observed. Locations are `[one_based_line, zero_based_content_block]`
within the identified journal prefix. Codex uses a null block.
Each related read cites the observation and any prior result used for
comparison. `first_observed` means no earlier verified read of that target
was visible. `repeated` means the output matched earlier evidence.
`changed` requires a matching request with different output.
`different_request` leaves the cause of the difference open. Missing
targets and incomplete observation cannot establish novelty or recovery.

### Fit repeat evidence into a small response

Use `--compact` with `--journals`, or call `trace_investigate` with
`{"group_repeats":true,"compact":true,"budget":1024,"total_budget":1024}`.
Keep the same format when continuing. The default uses named fields.
Compact results retain the snapshot, selection and journal digests.

| Field | Tuple in order |
|---|---|
| `g1` replaces `observed` | `[sessions, failures, without_verified_repeat, groups]` |
| Each finding's `g` | `[run, harness, journal_sha256, attempts]` |
| Attempt | `[request, failure, next, status, target, reads]` |
| Read | `[request, result, comparison, prior, target]` |

Count attempts to obtain the group's failure count. An integer location
means `[line, null]`. A pair retains the line and block. Missing references
remain null. A long request or a large group can leave no room for a
finding. Check coverage before interpreting an empty result.

### Limit cumulative exchange bytes

Add `--total-budget` or MCP `total_budget` (1,024–1,048,576 bytes) to
either mode. Keep it unchanged across pages. `spent` counts successful
exchanges through this page. CLI counts arguments with NUL terminators
and stdout including LF. MCP counts both stdio frames including LF and
returns structured data without the text copy. Rust callers use
`Request::Delivery` with `Investigation` and supply the exchange overhead
outside the compact JSON result.

Use each cursor once, in sequence. A null cursor with `coverage: "budget"`
means stop with partial evidence. The reader keeps groups whole and stops
offering continuation when fewer than 1,024 bytes remain. If even the
receipt cannot fit, the invocation fails. A new investigation starts a new
allowance. The cursor detects accidental mismatches, but cannot prevent
replay or forgery. A host enforcing an overall traffic quota must also
charge setup, errors, retries, parallel branches and separate final delivery.
The byte budget does not cap source reads or CPU work.

### Explore other events with SQL

This example uses two synthetic journals. It needs `jq` to select a query
from discovery. Run it from the repository root after building the CLI.

```sh
work=$(mktemp -d)
demo() { trace-store "$@" --db "$work/agents.db" --scope demo; }
demo ingest examples/traces/codex.ndjson --format codex
demo ingest examples/traces/claude.ndjson --format claude-code
demo describe > "$work/snapshot.json"
pin=$(jq -r .source_sha256 "$work/snapshot.json")
sql=$(jq -r .investigations.tool_health "$work/snapshot.json")
demo query --snapshot "$pin" --sql "$sql"
demo query --snapshot "$pin" --sql "$sql" --html > "$work/tools.html"
failures=$(jq -r .investigations.tool_failures "$work/snapshot.json")
demo query --snapshot "$pin" --sql "$failures"
```

Expect one confirmed Claude Code tool failure and two Codex calls with
unknown status. One Codex call has no result. The other contains a command
that exited with code 2. A command exit alone cannot establish tool failure.

Use `investigations` in `describe` or `trace_describe` to choose a starting
query. Each value is editable SQL. Pin the same snapshot for every call.

| Query | What to inspect |
| --- | --- |
| `session_health` | One row per run. Calls split into OK, error, returned with unknown status, and missing. Interruptions and command receipts are separate counts. |
| `session_usage` | Latest cumulative Codex snapshot or sum of the last observation per Claude Code message. Compare samples with input and output coverage before using totals. |
| `completion_health` | Codex items by run and kind in v2 and later. Errors and nonzero exits can overlap. |
| `completion_failures` | Fetch the item by run and ID to check an explicit failure or nonzero exit in v2 and later. |
| `linked_completions` | In v3 and later, fetch each direct MCP call, completion and output by run and the three event IDs. The completion supplies the status. |
| `nested_calls` | In v4, inspect command outcomes by parent. Fetch all four event IDs with the same run and snapshot. |
| `tool_health` | Calls and errors by harness and tool. Missing results are a subset of unknown results. |
| `tool_failures` | Fetch `run` and `id` for the error receipt, then `run` and `call_id` for the original call. |
| `command_failures` | Nonzero command receipts. Fetch the returned `run` and `id` to verify the source line. |
| `missing_results` | Calls without a later linked result at this snapshot. An append may resolve them. |

### Check the evidence for one call

Use the `run` and `id` from a failure row. For a marked Codex command, use
`child_id` from the `nested_calls` investigation. The example below uses
the first failure in the demo.

```sh
row=$(demo query --snapshot "$pin" --sql "$failures" | jq '.rows[0]')
demo window --snapshot "$pin" --run "$(echo "$row" | jq '.[1]')" \
  --id "$(echo "$row" | jq '.[5]')" --budget 1024
```

The `linked-records-v1` policy requires a pinned `agent-traces/v4` store.
It accepts a call, result, linked MCP completion or marked child completion.
The reader rechecks the session manifest, link witnesses and citation ranges
in one transaction. Ambiguous links return `invalid_evidence`. A Codex file
change has no independent completion witness, so its chain returns
`unsupported_evidence`; use `fetch` or `query` instead. On
`stale_snapshot`, repeat discovery and select the anchor again.

Each member contains `[line, offset, size, digest, observations]` in source
order. Each observation contains `[id, kind, status, exit_code]`. Its array
position identifies it within that record. Only `linked_ids` belong to the
selected chain. Other observations on those lines provide context.
Count each cited range once using `source_bytes`.

By default, the budget covers 1,024 to 16,384 bytes of compact UTF-8 JSON,
excluding framing, request bytes and the MCP text copy. The reader drops whole records,
starting with the last record that does not contain the anchor. It never drops
the anchor's record: if that record alone exceeds the budget, the window returns
`result_too_large`. Check `omitted` for
`[line, offset, size, reason]`. A truncated window withholds the chain and
parent outcome. More than 512 selected observations also returns `result_too_large`.
Missing results yield `missing` coverage. Even `complete` evidence can leave
the parent outcome unknown. Child failure alone says nothing about parent
success. Neither adapter records explicit corrective links, so recovery stays
unknown.

Use a trusted local store. The reader cannot detect every change to decoded
metadata or reread the journal. To verify a citation, check the original
prefix against `journal_bytes` and `journal_sha256`, hash the cited bytes
including the newline, and check the observation at its recorded position.
Run and event IDs apply only within one snapshot.

### Limit a window exchange to 1 KiB

Pass `--compact` to `window` or set `compact: true` on `trace_window`.
Use `budget: 1024` and serialize requests without extra whitespace.
MCP clients must read `structuredContent`. Compact successes have an empty
`content` array. Omit the flag for named fields and a text copy.

The same guard selects and validates evidence in both formats. Compact mode
also limits a successful exchange to the requested budget. MCP counts the
original request and the modern JSON-RPC response, including both newlines.
The older protocol can use fewer bytes. The CLI counts each argument including
its terminator, the executable path as invoked and stdout including its newline.
If the exchange is too large, shorten the request or increase the budget.
The cap excludes discovery, startup, errors and other calls. A long request
can spend the budget before the server reads it.

The compact object contains one `v1` array. Read its fields in this order.

```text
[scope, source_sha256, run, anchor, budget, harness, journal_sha256,
 journal_bytes, coverage, parent_status, members, omitted]
```

1. Use zero-based codes for harness (`codex`, `claude-code`), coverage
   (`complete`, `missing`, `truncated`) and status (`unknown`, `ok`, `error`).
2. Each member is `[line, offset, size, digest, first_id, observations]`.
   Add each observation's zero-based position to `first_id` to get its ID.
   Each observation is a tag or `[tag, exit_code]` when an exit code exists.
3. Tags of 32 or more identify linked IDs in source order. Subtract 32
   from those tags. Divide the resulting tag by three. The remainder is the
   status code. The integer quotient indexes `call`, `result`, `command`,
   `command_completion`, `mcp_completion`, `model`, `start`, `tool_interruption`.
4. Sum member sizes for `source_bytes`. Omitted ranges keep their normal
   format. This encoding fixes `version` to `agent-traces/v4`, `policy` to
   `linked-records-v1` and `recovery` to `unknown`.

### Deliver citations within one budget

When the caller already knows the snapshot and IDs, use `trace-store cite`
to return just the source citations. This keeps the checked window in the
same process. It avoids transferring an intermediate packet and sending
the citations a second time. For the Claude Code failure in the demo, run

```sh
echo "$row" | jq -c --arg pin "$pin" \
  '{snapshot:$pin,scope:"demo",run:.[1],ids:[.[4],.[5]],anchor:.[5],budget:1024}' |
  demo cite
```

Send one compact JSON object per line. Include the complete linked IDs or
all observations in source order. The anchor must be among them. The reader
checks these IDs against the independently derived window. It returns
`scope`, `snapshot`, `run` and `citations`. Each citation is
`[id, kind, line, offset, size, digest]`. All observations on each selected
line appear together. Use `window` when you also need statuses or coverage.

Each successful delivery charges all arguments with their terminators,
the input line and the output line, including any newlines. Use short
relative paths when space is tight. Incomplete evidence, a mismatched ID
list or an overrun returns an error and ends the stream. No partial
citations are emitted. Charge retries, discovery and any further forwarding
separately. A request already over budget cannot be recalled.

Rust hosts can reuse `WindowReader::cite` and pass their framing cost in
bytes. The returned JSON has no newline. This direct path starts at the
pinned request and ends at the delivered citations. Wrapping an additional
MCP exchange between those endpoints consumes a separate transfer.

Use `cite --exact-ids` or `WindowReader::cite_exact` to require every
observation ID in source order, including siblings on the same line.
This mode checks the window at 16,384 bytes internally. Only the compact
request, framing and final JSON count against the transfer budget.

### Deliver checked citations through MCP

Use `trace_cite` on a trusted, dedicated stdio connection when you already
know the pinned scope, snapshot, run, anchor and **all** observation IDs
in source order. Use `trace_window` for journal length and prefix digest,
partial coverage or omitted records. Both tools use the same checked reader.
The citation tool refuses incomplete evidence. Its budget limits only the
client-visible exchange: the server checks the window at the 16,384-byte
maximum because that verbose packet never crosses the client boundary. It preserves source ranges,
full record digests, observation IDs, kinds, states, exit codes and link
membership. Recovery remains unknown.

The [reference client](../examples/traces/citation_wire.py) accepts the
same compact request JSON as direct delivery. After initialization, pass
the binary streams and the last request ID to one client for the lifetime
of the connection. Use one request at a time. For protocols that require
per-request metadata, also pass `meta` to the constructor.

```python
client = citation_wire.Client(proc.stdin, proc.stdout, last_id)
body, evidence, total_bytes = client.cite(outer_json_bytes)
```

The client rejects extra outer whitespace before sending. It checks the RPC ID and exact observation list before delivering
the citation JSON. It charges the outer bytes, framed requests and responses
including LF, and the final document. The default makes one attempt.
Optional busy retries share the same budget. A failed request may itself
exceed the budget. Count discovery, startup and any further forwarding
separately. Discard the connection after a framing or correlation error.

For v1, the server charges compact UTF-8 JSON for the outer request with all
observation IDs and the final document, plus the actual request frame
and the response envelope for the negotiated protocol. Longer request IDs,
whitespace and per-request metadata can prevent delivery at 1 KiB.
Increase the budget explicitly when needed. The client must check the
actual total even when the server accepts a request.

#### Keep the exact JSON with a local store

If the host already has read access to the same pinned database, it can
choose one route before sending anything. Configure the executable,
database and scope in trusted host code. Never take them from tool input.

```python
body, route, spent = client.cite_or_direct(
    outer_json_bytes, store="./trace-store", db="db", scope="study"
)
```

Use a dedicated connection and the same compact request as v1. The
reference client estimates a conservative maximum using the actual MCP
request, up to four records and the widest fields for every requested ID.
It can choose direct delivery even when a smaller actual reply would fit.
The error allowance assumes a trusted endpoint with errors of at most 512
bytes. Startup and discovery are separate.

- `mcp` counts the outer request, both framed messages and the final JSON.
- `direct` sends no MCP message. The native CLI reads the original request
  at EOF and returns the final JSON. The charge includes argv terminators
  and the output newline. Keep paths short and count any additional
  forwarding separately.

Both routes return the same citation fields. An error ends the attempt.
Use `client.cite` when MCP is mandatory or you need the extra window fields.

#### Standalone MCP with compact JSON envelopes (v3)

Use v3 when the recipient accepts compact JSON and needs to restore the
named citations locally. It makes one `trace_cite` call without a local
store or CLI fallback. Supply all observation IDs in source order.

```python
outer = citation_wire.encode_envelope(request)
delivery, spent = client.cite_envelope(outer)
request_json, citation_json, evidence = citation_wire.decode_envelope(delivery)
```

The outer request and delivery are each one compact UTF-8 JSON object
`{"v3":"…"}` without whitespace or a line ending. The string is the
unpadded base64url encoding of the corresponding v2 body without its
outer length prefix. The delivery retains the embedded request length.
Use the outer object as the tool arguments. The server returns the v1
record encoding under `structuredContent.v3`. The client checks the IDs
and anchor before combining the framed request and records for delivery.

The budget includes both envelopes and both MCP frames with line feeds.
Keep the metadata and request ID in the count. The client reserves 512
bytes for a trusted error response and stops on the first failure.
Longer IDs or metadata can prevent delivery. Setup and discovery are
separate. The decoder restores the standard compact request field order
(`snapshot`, `scope`, `run`, `ids`, `anchor`, `budget`) and the exact v1
citation JSON. It does not preserve arbitrary input whitespace or key order.
Use trusted transport and check the restored request against your expected
investigation. Forwarding the expanded documents costs additional bytes.

#### Packed client frames (v2)

Use v2 only when both ends accept binary frames. Keep the same dedicated
connection and protocol metadata. Pass all IDs in source order, including
other observations in each cited record.

```python
outer = citation_wire.pack_request(request)
delivery, total_bytes = client.cite_packed(outer)
body, evidence = citation_wire.decode_delivery(delivery)
```

The server compares the encoded IDs with the checked window. The client
counts the packed request, every stdio exchange with LF and the packed
delivery. Decode the delivery locally before using any evidence. Decoding
checks membership and restores the v1 citation JSON and evidence packet.
Use v1 for named JSON at both boundaries or v3 for compact JSON envelopes.

Each binary frame starts with a two-byte big-endian body length. The
request body uses the v1 snapshot, run, anchor and budget encoding,
then a framed UTF-8 scope and all IDs as unsigned LEB128 integers.
`arguments.v2` encodes this body as unpadded base64url. The response
uses the v1 record encoding under `structuredContent.v2`. The delivery
body contains the framed request followed by the decoded record bytes.
Keep it on the trusted connection. The frame provides no authentication.

#### Citation format v1

Both `arguments.v1` and `structuredContent.v1` are unpadded base64url.
Integers use unsigned LEB128. The request contains the 32 snapshot bytes,
run, anchor, budget minus 1,024, then the UTF-8 scope. The response uses
the scope, snapshot and run of the matching request. Do not detach or
reuse replies across connections.

1. Read a header byte. Bits 0–1 encode parent status and bit 2 encodes
   the harness using the compact window codes. Bits 3–6 indicate explicit
   coordinates for records one through four. Bit 7 is reserved.
2. For explicit coordinates, read line, byte offset and first observation
   ID. Otherwise advance one line, the previous record size and the previous
   observation count. The first record always has explicit coordinates.
3. Read the record size, 32 digest bytes and observation tags. The low six
   bits of each tag use the compact window codes. Bit 6 adds a ZigZag-encoded
   exit code after the tag. Bit 7 marks the last observation in the record.
   Repeat through the end of the response.

### Account for a Rust client answer

For a named `trace_window` response, check the JSON-RPC request ID and pass
the response's `result` object to `trace_store::window_receipt::named_window`.
It returns the borrowed structured packet and its size in bytes for
`Window::packet_bytes`. The client compares the text copy with the serialized
packet and parses the text only if the bytes differ. Mismatched content,
duplicate keys in the text and tool errors fail the check. Compact responses
have no text copy and use the compact decoding procedure above.

After verifying the evidence, pass the exact logical request bytes and
ordered `Window` projections to `trace_store::window_receipt::encode`.
The returned `Answer` contains the projected JSON body and an in-memory
receipt. Use `encode_without_receipt(&windows)` for the same body without
hashing or accounting. Both functions expect verified inputs. Neither
function checks lineage or grants access to a store.

Count each source record once per window, even when it has several cited
observations. Use decoded packet sizes for compact responses. Only a
verified successful correction counts as recovered. A zero recovery
count can include unknown outcomes.

The receipt hashes the answer body and counts logical request and response
bytes. It excludes transport framing, discovery and retries. Measure these
separately for a transfer limit. Use `observation` to record elapsed
nanoseconds and peak resident bytes separately from the deterministic
receipt. The library sends and persists neither record.

### Read older agent stores

New stores index events by run and source line. On older v4 stores, the
first window for a session checks source order and records the boundaries
in memory. Keep the MCP server, Rust reader or `cite` stream open to reuse
that work on Unix. The reader retains up to 200 KiB of position bits for at
most 64 sessions. It rereads the evidence inside each transaction.
Database changes invalidate cached positions. Evicted sessions, writes
and new processes can require another scan. No database migration runs.

For frequent cold starts, replay the same journals in the same order into a
separate new database. Compare snapshot hashes and citations before switching
the configured path. Keep the original database available for rollback.

### Export or replay a query page

Use `query --html` for a standalone document, `query --html-json` for a JSON
envelope, or `trace_query` with `html: true` for the same envelope over MCP.

If your MCP client reads `structuredContent`, set `compact: true` on
`trace_query` to omit the duplicate text on success. The page, snapshot
checks and cursor stay the same. Count the request and response frames
along with the plan and final answer. This flag alone sets no byte limit.
The envelope replaces `columns` and `rows` with `html` and keeps page metadata.
The export includes **SQL, bindings, scope and selected values**. Review it
before sharing. The server never writes the file.

1. Check the exit status before opening the file. One report covers one page.
   For more rows, use a unique order and pass the next cursor with the same query.
   If HTML exceeds 64 KiB, reduce the page size, projected columns or bindings.
2. Copy the JSON under **Replay this page** into `trace_query` or pipe it to
   `demo query --input-json`. Add `--html` to regenerate the document.
   Specify each of `snapshot`, `limit` and `cursor` at most once across JSON and flags.
3. If the source advanced, the replay returns `stale_snapshot`. Start again
   with discovery. A pin cannot restore old data or stabilize nondeterministic SQL.

## Import Codex and Claude Code

Choose one session file per import. Replace the two paths below with local
JSONL files. Use a fresh database for the first import. The scope labels
**all** imported records, so select files from the intended project yourself.

```sh
work=$(mktemp -d)
agent_trace() { trace-store "$@" --db "$work/agents.db" --scope project; }
agent_trace ingest /path/to/rollout.jsonl --format codex
agent_trace ingest /path/to/session.jsonl --format claude-code
agent_trace describe
agent_trace query --sql 'SELECT harness, calls, errors, unknown_results FROM runs ORDER BY run'
agent_trace query --sql 'SELECT run,id,turn,exit_code FROM events WHERE kind = ? AND exit_code <> 0 ORDER BY run,id' --params '["command"]'
agent_trace report --html > "$work/summary.html"
```

Repeat the same import after the journal grows. A replay returns
`inserted=0`. The importer verifies the stored byte prefix before appending.
Each session allows 64 MiB, 200,000 lines and 200,000 observations. Lines
must fit in 1 MiB including the newline, or 4 MiB for Codex in v3 and later.
A changed prefix, partial
line or conflicting session ID rolls back the batch. Wait for a stable file
on `source_busy`. Use a new store for a rewritten session.

### Follow an active journal

Run one foreground writer per explicit path. Both harnesses can share the
same agent database and scope. For example, using the function above, run

```sh
agent_trace watch /path/to/session.jsonl --format claude-code --interval-ms 1000
```

The writer polls every second by default. Choose 100 to 60000 milliseconds.
Stop with Ctrl-C and rerun to resume. Use `--polls N` for a finite run.
Each poll reads through the last complete line available at its start.
The writer checks the saved prefix before appending. It skips idle reads
based on length and modification time and rechecks every 60 polls and on
the final poll. A new session ID at the same path starts another run.

Read stdout as JSON Lines. The first receipt and subsequent changes include
`pending` when bytes remain beyond the checkpoint. An incomplete last line
can leave `pending: true` even at a successful finite exit. A `waiting`
record indicates a missing file, missing identity or events, or temporary
contention. If that condition persists through the last poll, the writer exits
with an error. A malformed complete record or changed committed prefix stops
the writer and rolls back the batch. After a snapshot advances, describe
again and restart the investigation with the new pin.

### Inspect diagnostic evidence before a repeat

Use the local Rust API on a pinned Codex or Claude Code journal. Supply
the complete bytes through a newline and the SHA-256 recorded for that
prefix. Keep the source and report private.

```rust
let report = trace_store::diagnostics::inspect(harness, &prefix, &expected_sha256)?;
for failure in &report.failures {
    for read in &report.reads {
        if failure.related_reads.contains(&read.result) {
            println!("{:?} at line {}", read.comparison, read.result.line);
        }
    }
}
```

Each report covers one session, up to 64 MiB and 4,096 tool calls.
Oversized inputs fail. Pin a shorter complete prefix to move the cutoff.
Citations identify the record by line, byte offset, size and digest.
Claude Code citations also identify the zero-based content block.
Reports omit paths, commands and output text. The reader examines the
original journal in memory and leaves the SQLite store unchanged.

Codex matches the command, working directory, source and thread of
completed commands. Both source order and execution timestamps must
place the diagnostic between the failure and the next attempt.
Claude Code matches the tool name and typed input on the same ancestry
branch. Both harnesses require a successful read of the same target.
The reader requires successful, nonempty output. For Claude Code, a
`Read` result must match the file state. For Codex, inspect `target_source`
on the failure and the read to see how the reader identified the file.

| Source | What it establishes |
|---|---|
| `declared` | The caller supplied a target bound to the Codex child ID. |
| `parsed_read`, `parsed_path` | Codex supplied one parsed path. Only a read can supply diagnostic output. |
| `literal_read` | A single literal file operand of `cat`, `head`, `tail` or `rtk read`. The reader also accepts `head` and `tail` with `-n N` before the file, or `rtk read FILE` followed by `--head-lines N`, `--tail-lines N` or `--max-lines N`. Counts must be positive. |
| `git_remote` | The failed `git ls-remote` command names a remote selector. The journal cannot establish its resolved address. |
| `github_query` | The failed command selects an API endpoint, a repository issue list or an issue artifact. The command alone cannot verify remote state. |
| `script_operand` | A Python or Node invocation names an entry point. Python may have trailing arguments and a literal `env NAME=value` prefix. |
| `pytest_selector` | `python [-B] -m pytest [-q] PATH` names one test selector. It may refer to a directory. It does not establish which file failed. |
| `claude_file` | The Claude Code input supplies a file path. |

The fallback accepts a narrow set of literal operands. It never executes
shell text. Compound commands, shell expansion and multiple test selectors
require other evidence. Neither a script nor a selector establishes a read.
A null source means the target is unknown. For repeated remote queries,
`query_only` means the cited command identifies a selector. It supplies
no file identity or read evidence. Inspect the citation in the pinned
journal to see the selector. The report omits raw arguments.
An observed output change can reflect formatting or truncation. It
does not prove the underlying file changed. A preview covers only the
returned portion of a file.

`EvidenceObserved` means a qualifying read occurred. Inspect its comparison
before drawing conclusions. `FirstObserved` applies only to visible reads.
`Repeated` means the same output appeared earlier on that target.
`Changed` requires different output for the same request. `DifferentRequest`
leaves the cause of an output difference unresolved. A matching output
takes precedence over a matching request, then the latest completion wins.

Other statuses explain missing or conflicting targets, ambiguous repeats,
or a lack of verified reads or repeats. These leave novelty unknown.
Repetition alone cannot establish retry intent, learning or recovery.

### Capture nested Codex commands

In a Codex `functions.exec` cell, run `trace-store boundary` as the
first command in the same shell as the work. The command prints one JSON
line containing the SHA-256 of `CODEX_TOOL_CALL_ID`. It opens no database.
The example stops before running the work if Codex omits that variable.
Use the release build from the repository root.

```js
const result = await tools.exec_command({
  cmd: "engine/target/release/trace-store boundary && cargo fmt --manifest-path engine/Cargo.toml -p trace-store -- --check"
})
const [marker, ...output] = result.output.split("\n")
text({ ...result, output: marker + "\n" })
// Inspect output.join("\n") separately. Only the marker belongs in the receipt.
```

Return one structured receipt per finished command in the same cell.
For parallel commands, keep each result with its own marker. The helper
adds a line to stdout, so strip it before parsing command output.
It does not install a hook or change shell permissions.

For a command whose target the harness cannot parse, use
`trace-store boundary --target /absolute/path` at the same position.
It preserves the child marker and adds a second JSON line with hashes
of the child ID and declared path. Strip both lines before parsing output.
The helper never opens the target. The path can still appear in the
shell command recorded by the host. Use the same command for the repeat.
The reader resolves a relative read against its recorded absolute working
directory and ignores `.` components in the operand. For example, a
declaration of `/work/src/lib.rs` matches `cat ./src/lib.rs` from `/work`
or `file:///work`. A local file URI must have an empty authority. The
reader decodes each directory segment once and rejects malformed escapes,
encoded separators, dot segments, controls, queries and fragments.
Use absolute file paths without `..` or empty components for declarations.
When a parsed relative path contains `..` or has only a symbolic working
directory, the reader compares the exact directory and path together.
That spelling cannot equal an absolute declaration, so a declaration on the
same command identifies its target. An exact parsed path that disagrees
with the declaration rejects the journal. Output counts as a declaration
only when its first line is a child marker; a marker for another call
rejects the journal, and other output is read normally.
It never consults the current filesystem or resolves symlinks.
A declaration alone cannot verify a read or
authenticate a command.

Import the journal into a v4 store. Run the `nested_calls` query from
`describe` or `trace_describe`. The [linker](../engine/crates/trace-store/src/link_nested.sql)
checks the command ID against its recorded output and the returned marker.
It also checks the session, turn, event order, exit code and status. A
duplicate receipt or conflicting ID can revoke a link on a later append.
The marker provides correlation only. Treat the journal as untrusted data.

This requires a Codex host that records the child output and the parent
receipt. Unmarked calls, missing receipts, detached commands that finish
in another cell, file edits and nested MCP calls have no such link.
A failed child can belong to a successful investigation. The parent's
status remains independent.

### Adapter contract

The [Rust adapter](../engine/crates/trace-store/src/adapter.rs) identifies a
session by harness and hashed journal ID. `ingest_agent` maps each source
line to zero or more observations. Unrecognized record kinds contribute
to the source hash but produce no observations. The [writer](../engine/crates/trace-store/src/agent.rs)
assigns IDs in source order and commits each batch with its checkpoint.
New stores use [agent-traces/v4](../engine/crates/trace-store/src/agent.sql).
Existing v1 through v3 stores retain their original decoding rules on reads
and appends. To use v4, import the original journals into a separate empty
database. Refresh pins and event IDs there. Reimporting cannot add missing markers.

| Relation | Interpretation |
| --- | --- |
| `sessions`, `runs` | One run per session. A turn starts at a Codex task start or a Claude Code user prompt. Turn zero precedes the first observed start. |
| `events` | Source observations, including duplicates. Use `run,id` to fetch an event. Verify its `digest` against `size` bytes at `offset` in the original file. Several observations may cite the same line. |
| `spans` | Each tool call ID pairs with its first later result in the same session. Claude Code uses the tool result error flag. A Codex output alone leaves status unknown. Unlinked outputs remain separate events. |
| `completions` | Latest Codex command, MCP call or file change per run, kind and hashed item ID in v2 and later. Failed items count as errors. Completed items with a conflicting nonzero exit have unknown status. |
| `mcp_links` | In v3 and later, one verified chain per run and hashed call ID. A linked span keeps the output in `result_id` and cites the status in `completion_id`. |
| `nested_calls` | One row per linked child command. `parent_id` identifies the outer call and `child_id` identifies the command completion. `result_id` and `receipt_id` cite the outer output and the command receipt on that line. |
| `models` | Latest Claude Code usage record per message ID. Cache reads and writes have separate columns. Codex reports cumulative usage in `events` with `kind='cumulative_usage'`. Never sum those snapshots. |
| `outcomes` | Confirmed tool failures have unknown recovery. Neither adapter infers retries from repeated calls. |

The [writer checks](../engine/crates/trace-store/src/link_mcp.sql) for one
Codex function call, one MCP completion and one function output in that order.
All three must share the call ID and turn. The completion must belong to the
session, match the MCP server, tool and parsed argument object, and report
`completed` or `failed`. The writer stores hashes for matching and omits
argument values. A later duplicate revokes the link at the next snapshot.
Missing evidence, timing alone and nested script operations leave the outer
status unknown. A linked failure appears in both tool and completion counts.
Do not add these totals.

In v2 and later a Claude Code user record
with `toolUseResult.interrupted=true` contributes one interruption.
Its explicit errors remain errors and otherwise successful tool results
on that record become unknown. Zero counts mean no observations in this
projection. Cache fields can overlap input tokens across harnesses.
Missing fields contribute nothing to sums. A wholly missing field stays null.

Codex structured command receipts appear as `command` events. A nonzero
exit applies to the command alone. Receipts only cover recognizable
structured outputs. Treat their contents as untrusted observations.
Missing usage and recovery costs remain null. This store omits prompts,
arguments, raw results and source paths. Tool and model names, timestamps,
counts and hashes can still reveal sensitive metadata.

Pin the top-level `source_sha256` from `describe` across calls. It covers
the ordered session manifest. For one journal, use `sessions.source_sha256`
and `sessions.bytes` to verify the imported prefix. MCP reads the most
recent committed snapshot. It does not watch files or run imports.

## Try two imports

Run these commands from the repository root. They create
a private temporary directory. Keep the database in a persistent directory
for regular use.

```sh
work=$(mktemp -d)
trace() { trace-store "$@" --db "$work/demo.db" --scope demo; }
head -n 2 examples/retries.ndjson > "$work/events.jsonl"
trace ingest "$work/events.jsonl"
tail -n +3 examples/retries.ndjson >> "$work/events.jsonl"
trace ingest "$work/events.jsonl"
trace describe
```

The first import inserts two events. The second inserts five. Repeating the
last import returns `inserted=0`. The receipt includes the total scoped event
count, byte position and SHA-256 of the entire file, including skipped scopes.

## Connect an MCP client

1. Import the demo above or choose an existing database and its bound scope.
2. From the repository root, build the optional [Rust stdio server](../engine/crates/trace-mcp/src/main.rs).
   Building only `trace-store` leaves the MCP SDK out of the CLI.

   ```sh
   cargo build --locked --release --manifest-path engine/Cargo.toml -p trace-mcp
   printf '%s\n' "$PWD/engine/target/release/trace-mcp" "$work/demo.db"
   ```

3. Set the client's stdio command to the first printed path. Pass only the
   database path and exact scope. Remove the script argument from older configurations.
   For clients that
   accept `mcpServers`, replace the example paths below with the printed paths.

   ```json
   {
     "mcpServers": {
       "traces": {
         "command": "/absolute/path/to/trace-mcp",
         "args": ["/absolute/path/to/demo.db", "demo"]
       }
     }
   }
   ```

4. Start with `trace_describe` and empty arguments. The single-journal demo
   below has seven events and two runs. For the agent example, use
   `agents.db` and `project` and run the SQL returned by discovery.
   Copy `source_sha256` to the optional `snapshot` argument on later
   reads. On `stale_snapshot`, restart the investigation with a fresh description.

| Tool | Example arguments | Result |
| --- | --- | --- |
| `trace_investigate` | `{"budget":4096,"limit":5}` | Up to five cited failures from a v4 agent store |
| `trace_describe` | `{}` | Scope, snapshot, counts, schema, functions and budgets |
| `trace_query` | `{"sql":"SELECT id FROM events WHERE run=? ORDER BY seq","params":[1],"limit":2}` | IDs 10 and 11, then 12 and 13 when repeated with `cursor` set to `next_cursor` |
| `trace_fetch` | `{"run":1,"id":12}` | Event and byte citation. An absent ID returns `returned=0` and `event=null` |
| `trace_window` | Supply `snapshot`, `run`, `id` and `budget` | [Checked evidence for one call](#check-the-evidence-for-one-call) |
| `trace_cite` | Supply one encoded investigation, `v1`, `v2` or `v3` | [Complete citations within a transfer budget](#deliver-checked-citations-through-mcp) |
| `trace_report` | `{}` or `{"html":true}` | Retry summary or a standalone HTML string. The client decides where to save it |

The host selects one trusted database and scope. Each call starts a fresh
read-only transaction on a blocking worker. On Unix, windows can reuse one
dedicated connection and its prepared statements. The reader checks file
identity and the pinned snapshot on every call. It discards the connection
on a read failure. Other operations open separate connections. A concurrent call receives
a busy error. Retry after the active transaction closes. Cancellation and
the ten-second response timeout signal SQLite through its progress handler.
Cancellation is cooperative. A worker can finish later if blocked on I/O.
The server exposes no ingestion tool, arbitrary file reader or network listener.
The 64 KiB response limit applies before MCP wraps the JSON as structured
content and text.

## Investigate a single-journal snapshot

1. Run `describe` to discover the tables, columns, allowed functions and limits.
   Pin its `source_sha256` across reads. A pin detects changes. The database
   retains only the latest snapshot.
2. Start with an aggregate. Bind values with `--params` as a JSON object for
   named parameters or an array for positional parameters.
3. Inspect the matching events. Save the snapshot hash, scope, SQL, parameters
   and citations with any conclusions.

```sh
pin=$(trace describe | jq -r .source_sha256)
trace query --snapshot "$pin" --sql '
  SELECT e.tool, count(*) AS failures, count(o.win) AS recoveries,
         count(o.cost) AS measured, avg(o.cost) AS mean_tokens
  FROM outcomes o JOIN events e USING (run,seq)
  GROUP BY e.tool ORDER BY failures DESC, e.tool'
trace query --snapshot "$pin" --params '{"run":1}' <<'SQL'
SELECT seq,id,parent,tool,status,tokens,offset,size,digest
FROM events WHERE run=:run ORDER BY seq
SQL
trace report --snapshot "$pin" --html > "$work/retries.html"
trace fetch --run 1 --id 12 --snapshot "$pin"
```

The first command uses `jq` for convenience. You can also copy the digest
directly from `trace describe`. The demo shows one recovery for `fetch`
after 18 tokens. Run 1 connects the
failed call 10 to retry 12 through `parent`. The interrupted `check` run has
no measured recovery. Omit `--html` for the [JSON report and outcome definitions](trace-report.md).
Check the exit status before opening redirected output.

| Relation | How to use it |
| --- | --- |
| `events` | One row per `(run, seq)`. Join a parent by run and ID. The call signature hashes the tool and arguments. Cite the original line with its zero-based byte offset, size including any newline and SHA-256 digest. |
| `runs` | Counts include retries. A null terminal means no observed end. Check `missing_usage` before interpreting `known_tokens`, which sums reported usage only. |
| `outcomes` | One row per initial failed call. Join `seq`, `retry` or `win` to the corresponding event sequence in that run. A null cost means no observed recovery or incomplete usage. |

## Operate the single-journal store

Follow the [input contract](trace-report.md). Each import requires complete
records and gap-free sequences per run. Runs may remain open across imports.
The whole journal can contain up to 200,000 records or 64 MiB, whichever comes
first, with at most 1 MiB per line. Keep the journal stable during import.
Terminate the previous record with a newline before appending another.

Each `ingest` rehashes the stored prefix to detect corrections or truncation.
Read cost grows with file size. Only appended records need parsing, and only
affected runs need validation. Adding a newline to a previously unterminated
record updates its citation. Events and the checkpoint commit together.
An invalid batch leaves the previous snapshot intact. An unsuccessful first
import can leave an empty database file.

- For incomplete input or `source_busy`, wait for complete records and retry.
  For `SQLITE_BUSY`, let the competing reader or writer finish and repeat the
  command. The SQLite lock wait is two seconds.
- For `source_changed`, use a fresh database for the corrected or rotated file.
  Keep the original journal to verify citations. For `wrong_scope` or
  `wrong_store`, check the path, scope and version (`trace-store/v1`).
- For `stale_snapshot`, repeat discovery and rerun the investigation against
  the new hash. Each read checks its pin and reads data in one transaction.

## Agent boundaries

Give the agent read access to a trusted local database. Reserve `ingest` for
the writer. Scope binds the database and filters the single-journal format. File
permissions control access. Treat tool names as untrusted data. The database
retains names, identifiers, usage and hashes. It omits raw arguments and
payloads. Hashes may disclose equality or allow guesses about sensitive values.

`query` accepts one read-only SQLite statement via `--sql` or stdin. It allows
the relations and functions listed by `describe` for the selected format. Writes,
attachments, extension loading and direct checkpoint reads are denied.
Use up to 8 KiB of SQL, 64 columns and 64 scalar bindings in 64 KiB of JSON.
Return text, finite numbers or null. The five-second SQLite progress check
is cooperative. Use OS resource isolation for untrusted workloads.

Read `rows` in `columns` order. Use `returned` for the page count. The default is 50 rows. Set `--limit` from
1 through 200. Output is capped at 64 KiB. For deterministic queries with
a unique ordering, repeat the same SQL and bindings with `--cursor` set to
`next_cursor` when `truncated` is true. Each page reruns the query and skips
rows already returned. A cursor detects changes to the snapshot, scope, SQL
or bindings. It cannot stabilize time-dependent expressions or unordered SQL.
After 999,999 skipped rows, or for deep pages, use a key range instead, for example
`WHERE (run,seq) > (?,?) ORDER BY run,seq` on events. Count with SQL to obtain
a total. A SQL `LIMIT` restricts the query itself.

Success exits 0. Runtime errors return JSON with `error` and `message` on stdout
and exit 1. Invalid command syntax exits 2.

## Check MCP compatibility

Run [the stdio tests](../tests/test-trace-mcp.py) from a contributor checkout
with native build prerequisites and the SQLite headers available.

```sh
just loadable
cargo build --locked --manifest-path engine/Cargo.toml -p trace-mcp -p trace-store
python3 tests/test-trace-store.py
python3 tests/test-trace-report.py
cargo test --locked --manifest-path engine/Cargo.toml -p trace-store -p trace-mcp
python3 tests/test-trace-mcp.py -v
```

Python 3.11+ runs the CLI and protocol test drivers. Rust replays the
[frozen v1 fixtures](../engine/crates/trace-store/tests/legacy.rs).
The tests exercise modern per-request metadata, discovery, caching hints,
tools and legacy initialization against disposable stores. To validate the
messages and tool schemas independently, use a test environment with
`jsonschema` 4 and set `MCP_SCHEMA` to a local copy of the
[official 2026-07-28 schema](https://github.com/modelcontextprotocol/modelcontextprotocol/blob/main/schema/2026-07-28/schema.json).
Use `ENGINE_BIN` to override the debug binary directory.

## Resume a Rust investigation after a crash

Use `trace_store::checkpoint::Checkpoint` for a **fixed sequence of local
reads**. The Rust host owns a separate private SQLite file per job. It can
restart without holding the source database open between steps. CLI and MCP
clients retain their existing read-only interfaces for investigations.

Build the plan once. Use the scope and `source_sha256` from the agent store
and a fresh nonce for each independent job. For example, to investigate a
known event and inspect its linked records, construct these JSON bytes in Rust.

```rust
let input = serde_json::to_vec(&serde_json::json!({
    "nonce": job_nonce,
    "scope": scope,
    "snapshot": source_sha256,
    "budget": 4096,
    "steps": [
        {"name":"window","args":{"run":run,"id":anchor,"budget":4096}},
        {"name":"fetch","args":{"run":run,"id":anchor}}
    ]
}))?;
let id = Checkpoint::id(&input);
```

1. Save the ID and checkpoint path in trusted job metadata before calling
   `Checkpoint::create(path, source, scope, &input)`. Use a new file in a
   private directory. The file contains query text, parameters and evidence.
2. On restart call `Checkpoint::resume(path, source, scope, &id)`. Read
   `job.progress()?`. While `ready` is false, call
   `job.advance(progress.completed)?` and use the returned progress.
   A stale position fails. Reload progress after another worker wins.
   A busy or changed source leaves the position unchanged. Retry after the
   cause clears. If a checkpoint write reports an I/O error, follow the
   recovery procedure below.
3. If ready and unacknowledged, call `job.pending()?`. The library reruns
   committed reads to check their results against the pinned source. Use
   deterministic queries with a stable order. On a changed snapshot or
   evidence mismatch, inspect the source and start a separate investigation.
4. At the destination, commit the job ID, answer and its effect in one
   transaction. On a duplicate ID, compare the answer bytes. If they differ,
   stop without acknowledging. If they match, skip the effect. After durable
   acceptance call `job.acknowledge(&body)?`. A crash before acknowledgement
   can deliver the same bytes again. Keep the file and ID through recovery.

Both creation and resume set `synchronous=EXTRA` on the checkpoint connection.
In the default DELETE journal mode, SQLite requests a directory sync after
removing the rollback journal. This can add commit latency. Power-loss
durability depends on the filesystem and device honoring those requests.

A directory sync can fail after SQLite has removed the journal. The write
may already be visible. If initialization, saving or committing fails after
file creation, the operation returns `checkpoint_reopen_required`. Every
subsequent operation on that handle returns the same code.

1. Resolve the storage problem. Call `Checkpoint::resume` with the original
   file, source, scope and saved ID. Resume checks committed progress before
   returning a usable handle. If it fails, preserve the file and destination
   record for diagnosis.
2. Read `job.progress()?`. Stop if acknowledged. If ready, retrieve the
   pending bytes and follow the destination deduplication rule above.
3. Otherwise advance from the recovered `completed` position. The failed
   operation may have committed, so discard the previous position.

Plans accept 1–32 steps, a 1–128 byte nonce and a 1,024–16,384 byte budget.
Use first-page `investigate` or `query`, named `window` or `fetch` requests.
A checkpoint rechecks its committed investigation page before delivery.
The budget covers the exact plan bytes and one JSON answer. The host rebuilds
the ledger from committed results on restart. A crash before a step commits
can repeat its local read. A committed step keeps its position and byte cost.
Progress and resume are local
calls. Account separately for any network traffic, retries or duplicate
delivery. The results array follows execution order and shares the envelope's
scope, version and source hash.

A step that cannot fit stops the job with `coverage: "budget"` and keeps
the preceding results. A step that the pinned source rejects on every try
also stops the job and keeps the preceding results. Examples are an invalid
request, SQL the guard refuses, unsupported evidence and an anchor too large
for its window. The answer then has `failed: {"step": N, "error": {...}}`,
where `N` is the position in execution order, and coverage stays incomplete.
Fix the plan and start a separate investigation. Missing fetches, incomplete windows and truncated
queries keep coverage incomplete through later successful reads. Complete
coverage applies only to the specified reads. It cannot establish absence
outside the query or prove recovery. Recovery stays unknown.

Recovery starts after creation commits. If creation was interrupted, first
try to resume with the saved ID. Preserve an unreadable file for diagnosis.
Use a fresh path only after confirming no job was committed. Protect the
file against replacement and rollback. Its checksum detects accidental
damage and does not authenticate a hostile file.

### Check known failures before reading optional context

Set `"policy":"linked_failures"` in the plan to check every named window
before running queries or fetches. Use a distinct `(run, id)` per window.
Choose the failed result or completion as the anchor. A call ID alone cannot
establish that the call failed. For example, this plan checks both targets
before fetching context.

```rust
let input = serde_json::to_vec(&serde_json::json!({
    "nonce": job_nonce, "scope": scope, "snapshot": source_sha256,
    "budget": 4096, "policy": "linked_failures",
    "steps": [
        {"name":"fetch","args":{"run":run,"id":context_id}},
        {"name":"window","args":{"run":run,"id":first_result,"budget":4096}},
        {"name":"window","args":{"run":run,"id":second_result,"budget":4096}}
    ]
}))?;
```

Windows keep their relative order. Each must pass the existing link checks,
have complete coverage and show an error on the anchor itself. If all pass,
the job returns `satisfied: true` and skips the remaining context. Skipping
context leaves overall coverage incomplete. Otherwise the job returns
`satisfied: false` and reads context in its original order until the plan
ends or the byte cap stops it. A window that the guards reject ends the job
with `failed` and `satisfied: false`.
The delivery check reruns committed steps, including after a restart.

Omit the policy or use `"ordered"` when every step is required. Ordered
plans retain their original output without a `satisfied` field.
