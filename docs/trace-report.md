# Which tool retries recovered?

For incremental imports and custom SQL queries, use the
[persistent trace store](trace-store.md). Both commands use the same event format.

The [native report](../engine/crates/trace-store/src/report.rs) reads a local JSONL file and builds a private
in-memory database for this invocation. The commands below use the
[included example](../examples/retries.ndjson) from the repository root.

```sh
cargo build --locked --release --manifest-path engine/Cargo.toml -p trace-store
export PATH="$PWD/engine/target/release:$PATH"
trace-report examples/retries.ndjson --scope demo > retries.json
trace-report examples/retries.ndjson --scope demo --verify retries.json
trace-report examples/retries.ndjson --scope demo --html > retries.html
```

Open `retries.html` offline. Both failed calls were retried unchanged. One recovered
after 18 tokens and the other run was interrupted. The JSON report includes the
same counts and byte references. Use fresh output paths because shell redirection
replaces existing files before Python runs.

## Input

Provide one UTF-8 JSON object per line with unique keys. The CLI reads at most
200,000 records and 64 MiB per file, with a 1 MiB limit per line including
its newline. Keep JSON nesting within 128 levels. Every record must have
a string `scope`. Use an exact printable
scope of 1–128 characters. Records in other scopes do not enter SQLite.

| Field | Meaning in the selected scope |
| --- | --- |
| `run`, `id`, `seq` | Nonnegative signed 64-bit integers. Within each run, IDs are unique and sequence numbers start at zero without gaps. File order can differ. |
| `kind`, `status` | Optional first event `start/open`, `call/ok` or `call/error`, `think/ok`, optional final `end/closed` or `end/interrupted`. |
| `tool`, `args` | Every call has a nonempty tool name and a JSON object of arguments. Object key order is ignored. Array order, case and numeric representation can change the match. |
| `parent` | Omit or use null for initial calls. Each retry points directly to the original failed call ID, including later retries. Parent IDs must refer to earlier events in the same run. |
| `tokens` | Usage for this event, from 0 through 2147483647. Missing or null means unknown. |

Map harness-specific records into this format first. Use a snapshot you are
authorized to read. Scope filters the records in the report. It does not restrict
access to the source file. Reports include the supplied scope, identifiers, hashes
and byte positions. They omit tool names, arguments and payloads.

## Interpret the result

The `trace-retries/v1` unit is an initial failed call. A call counts once in
`repeated` if at least one linked retry has the same tool and arguments.
Divide `outcomes.recovered` by `repeated` to obtain the recovery rate when
the denominator is positive. A changed request cannot establish recovery.

- **Recovered** means an unchanged retry succeeded before the last observed event.
- **Interrupted** and **unknown** mean no recovery was observed and the run
  ended with an interruption or has no end record, respectively.
- For other closed runs, **unresolved** means an unchanged retry failed.
  **Abandoned** means no unchanged retry occurred.

Each recovery interval excludes the initial error and includes all subsequent
events through the first successful unchanged retry. `recovery_tokens` sums only
intervals with complete usage. Divide by `complete_recoveries` for the mean.
Overlapping intervals can count an event more than once, so this sum cannot
serve as a billing total. The HTML shows N/A for a zero denominator.

## Verify the evidence

The report cites the first example of each outcome in run and sequence order.
Each reference gives a zero-based byte offset, a byte count and SHA-256 over
the original line including its newline if present. The source digest covers
the whole input file, including records outside the selected scope.

`--verify` recomputes the JSON report and checks every field, ignoring object
order and whitespace. The saved JSON limit is 64 KiB. Source changes, including
line reordering, require regeneration. This checks consistency with the file.
It cannot authenticate the producer.

Exit 0 indicates success. Invalid inputs, an absent scope or a verification
mismatch return a JSON error on stdout and exit 1. Invalid CLI syntax exits 2.
Check the exit status before consuming redirected output. Run
`ENGINE_BIN=engine/target/release python3 tests/test-trace-report.py` to exercise the public commands.
