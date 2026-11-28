set windows-shell := ["bash", "-uc"]

prefix := "dist"
python := if os() == "windows" { "python" } else { "python3" }
native := python + " scripts/build_native.py --prefix " + quote(prefix)
install_lib_dir := "/usr/local/lib"
install_include_dir := "/usr/local/include"
install_bin_dir := "/usr/local/bin"
suffix := if os() == "macos" { "dylib" } else if os() == "windows" { "dll" } else { "so" }

# List contributor commands.
default:
    @just --list

# Report native prerequisites.
doctor:
    {{ python }} scripts/bootstrap.py

# Build and verify the native extension and CLI in a fresh directory.
dev output:
    {{ python }} scripts/bootstrap.py dev --output {{ quote(output) }}

# Build the loadable extension, static library, and CLI.
all: loadable static cli

header:
    {{ native }} header

refresh-header:
    {{ native }} refresh-header

native-cflags:
    @{{ native }} native-cflags

loadable:
    {{ native }} loadable

static:
    {{ native }} static

cli:
    {{ native }} cli

amalgamation:
    {{ native }} amalgamation

hybrid:
    {{ native }} hybrid

rust-deps:
    {{ native }} rust-deps

test-unit:
    {{ native }} test-unit

test-loadable:
    {{ python }} scripts/build_native.py loadable
    uv run --managed-python --project tests pytest -vv -s -x . tests/test-*.py

test-loadable-snapshot-update:
    {{ python }} scripts/build_native.py loadable
    uv run --managed-python --project tests pytest -vv tests/test-loadable.py --snapshot-update

test-loadable-watch:
    watchexec --exts c,h,py --watch justfile --watch . --clear -- just test-loadable

test-hybrid:
    {{ python }} scripts/build_native.py hybrid
    uv run --managed-python --project tests pytest -vv -s -x tests/test-hybrid.py

test-packaging: header
    {{ python }} tests/packaging.py

test-rust-packaging:
    {{ python }} tests/rust-packaging.py -v

test-python-packaging:
    {{ python }} tests/python-packaging.py -v

test-minimum: header
    bash scripts/test-minimum.sh

test:
    sqlite3 :memory: '.read test.sql'

fuzz-build: header
    {{ python }} scripts/fuzz_build.py

fuzz-quick: fuzz-build
    bash scripts/run-fuzz.sh 30

fuzz-long: fuzz-build
    bash scripts/run-fuzz.sh 300

wasm: header
    {{ python }} scripts/build_wasm.py {{ quote(prefix) }}

format: header
    clang-format -i sqlite-vec.h sqlite-vec.c
    black tests/test-loadable.py

lint: header
    bash -c 'diff -u <(cat sqlite-vec.h sqlite-vec.c) <(clang-format sqlite-vec.h sqlite-vec.c)'

progress:
    deno run --allow-read=sqlite-vec.c scripts/progress.ts

evidence-of:
    @{{ python }} -c 'import random; print("EVIDENCE-OF: V%05d_%05d" % tuple(random.randrange(100000) for _ in range(2)))'

site-dev:
    npm --prefix site run dev

site-build:
    npm --prefix site run build

clean:
    rm -rf dist

install: header
    install -d {{ quote(install_lib_dir) }} {{ quote(install_include_dir) }}
    install -m 644 sqlite-vec.h {{ quote(install_include_dir) }}
    @if [ -f {{ quote(prefix + "/vec0." + suffix) }} ]; then install -m 644 {{ quote(prefix + "/vec0." + suffix) }} {{ quote(install_lib_dir) }}; fi
    @if [ -f {{ quote(prefix + "/libsqlite_vec0.a") }} ]; then install -m 644 {{ quote(prefix + "/libsqlite_vec0.a") }} {{ quote(install_lib_dir) }}; fi
    @if [ -f {{ quote(prefix + "/sqlite3") }} ]; then sudo install -m 755 {{ quote(prefix + "/sqlite3") }} {{ quote(install_bin_dir) }}; fi
    ldconfig

uninstall:
    rm -f {{ quote(install_lib_dir + "/vec0." + suffix) }} {{ quote(install_lib_dir + "/libsqlite_vec0.a") }} {{ quote(install_bin_dir + "/sqlite3") }} {{ quote(install_include_dir + "/sqlite-vec.h") }}
    ldconfig

publish-release:
    bash scripts/publish-release.sh
