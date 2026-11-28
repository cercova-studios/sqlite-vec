#!/usr/bin/env bash
set -euo pipefail

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
curl -fLSs -o "$work/sqlite.zip" https://www.sqlite.org/2020/sqlite-amalgamation-3310100.zip
unzip -q "$work/sqlite.zip" -d "$work"
sqlite="$work/sqlite-amalgamation-3310100"
libs=(-lm)
if [ "$(uname -s)" = Linux ]; then
  libs+=(-ldl -lpthread)
fi
for threadsafe in 1 0; do
  "${CC:-cc}" -DSQLITE_CORE -DSQLITE_ENABLE_JSON1 -DSQLITE_THREADSAFE="$threadsafe" \
    -I"$sqlite" -I. tests/minimum/demo.c "$sqlite/sqlite3.c" sqlite-vec.c \
    "${libs[@]}" -o "$work/minimum"
  "$work/minimum"
done
