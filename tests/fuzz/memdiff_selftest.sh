#!/usr/bin/env bash
# memdiff_selftest.sh -- proves tests/fuzz/run_memdiff.py can tell each
# verdict apart, so a green memory-diff sweep means something:
#   balanced.kry                       -> ok            (all legs, nothing alive)
#   known_failures/v15_kept_closure_leak.kry -> leak-uniform (one arc kept on every leg)
#   balanced.kry with the JIT stats stripped -> nostats
#   a program that does not type-check -> gen-broken
#   memdiff_fixtures/double_free.kry   -> overfree      (a real raw double free)
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PY="${PYTHON:-python}"
D="$ROOT/tests/fuzz"
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
fail=0
expect() { # name expected-verdict env-assignment file [driver args...]
  local name="$1" want="$2" envset="$3" file="$4" got
  shift 4
  got=$(env $envset "$PY" "$D/run_memdiff.py" --file "$file" "$@" 2>&1 | sed -n 's/^verdict=\([a-z-]*\).*/\1/p' | tail -1)
  if [ "$got" = "$want" ]; then echo "  ok    $name -> $got"
  else echo "  FAIL  $name: want $want, got '${got:-<none>}'"; fail=$((fail+1)); fi
}
W4="--legs jit,cl,ll,wasm"
printf 'fn main() {\n    let x: i64 = "no"\n}\n' > "$tmp/broken.kry"
expect balanced     ok           ""                               "$D/memdiff_fixtures/balanced.kry"
expect kept-closure leak-uniform ""                               "$ROOT/tests/known_failures/v15_kept_closure_leak.kry"
expect no-stats     nostats      "MEMDIFF_TEST_STRIP_STATS=jit"   "$D/memdiff_fixtures/balanced.kry"
expect gen-broken   gen-broken   ""                               "$tmp/broken.kry"
# A real raw double free (alloc + free_bytes twice): FREE_DIAG reports it and
# the raw live count goes negative on every native leg.
expect double-free  overfree     ""                               "$D/memdiff_fixtures/double_free.kry"
# The Wasm leg (owner ledger): a subset program agrees on 4 legs; a program
# outside the subset is a finding when the run claims the Wasm subset.
expect wasm-4legs   ok           ""                               "$ROOT/tests/wasm_ledger/nested_struct.kry" $W4
expect wasm-nostats nostats      "MEMDIFF_TEST_STRIP_STATS=wasm"  "$ROOT/tests/wasm_ledger/nested_struct.kry" $W4
expect wasm-subset  out-of-subset ""                              "$D/memdiff_fixtures/balanced.kry" $W4 --gen wasm
# Releases suppressed on the Wasm leg only: it leaks where native does not.
expect wasm-leak    leak-divergent "KRYOS_WASM_LEDGER_SKIP_DROP=1" "$ROOT/tests/wasm_ledger/nested_struct.kry" $W4
# A generated Wasm-subset seed compiles on all four legs and agrees.
if "$PY" "$D/run_memdiff.py" --gen wasm --seeds 1 $W4 >"$tmp/gen.txt" 2>&1; then
  echo "  ok    wasm-gen seed 1 -> ok"
else
  echo "  FAIL  wasm-gen seed 1: $(tail -3 "$tmp/gen.txt" | tr '\n' ' ')"; fail=$((fail+1))
fi
# Classification edge cases no fixture can produce on demand (a Wasm build
# panic or timeout, a FREE_DIAG pass that crashed or timed out).
if "$PY" "$D/test_memdiff_classify.py" >"$tmp/cls.txt" 2>&1; then
  echo "  ok    $(tail -1 "$tmp/cls.txt")"
else
  echo "  FAIL  classify: $(grep FAIL "$tmp/cls.txt" | tr '\n' ' ')"; fail=$((fail+1))
fi
if [ $fail -eq 0 ]; then echo "memdiff-selftest: PASS -- 8 verdicts told apart, 4 legs"; exit 0; fi
echo "memdiff-selftest: FAIL ($fail)"; exit 1
