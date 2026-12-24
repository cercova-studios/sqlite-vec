# Verified immutable flat retrieval

Use verified immutable flat retrieval for exact nearest neighbors from an
explicitly approved snapshot. The caller provides the expected generation.
Unavailable, invalid or superseded generations produce an error.

Build the opt-in `vecsearch` binary on macOS arm64. The native exact-flat route
is compiled only for that target. Other hosts refuse these commands.

```sh
cargo build --locked --release --manifest-path engine/Cargo.toml \
  -p vecsearch-server --features immutable-flat
```

## Paths and trust

The host provisions an existing image directory and a separate directory for
the authority database. Give the trusted publisher write control of both paths.
Grant the reader read access only. Published files use mode `0644`, narrowed by
the publisher's umask. For example, umask `027` limits reads to the owner and
group. Restrict access further through the two directories. Keep the authority and callers' generation
expectations outside the image restore domain. Use a local filesystem that
supports atomic rename, hard links and directory sync.

A generation has seven required fields.

| Field | Meaning |
|---|---|
| `scope` | Dataset identifier reserved by the publisher |
| `serial` | Positive integer that advances at every publication |
| `cutoff` | Nonnegative ordered value, such as a day or an epoch timestamp |
| `source_sha256` | Digest of the independently verified source inventory |
| `model` | Immutable vector encoding or model identifier |
| `dimension` | Float32 vector width from 1 to 4,096 |
| `rows_sha256` | Digest of the complete, ordered eligible row set |

The operator verifies source coverage before approving the generation. The
reader receives the expected generation through a trusted channel. This API
detects divergence from that expectation. Restoring both the authority and
the caller's expectation can reauthorize an older image.

Use `vecsearch_core::immutable_flat::canonical_rows_sha256` to compute the
digest from independently verified canonical rows. The wire algorithm is
SHA-256 over a little-endian unsigned 32-bit dimension, then each ordered
row's little-endian signed 64-bit row ID and packed little-endian float32
coordinates. The source inventory format is application-defined.

## Publish and search

Run publication as the trusted operator. `publication.json` contains
`generation`, `rows`, optional `previous` and optional `reuse`. Each row has
`rowid` and `vector`. Supply all eligible rows in strictly increasing signed
row-ID order. Coordinates must be finite. On the first publication, omit
`previous`. Later publications supply the exact prior generation. Set
`reuse: true` for an unchanged prefix with the same model and dimension. A
revision or removal requires a full rebuild with `reuse: false`.

```sh
vecsearch immutable_publish /srv/authority/catalog.db /srv/vector-images - < publication.json
vecsearch immutable_search /srv/authority/catalog.db /srv/vector-images - < query.json
```

`query.json` contains `generation`, `vector`, optional `k` and optional `rowids`.
`k` defaults to 5 and supports 1 to 4,096. Omit the row-ID mask to search all
rows. An empty mask returns no hits. Results contain the accepted generation
and ordered hits with `rowid`, `distance` and `exact_rank`. Ties use ascending
signed row IDs. Both commands print JSON. Exit codes 0, 1 and 2 indicate success,
verification or storage failure, and invalid arguments respectively. Error
codes include `generation_refused` and `generation_unavailable`.

Images are limited to 64 MiB. Publication JSON is limited to 64 MiB, search
JSON to 2 MiB on CLI, and masks to 100,000 IDs. Vectors usually take more space
as JSON text than as float32, so large publications can reach the JSON limit
first. The Rust `Store::publish` API has no JSON limit. Image validation copies the
image and scans its canonical rows on each query. Pin the native build and
SQLite source. Changing either requires a verified full rebuild with a new
serial.

If publication stops before authority advances, an old generation remains
readable when requested explicitly. Retry with the expected prior generation.
If the commit already advanced authority, verify the new generation through
a read. The application owns retention and cleanup of unreferenced files.
The publication test covers process interruption on a local filesystem.

## MCP

```sh
vecsearch mcp --immutable-flat /srv/authority/catalog.db /srv/vector-images
```

This mode lists only `immutable_search`. Its arguments match `query.json`.
The host selects paths at startup. Calls cannot supply paths, SQL or writes.
The server admits one active immutable read. Retry busy requests. MCP errors
return a structured error and no hits. Use JSON clients that preserve signed
64-bit integers.
