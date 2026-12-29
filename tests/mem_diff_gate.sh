#!/usr/bin/env bash
# mem_diff_gate.sh -- bounded memory differential gate (v1.5 P2).
#
# 1. tests/fuzz/memdiff_selftest.sh: the driver tells every verdict apart
#    (ok, leak-uniform, leak-divergent, nostats, overfree, gen-broken,
#    out-of-subset), so a green sweep below means something.
# 2. tests/wasm_ledger_gate.sh: the Wasm owner ledger balances on its
#    fixtures and can fail (SKIP_DROP mutation).
# 3. run_memdiff.py over fuzz 1-25, grammar 1-25 and wasm 1-25 on all four
#    legs (JIT, Cranelift AOT, LLVM AOT, Wasm ledger): every case must be
#    `ok` -- same stdout and exit code, nothing alive at exit, no over-free.
#    For fuzz / grammar the Wasm leg drops out of a case outside the Wasm
#    subset; for --gen wasm a Wasm build refusal is itself a failure.
# Override the range with MEM_DIFF_SEEDS (e.g. 1-100). Serial by design.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
PY="${PYTHON:-python}"
SEEDS="${MEM_DIFF_SEEDS:-1-25}"
fail=0
step() { # name command...
  local name="$1" out
  shift
  if out=$("$@" 2>&1); then
    echo "  ok    $name: $(printf '%s\n' "$out" | tail -1)"
  else
    echo "  FAIL  $name:"; printf '%s\n' "$out" | tail -15 | sed 's/^/        /'
    fail=$((fail+1))
  fi
}
step selftest   bash tests/fuzz/memdiff_selftest.sh
step wasm-ledger bash tests/wasm_ledger_gate.sh
for g in fuzz grammar wasm; do
  step "sweep $g $SEEDS" "$PY" tests/fuzz/run_memdiff.py --gen "$g" --seeds "$SEEDS" --legs jit,cl,ll,wasm
done
if [ $fail -eq 0 ]; then echo "mem-diff-gate: PASS"; exit 0; fi
echo "mem-diff-gate: FAIL ($fail)"; exit 1
