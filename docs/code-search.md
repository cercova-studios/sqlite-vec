# Search committed code

Use `vecsearch` to search a local Git snapshot and retrieve the exact indexed
bytes behind a result. Uncommitted edits do not change the snapshot.

## Try it

Run these commands from this repository with Cargo, Git supporting
`--no-lazy-fetch`, and jq. Use a fresh data directory.

```sh
cargo build --manifest-path engine/Cargo.toml -p vecsearch-server
vec=engine/target/debug/vecsearch
data=$(mktemp -d)
"$vec" --data-dir "$data" ingest-code code engine/crates/vecsearch-server
"$vec" --data-dir "$data" --format json search code '{"query":{"match":{"body":"indices"}},"size":2}' > "$data/hits.json"
jq '.coverage, .hits.hits, .citations' "$data/hits.json"
jq '.citations' "$data/hits.json" | "$vec" --data-dir "$data" fetch code -
```

The import prints the commit, indexed file and span counts, skipped entry count
and undo request ID. For a single non-fuzzy `body` term on code, search
returns JSON with a path and `[line_number, text]` pairs per hit. The
corresponding entry in `citations` contains `index`, `id` and `check`.
Pass it unchanged in a citation array to fetch the surrounding indexed span.

Line selection ignores ASCII case and preserves the spelling in the source.
Full-text search can match separate tokens without a literal match. In that
case the hit has an empty `lines` array, coverage is incomplete and the
citation still works. Line numbers refer to the file. Each line shows only
the portion inside that span, without its newline.

Use `--format json search INDEX QUERY --full` or set MCP `full` to true for the
detailed response. Explicit projections, sorting, aggregations, rescoring,
vector queries and mixed document pages bypass line selection.
An explicit `_source` field list or `false` suppresses the citation array
contents. A full citation identifies its index, document, path,
revision, file and span hashes, zero-based half-open byte range and one-based
inclusive lines. Long lines can cross spans.

## Find an exact identifier

Use the same data directory to find every matching line in the index.

```sh
"$vec" --data-dir "$data" identifier code build_tools > "$data/files.json"
jq '.occurrences, .files' "$data/files.json"
jq '[.files[].citation]' "$data/files.json" | "$vec" --data-dir "$data" fetch code -
```

In MCP, pass `index` and `name` to `identifier`. Each file has one
`citation` with its path and check, shared by all its numbered lines.
Pass 1 to 64 distinct file citations to `fetch` to read the complete
indexed files in request order. Keep span citations in separate batches.
A missing file or a changed revision or digest rejects the entire file batch.

Names start with an underscore or Unicode XID_Start character. The remaining
characters follow XID_Continue. Matching is case-sensitive and includes
comments and strings. Each line appears once even if it contains several
occurrences. The count includes every occurrence. Files sort by path and
lines by number. An absent name returns an empty `files` array.

Both operations scan and verify the whole indexed snapshot in memory.
Use a dedicated code index. Search rejects more than 65,536 matching
lines without returning a partial result. Check the import receipt for
skipped files before treating the result as exhaustive for the folder.

## Read results safely

- Check `coverage.complete`. It refers to matching indexed documents. It says
  nothing about skipped files, relevance or completeness of an answer.
  `truncated` means the result window omitted known hits. An approximate,
  multi-shard or compound search can have both flags false. A total with
  relation `gte` is a lower bound.
- Pass 1 to 64 distinct span citations from the same index to `fetch`. It returns
  rows in request order and reports absent IDs in `coverage.missing_ids`.
  A stale citation rejects the whole batch. Search again to obtain current
  citations. Use `get` only when an unchecked document lookup is sufficient.
- For MCP, start `vecsearch --data-dir PATH mcp`. Pass `index` and `query` to
  `search`, then pass `index` and the returned `citations` to `fetch`.
  Tool calls are read-only by default. Only start `mcp --allow-writes` for a
  trusted client. This grants all write tools for that process. The engine
  can still create local storage on startup in either mode.

## Refresh or undo

Choose a trusted folder and a dedicated index. The importer includes all
eligible committed files under that folder, including configuration files.
It skips symlinks, submodules, empty files, files over 1 MiB, paths over 4096
bytes and content with NUL bytes or invalid UTF-8. Invalid UTF-8 paths fail
the import. Limits are 4 MiB of Git listing, 16 MiB of eligible blob input
and 8192 spans of at most 4096 bytes each.

**Replacement removes every document absent from the selected snapshot.**
After committing source changes, run
`vecsearch --data-dir PATH ingest-code INDEX FOLDER --replace`.
A different revision invalidates old citations even for unchanged text.
If initial loading left an empty index, the same command retries the import.
The index must have the original mapping and settings.

Use `vecsearch --data-dir PATH undo INDEX REQUEST_ID` to preview the undo.
Add `--execute` to apply it. Restart a running MCP server to discover a newly
created index.
