#!/usr/bin/env bash
# smt_verify_gate.sh - `kryos check --verify` end to end on examples/contracts.
#
# Rows:
#   erase    plain `kryos check` accepts every example and never needs z3
#   verdict  --verify-json reports the expected status per contract (needs z3)
#   exit     a refuted contract exits 1, an all-proved file exits 0 (needs z3)
#   no-z3    with no solver, --verify warns W0560 and exits 0
# Without z3 (KRYOS_Z3 unset and none on PATH) the solver rows print SKIP: z3.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
K="${KRYOS:-$ROOT/compiler/target/release/kryos.exe}"
[ -x "$K" ] || K="$ROOT/compiler/target/release/kryos"
[ -x "$K" ] || K="kryos"
EX="$ROOT/examples/contracts"
PY="$(command -v python3 || command -v python)"

T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
export KRYOS_CACHE_DIR="$T/cache"

PASS=0; FAIL=0
pass() { PASS=$((PASS + 1)); echo "PASS: $1"; }
bad() { FAIL=$((FAIL + 1)); echo "FAIL: $1"; }

for f in abs_max sum_loop refuted; do
  if timeout 120 "$K" check "$EX/$f.kry" >"$T/out" 2>&1; then
    pass "erase: check $f.kry"
  else
    bad "erase: check $f.kry: $(tail -3 "$T/out")"
  fi
done

Z3="${KRYOS_Z3:-}"
[ -n "$Z3" ] || Z3="$(command -v z3 || true)"

check_rows() {
  "$PY" "$ROOT/tests/smt_verify_rows.py" "$T/$1.json" "$2"
}

if [ -z "$Z3" ]; then
  echo "SKIP: z3 (set KRYOS_Z3 or put z3 on PATH for the verdict and exit rows)"
else
  export KRYOS_Z3="$Z3"
  for spec in "abs_max:0:proved=4" "sum_loop:0:proved=18" "refuted:1:refuted=1,unknown=1"; do
    f="${spec%%:*}"; rest="${spec#*:}"; want_rc="${rest%%:*}"; counts="${rest#*:}"
    timeout 300 "$K" check --verify-json "$EX/$f.kry" >"$T/$f.json" 2>"$T/$f.err"
    rc=$?
    if [ "$rc" = "$want_rc" ]; then pass "exit: $f.kry rc=$rc"; else bad "exit: $f.kry rc=$rc want $want_rc: $(tail -3 "$T/$f.err")"; fi
    if msg="$(check_rows "$f" "$counts" 2>&1)"; then pass "verdict: $f.kry $counts"; else bad "verdict: $f.kry: $msg"; fi
  done
  timeout 300 "$K" check --verify "$EX/refuted.kry" >"$T/h.out" 2>&1
  if grep -q 'error\[E0560\]' "$T/h.out" && grep -q 'counterexample: x = ' "$T/h.out" \
    && grep -q 'warning\[W0560\]' "$T/h.out"; then
    pass "human: E0560 with counterexample, W0560 for the unknown"
  else
    bad "human: $(head -8 "$T/h.out")"
  fi
fi

KRYOS_Z3="$T/no-such-z3.exe" timeout 120 "$K" check --verify "$EX/abs_max.kry" >"$T/n.out" 2>&1
rc=$?
if [ "$rc" = 0 ] && grep -q 'warning\[W0560\]' "$T/n.out"; then
  pass "no-z3: W0560, exit 0"
else
  bad "no-z3: rc=$rc $(head -4 "$T/n.out")"
fi

echo "smt-verify-gate: $PASS passed, $FAIL failed"
if [ "$FAIL" -eq 0 ]; then echo "smt-verify-gate: PASS"; exit 0; fi
echo "smt-verify-gate: FAIL"; exit 1
