# `sqlite-vec` statically compiled into WASM builds

You can compile your own version of SQLite's WASM build with `sqlite-vec`
builtin. Dynamically loading SQLite extensions is not supported in the official
WASM build yet, but you can statically compile extensions in. It's not well
documented, but the `sqlite3_wasm_extra_init` option in the SQLite `ext/wasm`
Makefile allows you to inject code at initialization time. With Emscripten
3.1.57, curl and the SQLite vendor files available, run `just wasm` from the
repository root. This matches the release toolchain for SQLite 3.45.3.
The build writes `sqlite3.mjs` and `sqlite3.wasm` to `dist/.wasm/`.

The `wasm.c` file here demonstrates auto-loading the `sqlite-vec` entrypoints at
startup.
