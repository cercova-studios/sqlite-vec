#!/usr/bin/env bash
set -eu

duration=$1
status=0
for target in tests/fuzz/targets/*; do
  [ -f "$target" ] && [ -x "$target" ] || continue
  name=${target##*/}
  name=${name%.exe}
  corpus="tests/fuzz/corpus/$name"
  mkdir -p "$corpus"
  dict="tests/fuzz/${name//_/-}.dict"
  args=()
  if [ -f "$dict" ]; then
    args+=("-dict=$dict")
  fi
  echo "=== Fuzzing $name ($duration seconds) ==="
  "$target" ${args[@]+"${args[@]}"} "-max_total_time=$duration" "$corpus" || status=1
done
exit "$status"
