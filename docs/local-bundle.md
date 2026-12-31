# Use a project-local SQLite bundle

Keep this fork's SQLite CLI, search CLI/MCP adapter, native extension and C inputs
together in a project directory. The tools work after moving the bundle out of
the source checkout. Store application databases beside the bundle, not inside it.

## Build into a new project directory

From the source checkout, run:

```sh
python3 scripts/local_bundle.py build --output /tmp/my-project/.sqlite-vec
python3 /tmp/my-project/.sqlite-vec/tools/local_bundle.py verify /tmp/my-project/.sqlite-vec
```

Build prerequisites are Python 3.12+, Git, just, a C compiler, Rust/Cargo and the
repository's `vendor/{sqlite3.c,sqlite3.h,sqlite3ext.h,shell.c}` files. Cargo builds
offline with the adapter's committed lockfile. Populate its dependency cache once
with `cargo fetch --locked --manifest-path engine/Cargo.toml` if needed.
Running the installed CLI/MCP binaries does not require Python, Cargo or the checkout.

The builder compiles committed HEAD in a fresh temporary tree; uncommitted source
edits are excluded. The installed builder, starter app and this guide are copied
from the current checkout and included in artifact hashes. The manifest records the exact input
hashes of the native sources, vendor SQLite and adapter sources/lockfile, source
revision, platform, compiler versions, effective native flags, SQLite versions,
enabled profile and installed artifact sizes/SHA256 hashes.

`--profile default` enables FTS5 and HNSW. `--profile ivf` also enables experimental
IVF; choose a different output directory for each profile. Every build uses fresh
native and Cargo target directories, so profiles cannot reuse stale artifacts.

On macOS arm64, `--profile exact-flat` adds adaptive exact L2 retrieval to
the default profile. Check `features.exact_flat` in the manifest.
These profiles affect native artifacts. The engine uses its own statically
linked Rust binding and SQLite build.

Use the bundle on a compatible OS and architecture. Native x86-64 vector kernels
select AVX or AVX2 when the CPU and OS support it. The bundle builder uses the
host OS and architecture.

Existing output paths are rejected. A failed build retains `build.log` in the new
directory for diagnosis; a complete `manifest.json` marks success. After fixing
the cause, build into another new directory. Verification checks hashes and sizes;
it is not a signature or authentication of an untrusted bundle.

## Run a checked example project

The bundle contains a starter app that uses the installed SQLite CLI and Python
3.9+ standard library. After building and verifying the bundle above, copy the app
beside `.sqlite-vec` and run it:

```sh
cp /tmp/my-project/.sqlite-vec/examples/app.py /tmp/my-project/app.py
python3 /tmp/my-project/app.py
```

Each run retains fresh disposable databases under `/tmp/my-project/runs/`, outside
the bundle. It inserts ordinary task records and vectors, checks nearest-neighbor
IDs `101,202,303,404` and independent L2 distances `0,5,10,13`, then verifies
reopening, full/savepoint rollback and backup/restore. Success prints JSON with
`ok: true`. Run without `-O`; the app refuses to disable its assertions. The
example's explicit vectors do not require a model or embedding service.

Move the complete project directory and rerun `app.py` to check relocation. The
source checkout is unnecessary at runtime. This sample checks its small fixture;
it is not an ingestion framework or a production-data migration.

## Write, query, back up and restore

Use the bundled SQLite CLI for application writes. It registers this extension
automatically and enables FTS5. These commands create new files in `/tmp/my-project`:

```sh
/tmp/my-project/.sqlite-vec/bin/sqlite3 /tmp/my-project/app.db <<'SQL'
.bail on
CREATE TABLE tasks(id INTEGER PRIMARY KEY, title TEXT NOT NULL);
CREATE VIRTUAL TABLE vectors USING vec0(embedding float[2]);
BEGIN;
INSERT INTO tasks VALUES(1,'Try the local datastore');
INSERT INTO vectors(rowid,embedding) VALUES(1,'[1,0]');
COMMIT;
SELECT sqlite_version(), vec_version();
SELECT rowid,distance FROM vectors WHERE embedding MATCH '[1,0]' AND k=1;
.backup '/tmp/my-project/app-backup.db'
SQL
/tmp/my-project/.sqlite-vec/bin/sqlite3 /tmp/my-project/restored.db ".restore '/tmp/my-project/app-backup.db'"
/tmp/my-project/.sqlite-vec/bin/sqlite3 /tmp/my-project/restored.db 'PRAGMA integrity_check; SELECT * FROM tasks;'
```

The examples are initial setup, not migrations or an idempotent ingestion API.
Choose fresh database/backup names; `.backup` and `.restore` can replace existing
destination data. For existing project data, review the intended destination first.

## Use vecsearch

The bundle ships `bin/vecsearch`. Keep engine indexes outside the installation.
Start with an empty data directory and a trusted local Git repository.

```sh
vec=/tmp/my-project/.sqlite-vec/bin/vecsearch
data=/tmp/my-project/search-data
"$vec" --data-dir "$data" ingest-code code /path/to/repo/src
"$vec" --data-dir "$data" identifier code main
"$vec" --data-dir "$data" mcp
```

MCP exposes read tools by default. Only use `mcp --allow-writes` with
trusted clients. CLI import and bulk commands write directly. Use separate
data directories for clients with different access rights.

Use `search --oneshot` for a one-off filtered vector lookup from a terminal
or script. It can save HNSW setup time when the reader serves one query.
For repeated searches, a persistent `vecsearch mcp` session can reuse its
HNSW cache across queries. Run `vecsearch search --help` for usage.

To find related papers within one category, save the KNN query and category
filter as `papers-category.json`. This example assumes a `papers` index with a
three-dimensional `embedding` field and a `keyword` field named `category`.
Replace the names and vector to match your index.

```json
{
  "knn": {
    "field": "embedding",
    "vector": [0.1, 0.2, 0.3],
    "k": 10,
    "filter": {"term": {"category": "cs.IR"}}
  }
}
```

```sh
"$vec" --data-dir "$data" search papers --oneshot < papers-category.json
```

The flag applies to a single dense KNN query on a local, non-tiered HNSW
index. When its metadata filter matches 4,097 through 8,192 rows, vecsearch
scores the eligible vectors exactly. The filter can use `term`, `terms`,
`range`, `exists`, `match_all`, or `bool` combinations of those clauses.
JSON output reports `_strategy.mode` as `exact_one_shot_reader` when the
optimization applies. Other queries use the existing search strategy.

To migrate, reindex committed files or export a scoped graph into a new
index. Existing SQLite corpus files and adapter configs cannot be opened
as engine indexes. Keep the old installation and data for rollback. See
`docs/code-search.md` and `docs/graph.md` in the bundle for examples.

The SQLite CLI uses vendor SQLite. The engine uses rusqlite's bundled SQLite.
The manifest records both versions. Never share connection handles between them.

## C consumers and rollback

`lib/libsqlite_vec0.a`, `src/sqlite-vec.c`, `src/sqlite3.c` and `include/` support
native consumers. Use `SQLITE_CORE` when compiling the C extension statically and
call `sqlite3_vec_init(db, 0, 0)` on each new connection. Compile with the profile's
native flags from the manifest when reproducing its enabled features. The static
archive contains sqlite-vec, not SQLite itself; link one matching SQLite runtime.

To update, build into a new directory, verify it and run your project checks before
switching executable/config paths. Keep the previous bundle for rollback. This
changes tools, not database contents. Data-format compatibility must be checked
before allowing a different version to write existing databases.
