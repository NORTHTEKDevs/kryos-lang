#!/usr/bin/env bash
# Pin (finish item A20, round 6 follow-up): a write into an array held by a local tuple is in place.
# The A20 rebuild of a tuple for `h.1[i] = v` / `push(h.t.1, v)` copied the whole array three times per
# write (`let mut e = <copy of h.1>`, the dup of that copy, the copy of `e` into the rebuilt tuple), so N
# writes cost O(N^2): N=40000 took AOT 1.61s (pre-A20 0.05s), JIT 1.29s (0.30s). The copy belongs at the
# binding (value semantics), not at every write. Per mode (tests/mem/tuple_inplace_write.kry):
# (1) the output is the exact expected value on JIT, Cranelift AOT and LLVM AOT;
# (2) N=40000 finishes under the AOT ceiling;
# (3) 4x the writes costs under 8x the time (a quadratic cost is ~16x), on all three backends.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
K="$(cd "$(dirname "$K")" && pwd -W 2>/dev/null || pwd)/$(basename "$K")"
PROBE="tests/mem/tuple_inplace_write.kry"
AOT_CEIL_MS=400
N=40000
N_SMALL=20000
N_BIG=80000
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
fail=0
"$K" build "$PROBE" -o "$TMP/cl.exe" >"$TMP/b1.log" 2>&1 && [ -f "$TMP/cl.exe" ] || { echo "tuple-inplace: cranelift AOT build failed"; tail -5 "$TMP/b1.log"; exit 1; }
"$K" build --release "$PROBE" -o "$TMP/ll.exe" >"$TMP/b2.log" 2>&1 && [ -f "$TMP/ll.exe" ] || { echo "tuple-inplace: llvm AOT build failed"; tail -5 "$TMP/b2.log"; exit 1; }
now_ms() { echo $(( $(date +%s%N) / 1000000 )); }
# run_leg <leg> <mode> <n> -> prints "<ms> <output>"
run_leg() {
    local leg="$1" mode="$2" n="$3" t0 t1 out
    t0=$(now_ms)
    case "$leg" in
        JIT) out="$(PM="$mode" PN="$n" timeout 300 "$K" run "$PROBE" 2>&1)" ;;
        CL) out="$(PM="$mode" PN="$n" timeout 300 "$TMP/cl.exe" 2>&1)" ;;
        LL) out="$(PM="$mode" PN="$n" timeout 300 "$TMP/ll.exe" 2>&1)" ;;
    esac
    t1=$(now_ms)
    echo "$((t1 - t0)) $(printf '%s' "$out" | tr -d '\r' | tr '\n' ' ')"
}
want() { # mode n
    case "$1" in
        idx) echo "s=$(( $2 * ($2 - 1) / 2 )) h0=7" ;;
        structtuple) echo "len=$(( $2 + 1 )) e0=$(( $2 - 1 )) x=1" ;;
        copy) echo "t0=1 tl=3 h0=99 hl=4 a0=1 g0=1" ;;
        param) echo "t0=1 tl=2 h0=1" ;;
    esac
}
for mode in idx structtuple copy param; do
    for leg in JIT CL LL; do
        read -r ms out < <(run_leg $leg $mode $N)
        out="${out% }"; w="$(want $mode $N)"
        # a first run of a fresh .exe pays the antivirus scan: the ceiling is judged on the better of two runs
        if [ "$ms" -gt "$AOT_CEIL_MS" ]; then read -r ms2 _ < <(run_leg $leg $mode $N); [ "$ms2" -lt "$ms" ] && ms="$ms2"; fi
        if [ "$out" != "$w" ]; then echo "  FAIL: $mode $leg output '$out' (want '$w')"; fail=1; continue; fi
        if [ "$mode" != copy ] && [ "$mode" != param ] && [ "$leg" != JIT ] && [ "$ms" -gt "$AOT_CEIL_MS" ]; then
            echo "  FAIL: $mode $leg N=$N took ${ms}ms (AOT ceiling ${AOT_CEIL_MS}ms)"; fail=1; continue
        fi
        echo "  ok   $mode $leg N=$N ${ms}ms output '$out'"
    done
done
# Scaling: the best of two runs at N and at 4N (a JIT run includes ~250ms of compile, a constant).
best() { local leg="$1" mode="$2" n="$3" a b; read -r a _ < <(run_leg "$leg" "$mode" "$n"); read -r b _ < <(run_leg "$leg" "$mode" "$n"); [ "$a" -lt "$b" ] && echo "$a" || echo "$b"; }
for mode in idx structtuple; do
    for leg in JIT CL LL; do
        a=$(best $leg $mode $N_SMALL); b=$(best $leg $mode $N_BIG)
        a1=$(( a < 50 ? 50 : a ))
        if [ $(( b * 10 )) -lt $(( a1 * 80 )) ]; then echo "  ok   $mode $leg ${a}ms at $N_SMALL, ${b}ms at $N_BIG (4x work, ratio < 8)"
        else echo "  FAIL: $mode $leg ${a}ms at $N_SMALL, ${b}ms at $N_BIG (4x work, ratio >= 8: quadratic)"; fail=1; fi
    done
done
[ "$fail" -eq 0 ] && echo "tuple in-place write pin: ok"
exit "$fail"
