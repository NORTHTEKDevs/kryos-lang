#!/usr/bin/env bash
# memdiff_selftest.sh -- proves tests/fuzz/run_memdiff.py can tell each
# verdict apart, so a green memory-diff sweep means something:
#   balanced.kry                       -> ok            (all legs, nothing alive)
#   known_failures/v15_kept_closure_leak.kry -> leak-uniform (one arc kept on every leg)
#   balanced.kry with the JIT stats stripped -> nostats
#   a program that does not type-check -> gen-broken
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PY="${PYTHON:-python}"
D="$ROOT/tests/fuzz"
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
fail=0
expect() { # name expected-verdict [env assignment] -- file
  local name="$1" want="$2" envset="$3" file="$4" got
  got=$(env $envset "$PY" "$D/run_memdiff.py" --file "$file" 2>&1 | sed -n 's/^verdict=\([a-z-]*\).*/\1/p' | tail -1)
  if [ "$got" = "$want" ]; then echo "  ok    $name -> $got"
  else echo "  FAIL  $name: want $want, got '${got:-<none>}'"; fail=$((fail+1)); fi
}
printf 'fn main() {\n    let x: i64 = "no"\n}\n' > "$tmp/broken.kry"
expect balanced     ok           ""                               "$D/memdiff_fixtures/balanced.kry"
expect kept-closure leak-uniform ""                               "$ROOT/tests/known_failures/v15_kept_closure_leak.kry"
expect no-stats     nostats      "MEMDIFF_TEST_STRIP_STATS=jit"   "$D/memdiff_fixtures/balanced.kry"
expect gen-broken   gen-broken   ""                               "$tmp/broken.kry"
if [ $fail -eq 0 ]; then echo "memdiff-selftest: PASS -- 4 verdicts told apart"; exit 0; fi
echo "memdiff-selftest: FAIL ($fail)"; exit 1
