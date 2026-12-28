#!/bin/sh
# Fails when a Rust file is longer than the limit (300 lines by default). Clippy limits the
# length of functions, not of files; a file past this does more than one job.
set -eu

limit="${1:-300}"
status=0
for file in $(git ls-files '*.rs'); do
  lines=$(wc -l < "$file" | tr -d ' ')
  if [ "$lines" -gt "$limit" ]; then
    echo "$file: $lines lines, the limit is $limit; split it by job" >&2
    status=1
  fi
done
exit "$status"
