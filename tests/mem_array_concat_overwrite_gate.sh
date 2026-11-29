#!/usr/bin/env bash
# mem_array_concat_overwrite_gate.sh -- `xs = xs + ys` hands the old array's
# elements to the new array (MIR moves `+` operands), so the overwrite release
# of the old array must not free them (lower.rs released_array_moved_into_concat).
# Master printed freed strings for [str]; A10 made [Struct] do the same.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
KRYOS="${KRYOS_BIN:-$ROOT/compiler/target/release/kryos}"
[ -x "$KRYOS" ] || KRYOS="$ROOT/compiler/target/release/kryos.exe"
SRC=tests/mem/array_concat_overwrite.kry
WANT="item-0;item-1;m;box-0;box-1;box-0;box-0;"
TMP="$(mktemp -d)"; trap 'rm -rf -- "${TMP:?}"' EXIT
fail=0
out="$(timeout 120 "$KRYOS" run "$SRC" 2>&1)"
[ "$out" = "$WANT" ] && echo "  ok   JIT" || { echo "  FAIL JIT: [$out]"; fail=1; }
if timeout 300 "$KRYOS" build --release "$SRC" -o "$TMP/a.exe" >/dev/null 2>&1; then
  out="$(timeout 120 "$TMP/a.exe" 2>&1)"
  [ "$out" = "$WANT" ] && echo "  ok   AOT" || { echo "  FAIL AOT: [$out]"; fail=1; }
else echo "  FAIL AOT build"; fail=1; fi
[ $fail -eq 0 ] && echo "mem-array-concat-overwrite: PASS" || { echo "mem-array-concat-overwrite: FAIL"; exit 1; }
