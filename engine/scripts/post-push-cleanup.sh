#!/usr/bin/env sh
# Safe post-push artifact cleanup (AXI dry-run by default; pass --execute to remove).
# Respects sqlite-vec experiment-hygiene rules:
# - Never touches vendor/, ~/.cargo caches, tracked files, or uncommitted work.
# - Refuses to remove build directories while cargo/just/pytest processes are active.
set -eu

EXECUTE=0
for arg in "$@"; do
  case "$arg" in
    --execute) EXECUTE=1 ;;
    --dry-run) EXECUTE=0 ;;
    -h|--help)
      echo "usage: engine/scripts/post-push-cleanup.sh [--dry-run|--execute]"
      exit 0
      ;;
    *)
      echo "error: unknown flag '$arg' (use --dry-run or --execute)" >&2
      exit 2
      ;;
  esac
done

# Guard: do not wipe build dirs if another agent (e.g. Codex) is running a build or test.
if pgrep -f '(cargo (test|build|check)|just([[:space:]]|$)|scripts/build_(native|wasm).py|pytest)' >/dev/null 2>&1; then
  echo "status: skipped cleanup because an active cargo/just/pytest process is running"
  exit 0
fi

# Explicit allowlist of disposable local build outputs ONLY (never globs, never vendor/).
CANDIDATES="
engine/target/debug/incremental
engine/target/debug/deps
engine/.vecsearch-data
"

FOUND=0
for path in $CANDIDATES; do
  if [ -e "$path" ]; then
    FOUND=1
    SIZE=$(du -sh "$path" 2>/dev/null | awk '{print $1}')
    if [ "$EXECUTE" -eq 1 ]; then
      rm -rf "$path"
      echo "removed: $path ($SIZE)"
    else
      echo "would_remove: $path ($SIZE)"
    fi
  fi
done

if [ "$FOUND" -eq 0 ]; then
  echo "status: 0 disposable build artifacts found"
  exit 0
fi

if [ "$EXECUTE" -eq 0 ]; then
  echo "next[1]:"
  echo "  Re-run with --execute to remove listed build artifacts"
fi
