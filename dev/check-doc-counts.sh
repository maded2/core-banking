#!/usr/bin/env bash
# R13: fail when doc headline counts drift from the code.
# Counts are computed from the tree; if a test/table/trigger is added or
# removed, update README.md, SALES.md and CHECKPOINT.md in the same commit.
set -euo pipefail
cd "$(dirname "$0")/.."

INT_TESTS=$(grep -rh '#\[\s*\(tokio::\)\?test' backend/tests/*.rs | wc -l | tr -d ' ')
UNIT_TESTS=$(grep -rh '#\[test\]' backend/src | wc -l | tr -d ' ')
TOTAL=$((INT_TESTS + UNIT_TESTS))
SUITES=$(ls backend/tests/*.rs | wc -l | tr -d ' ')
TABLES=$(grep -hc 'CREATE TABLE IF NOT EXISTS' backend/migrations/*.sql | awk '{s+=$1} END {print s}')
# Count distinct tables that have append-only triggers (S12: was triggers/2, fragile).
TRIGGER_TABLES=$(grep 'CREATE TRIGGER' backend/migrations/0001_initial_schema.sql | sed 's/CREATE TRIGGER \([a-z_]*\)_no_.*/\1/' | sort -u | wc -l | tr -d ' ')

fail=0
check() { # file, pattern, expected
  if ! grep -q "$3" "$1" 2>/dev/null; then
    echo "doc drift: $1 does not contain '$3' (expected count $2)" >&2
    fail=1
  fi
}
check README.md "$TOTAL tests" "$TOTAL"
check README.md "$SUITES suites" "$SUITES"
check README.md "$TABLES tables" "$TABLES"
check README.md "$TRIGGER_TABLES tables" "$TRIGGER_TABLES"
check SALES.md "$TOTAL" "$TOTAL"
check SALES.md "$SUITES" "$SUITES"
check SALES.md "$TABLES tables" "$TABLES"
check CHECKPOINT.md "$TOTAL tests" "$TOTAL"
exit "$fail"
