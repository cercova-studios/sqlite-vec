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

### Fetch known spans with compact citations

When you already have the span citations and need the code, use one
`fetch` call. Add `--compact` to keep each returned citation to `index`,
`id` and `check`. The body stays intact.

```sh
jq '.citations' "$data/hits.json" | "$vec" --data-dir "$data" fetch code - --compact
```

For MCP, pass `compact: true` alongside `index` and `citations` to `fetch`.
Both forms accept full and compact span citations in the same batch.
Omit the option to get full locations, including paths and line numbers.
File citations and numbered lines do not support compact output.

Check `coverage.missing_ids` before using the rows. A changed citation
rejects the entire batch. Keep the original source locations if you need
to cite them without another call. If you still need to discover the
middle spans, use [anchored search](graph.md#return-checked-code-in-one-call).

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

### Find Python definitions and calls

```sh
"$vec" --data-dir "$data" ingest-code scripts-code scripts
"$vec" --data-dir "$data" identifier scripts-code main --kind definition
"$vec" --data-dir "$data" identifier scripts-code main --kind call
```

Use `--kind definition` for Python function and method definitions, including
`async def`. Use `--kind call` for direct and attribute calls such as
`main()` and `app.main()`. In MCP, pass `kind` to `identifier`. Omit it for
the default lexical search across all indexed text.

The filter matches the exact spelling of the name in Python syntax.
It ignores comments and literal text. It does not resolve aliases or
determine which function runs. A multiline call cites the line containing
the name, which can differ from the start of the expression.

Check `scope`. `files` counts the indexed `.py` files searched and
`excluded_files` counts other files. Coverage applies only to `.py` files,
and the request fails if there are none. `unparsed_files` counts `.py` files
that contain the name but that Tree-sitter cannot parse. Their matches are
missing, so `coverage.complete` is false. Omit the kind to find the name in
those files. A broken file without the name does not affect the result.
Each filtered page is verified and defaults to
65,536 bytes. Use a smaller byte budget or a line limit if needed.
Keep the same kind on every continuation.

### Retrieve frequent identifiers with a byte budget

```sh
"$vec" --data-dir "$data" identifier code index --max-bytes 65536 > "$data/page.json"
jq '.verification, .coverage, .occurrences' "$data/page.json"
```

Use `--max-bytes` (MCP `max_bytes`) to fit as many complete matching lines
as possible in one verified response. Choose 1,024 to 65,536 bytes. The
budget covers compact UTF-8 JSON, escaping, citations, the verification
receipt, any cursor and one byte for the CLI newline. MCP transport framing
and the extra text copy are outside this payload limit.

Byte pages can exceed 256 lines or 64 files. If more lines remain, repeat
the same request with `--cursor` and the returned `coverage.next_cursor`.
If no complete matching line fits, the request fails without a partial page.
Increase the budget or use unpaged search. Choose either a byte budget or
a line limit. Both modes verify each page before delivery.

### Retrieve and verify a line-limited page

```sh
"$vec" --data-dir "$data" identifier code build_tools --limit 256 > "$data/page.json"
jq '.verification, .coverage, .files' "$data/page.json"
```

When `coverage.has_more` is true, repeat the identifier request with
`--cursor TOKEN` using `coverage.next_cursor`. Keep the name and limit
unchanged. Stop at false. Restart from the beginning after a stale cursor.
In MCP, set `limit` on `identifier` and add `cursor` for subsequent pages.
Each bounded response includes `verification.verified_files` and
`verification.verified_lines`. Both counts are zero for an empty result.
The counts and occurrences refer to the current page.

Choose a limit from 1 to 256 lines. Each bounded page contains at most
64 files and 65,536 UTF-8 bytes of line text. Metadata and JSON escaping add bytes.
A single oversized matching line causes an error when it reaches the front
of a page. Use unpaged search for that case. Unpaged responses omit the
verification receipt. Bounded search rechecks the file citations, ordered
line numbers and text against the same indexed snapshot before returning
any results. A mismatch rejects the whole page.

To check freshness later, pass a nonempty line-limited page's `files` array as
`citations` to `fetch`. This separate request checks the current index.
For larger byte pages, split rechecks into batches of at most 64 files,
256 lines and 65,536 text bytes. A recheck cannot establish whether the
caller supplied every matching line.

Both operations scan and verify the whole indexed snapshot in memory.
Use a dedicated code index. Search rejects more than 65,536 matching
lines without returning a partial result. Check the import receipt for
skipped files before treating the result as exhaustive for the folder.

## Read results safely

- Check `coverage.complete` for single-response coverage. A final page can
  omit earlier matches. `truncated` means known matches remain after the page.
  For ranked search use `coverage.next_from` as the next `from` offset.
  Stop at `has_more: false`. A null `has_more` means the end is unknown.
  If more hits remain but there is no offset, check for a zero page size
  or the 10,000-hit window limit. Keep the ranked index fixed while paging.
  A total with relation `gte` is a lower bound. This includes compound
  queries in which a text clause matched more rows than the search window.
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
