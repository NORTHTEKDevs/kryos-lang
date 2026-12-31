#!/usr/bin/env bash
# wasm_ledger_gate.sh -- the opt-in Wasm owner ledger counts what native frees.
#
# The Wasm backend frees nothing by contract (the JS host owns memory), so a
# memory differential needs a ledger: built and run with KRYOS_WASM_OWN_LEDGER=1,
# the module reports every retain / release / drop to the host, the host keeps
# a refcount per handle (cascading struct fields and array elements on the last
# release) and prints `[alloc-stats] <kind> allocs= frees= live=` plus
# `[alloc-stats] overfree=K` to stderr at exit.
#
# Per fixture tests/wasm_ledger/<n>.kry:
#   - stdout equals <n>.expect
#   - every `[alloc-stats] box|str|arr` line says live=0, and overfree=0
#   - all four report lines are present (a missing line is a failure)
# Plus:
#   - mutation: nested_struct built with KRYOS_WASM_LEDGER_SKIP_DROP=1 (no
#     release emitted) must report live > 0 -- proves the ledger can fail
#   - ledger off: the module imports no `kryos_own_*` function and prints no
#     ledger line
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 1
K="${KRYOS_BIN:-$ROOT/compiler/target/release/kryos.exe}"
[ -x "$K" ] || K="$ROOT/compiler/target/release/kryos"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
HOST="$ROOT/tools/wasm-host/run.mjs"

if ! command -v node >/dev/null 2>&1; then
    echo "wasm-ledger: FAIL (node not available)"
    exit 1
fi

W="$(mktemp -d)"
trap 'rm -rf "$W"' EXIT
fail=0; pass=0

check_report() { # $1 = stderr file; prints problems, returns 1 on any
    local e="$1" bad=0 kind
    for kind in box str arr; do
        if ! grep -q "^\[alloc-stats\] $kind allocs=[0-9]* frees=[0-9]* live=" "$e"; then
            echo "    missing [alloc-stats] $kind line"; bad=1
        elif ! grep -q "^\[alloc-stats\] $kind allocs=[0-9]* frees=[0-9]* live=0$" "$e"; then
            echo "    $(grep "^\[alloc-stats\] $kind " "$e")"; bad=1
        fi
    done
    if ! grep -q '^\[alloc-stats\] overfree=' "$e"; then
        echo "    missing [alloc-stats] overfree line"; bad=1
    elif ! grep -q '^\[alloc-stats\] overfree=0$' "$e"; then
        echo "    $(grep '^\[alloc-stats\] overfree=' "$e")"; bad=1
    fi
    # A retain / release of a heap handle the ledger never registered means
    # the ledger missed an allocation: its counts cannot be trusted.
    if ! grep -q '^\[alloc-stats\] untracked=0$' "$e"; then
        echo "    $(grep '^\[alloc-stats\] untracked=' "$e" || echo 'missing untracked line')"; bad=1
    fi
    return $bad
}

for f in "$ROOT"/tests/wasm_ledger/*.kry; do
    n="$(basename "$f" .kry)"
    if ! KRYOS_WASM_OWN_LEDGER=1 timeout 120 "$K" build --backend wasm "$f" -o "$W/$n.wasm" \
            >"$W/$n.build" 2>&1 </dev/null; then
        echo "FAIL $n: ledger build failed"; sed 's/^/    /' "$W/$n.build" | tail -5
        fail=$((fail + 1)); continue
    fi
    KRYOS_WASM_OWN_LEDGER=1 timeout 60 node "$HOST" "$W/$n.wasm" >"$W/$n.out" 2>"$W/$n.err" </dev/null
    rc=$?
    probs=""
    [ $rc -ne 0 ] && probs="rc=$rc"
    if ! diff -q "$W/$n.out" "$ROOT/tests/wasm_ledger/$n.expect" >/dev/null 2>&1; then
        probs="$probs stdout-differs"
    fi
    rep="$(check_report "$W/$n.err")" || probs="$probs ledger"
    if [ -n "$probs" ]; then
        echo "FAIL $n:$probs"; [ -n "$rep" ] && echo "$rep"
        fail=$((fail + 1))
    else
        pass=$((pass + 1))
    fi
done

# Mutation: without the release emission the nested-struct fixture must leak.
m="$ROOT/tests/wasm_ledger/nested_struct.kry"
if KRYOS_WASM_OWN_LEDGER=1 KRYOS_WASM_LEDGER_SKIP_DROP=1 timeout 120 "$K" build --backend wasm "$m" \
        -o "$W/mut.wasm" >"$W/mut.build" 2>&1 </dev/null; then
    KRYOS_WASM_OWN_LEDGER=1 timeout 60 node "$HOST" "$W/mut.wasm" >/dev/null 2>"$W/mut.err" </dev/null
    if grep -Eq '^\[alloc-stats\] (box|str|arr) allocs=[0-9]* frees=[0-9]* live=[1-9]' "$W/mut.err"; then
        pass=$((pass + 1))
    else
        echo "FAIL mutation: SKIP_DROP build still reports live=0 (the ledger cannot fail)"
        fail=$((fail + 1))
    fi
else
    echo "FAIL mutation: SKIP_DROP build failed"; fail=$((fail + 1))
fi

# Ledger off: no new import, no report.
if timeout 120 "$K" build --backend wasm "$m" -o "$W/off.wasm" >/dev/null 2>&1 </dev/null; then
    if grep -aq 'kryos_own_' "$W/off.wasm"; then
        echo "FAIL ledger-off: module imports kryos_own_*"; fail=$((fail + 1))
    elif timeout 60 node "$HOST" "$W/off.wasm" 2>&1 </dev/null | grep -q 'alloc-stats'; then
        echo "FAIL ledger-off: host printed a ledger report"; fail=$((fail + 1))
    else
        pass=$((pass + 1))
    fi
else
    echo "FAIL ledger-off: build failed"; fail=$((fail + 1))
fi

if [ $fail -ne 0 ]; then
    echo "wasm-ledger: FAIL -- $fail failed, $pass passed"
    exit 1
fi
echo "wasm-ledger: PASS -- $pass checks"
exit 0
