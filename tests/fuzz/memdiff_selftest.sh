#!/usr/bin/env bash
# memdiff_selftest.sh -- proves tests/fuzz/run_memdiff.py can tell each
# verdict apart, so a green memory-diff sweep means something. Every verdict
# but leak-divergent on native legs comes from a real run here:
#   balanced.kry                       -> ok            (all legs, nothing alive)
#   memdiff_fixtures/leak_uniform.kry  -> leak-uniform (one raw block kept on every leg)
#   balanced.kry with the JIT stats stripped -> nostats
#   a program that does not type-check -> gen-broken
#   memdiff_fixtures/double_free.kry   -> overfree      (a real raw double free)
#   memdiff_fixtures/exit_nonzero.kry  -> exit-nonzero  (a uniform panic is not ok)
#   one leg's stdout changed / build broken by a knob -> stdout-divergent / build-failed
#   no compiler at KRYOS_BIN           -> harness-error
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PY="${PYTHON:-python}"
D="$ROOT/tests/fuzz"
K="$ROOT/compiler/target/release/kryos"; [ -x "$K" ] || K="$K.exe"
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
fail=0
expect() { # name expected-verdict env-assignment file [driver args...]
  local name="$1" want="$2" envset="$3" file="$4" got
  shift 4
  got=$(env $envset "$PY" "$D/run_memdiff.py" --file "$file" "$@" 2>&1 | sed -n 's/^verdict=\([a-z-]*\).*/\1/p' | tail -1)
  if [ "$got" = "$want" ]; then echo "  ok    $name -> $got"
  else echo "  FAIL  $name: want $want, got '${got:-<none>}'"; fail=$((fail+1)); fi
}
pass() { echo "  ok    $1"; }
flunk() { echo "  FAIL  $1"; fail=$((fail+1)); }
W4="--legs jit,cl,ll,wasm"
B="$D/memdiff_fixtures/balanced.kry"
printf 'fn main() {\n    let x: i64 = "no"\n}\n' > "$tmp/broken.kry"
expect balanced     ok           ""                               "$B"
expect leak         leak-uniform ""                               "$D/memdiff_fixtures/leak_uniform.kry"
expect no-stats     nostats      "MEMDIFF_TEST_STRIP_STATS=jit"   "$B"
expect gen-broken   gen-broken   ""                               "$tmp/broken.kry"
# A real raw double free (alloc + free_bytes twice): FREE_DIAG reports it and
# the raw live count goes negative on every native leg.
expect double-free  overfree     ""                               "$D/memdiff_fixtures/double_free.kry"
# v1.6 M8: a double free beside a same-size leak nets raw live to 0; the stats
# pass alone still reports it, and the driver calls it overfree.
expect df-masked    overfree     ""                               "$D/memdiff_fixtures/double_free_masked.kry"
if "$K" build "$D/memdiff_fixtures/double_free_masked.kry" -o "$tmp/dfm.exe" >/dev/null 2>&1 \
   && KRYOS_ALLOC_STATS=1 "$tmp/dfm.exe" 2>&1 | grep -q '^\[alloc-stats\] raw double-frees=1'; then
  pass "alloc-stats alone reports the masked raw double free"
else
  flunk "alloc-stats alone: no '[alloc-stats] raw double-frees=1' line"
fi
# v1.6 M1: every leg agrees and frees everything, but panics: never ok.
expect exit-nonzero exit-nonzero ""                               "$D/memdiff_fixtures/exit_nonzero.kry"
# v1.6 M4: the remaining verdicts from real runs (self-test knobs in the driver).
expect stdout-div   stdout-divergent "MEMDIFF_TEST_STDOUT=cl"     "$B"
expect build-failed build-failed "MEMDIFF_TEST_BREAK_BUILD=ll"    "$B"
# v1.6 M2: a missing compiler is a harness error, never "every program is broken".
expect harness      harness-error "KRYOS_BIN=$tmp/no-such-kryos"  "$B"
# v1.6 M3: a wasm-only run outside --gen wasm is a usage error (exit 2), not a KeyError.
"$PY" "$D/run_memdiff.py" --file "$B" --legs wasm >"$tmp/usage.txt" 2>&1
rc=$?
if [ $rc -eq 2 ] && grep -q "needs --gen wasm" "$tmp/usage.txt"; then pass "--legs wasm alone -> usage error"
else flunk "--legs wasm alone: rc=$rc $(tail -2 "$tmp/usage.txt" | tr '\n' ' ')"; fi
# The Wasm leg (owner ledger): a subset program agrees on 4 legs; a program
# outside the subset is a finding when the run claims the Wasm subset.
expect wasm-4legs   ok           ""                               "$ROOT/tests/wasm_ledger/nested_struct.kry" $W4
expect wasm-nostats nostats      "MEMDIFF_TEST_STRIP_STATS=wasm"  "$ROOT/tests/wasm_ledger/nested_struct.kry" $W4
expect wasm-subset  out-of-subset ""                              "$B" $W4 --gen wasm
# Releases suppressed on the Wasm leg only: it leaks where native does not.
expect wasm-leak    leak-divergent "KRYOS_WASM_LEDGER_SKIP_DROP=1" "$ROOT/tests/wasm_ledger/nested_struct.kry" $W4
# A generated Wasm-subset seed compiles on all four legs and agrees.
if "$PY" "$D/run_memdiff.py" --gen wasm --seeds 1 $W4 >"$tmp/gen.txt" 2>&1; then
  pass "wasm-gen seed 1 -> ok"
else
  flunk "wasm-gen seed 1: $(tail -3 "$tmp/gen.txt" | tr '\n' ' ')"
fi
# v1.6 M6/M7: hand-assembled modules with chosen ledger import shapes.
if node "$ROOT/tools/wasm-host/test_import_shapes.mjs" >"$tmp/shapes.txt" 2>&1; then
  pass "$(tail -1 "$tmp/shapes.txt")"
else
  flunk "import shapes: $(grep FAIL "$tmp/shapes.txt" | tr '\n' ' ')"
fi
# Classification edge cases no fixture can produce on demand (a Wasm build
# panic or timeout, a FREE_DIAG pass that crashed or timed out).
if "$PY" "$D/test_memdiff_classify.py" >"$tmp/cls.txt" 2>&1; then
  pass "$(tail -1 "$tmp/cls.txt")"
else
  flunk "classify: $(grep FAIL "$tmp/cls.txt" | tr '\n' ' ')"
fi
if [ $fail -eq 0 ]; then echo "memdiff-selftest: PASS -- 11 verdicts told apart, 4 legs"; exit 0; fi
echo "memdiff-selftest: FAIL ($fail)"; exit 1
