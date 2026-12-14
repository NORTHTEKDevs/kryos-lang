#!/usr/bin/env bash
# Pin (finish item A20, round 6 follow-up): the value-copy rule costs O(1) code per site.
# The A20 copies are calls to synthesized `__kryos_vcopy_<T>` / `__kryos_pcopy_<T>` helpers, which the
# codegen treated as user functions that can throw: every call got an exception check whose early
# return drops EVERY named local of the function. K sites x ~10 calls x ~8K locals made the compile
# grow ~cubically (JIT 437MB at K=20, 6GB+ at K=100) and the Cranelift verifier rejected the K=50
# program ("uses value .. from non-dominating inst"). Per program (50 fixed sites, 100 generated):
# (1) acc is the value-semantics answer on JIT and AOT (t.0.x stays 1: sum 0..K-1 + K);
# (2) no codegen error is printed on either backend;
# (3) compile + run peak working set stays under the ceiling at K=100 (~3x the pre-fix flat 35MB).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
K="$(cd "$(dirname "$K")" && pwd -W 2>/dev/null || pwd)/$(basename "$K")"
PY="$(command -v python3 || command -v python)"
CEIL_MB=100
SAFETY_MB=2500
TMP="$(mktemp -d)"; TMP="$(cygpath -m "$TMP" 2>/dev/null || echo "$TMP")"; trap 'rm -rf "$TMP"' EXIT
fail=0
gen() { # K file
    {
        printf 'struct Pt { x: i64, y: i64 }\nstruct W { p: Pt, a: [i64] }\n@capabilities(process)\nfn main() {\n    let t = (Pt { x: 1, y: 2 }, [1, 2])\n    let mut acc = 0\n'
        for ((i = 0; i < $1; i++)); do
            printf '    let mut u%d = t\n    u%d.0.x = %d\n    u%d.1[0] = %d\n    let w%d = W { p: u%d.0, a: u%d.1 }\n    acc = acc + w%d.p.x + t.0.x\n' "$i" "$i" "$i" "$i" "$i" "$i" "$i" "$i" "$i"
        done
        printf '    println("acc={acc}")\n}\n'
    } >"$2"
}
# peak <outfile> cmd... : run, record peak working set (self + children) in MB to $TMP/peak, stdout+stderr to outfile.
# A runaway compile is killed at SAFETY_MB (only the PID started here and its children).
peak() {
    local out="$1"; shift
    "$PY" - "$out" "$SAFETY_MB" "$TMP/peak" "$@" <<'PYEOF'
import subprocess, sys, time, psutil
out, safety, pk, *cmd = sys.argv[1:]
f = open(out, "wb")
p = subprocess.Popen(cmd, stdout=f, stderr=subprocess.STDOUT)
mx = 0; killed = False; t0 = time.time()
while p.poll() is None:
    try:
        pr = psutil.Process(p.pid)
        procs = [pr] + pr.children(recursive=True)
        cur = 0
        for q in procs:
            try: cur = max(cur, q.memory_info().peak_wset)
            except Exception: pass
        mx = max(mx, cur)
        if mx / 1048576 > float(safety) or time.time() - t0 > 240:
            for q in procs:
                try: q.kill()
                except Exception: pass
            killed = True
    except Exception: pass
    time.sleep(0.01)
f.close()
open(pk, "w").write("%d %s" % (mx // 1048576, "killed" if killed else "ok"))
PYEOF
    cat "$TMP/peak"
}
check() { # label outfile want_acc peak_mb status [ceiling]
    local label="$1" out="$2" want="$3" mb="$4" st="$5" ceil="${6:-}"
    local acc; acc="$(tr -d '\r' <"$out" | sed -n 's/^acc=\([0-9-]*\)$/\1/p' | head -1)"
    if grep -q "codegen\|Verifier\|error" "$out"; then echo "  FAIL: $label printed a compile error: $(grep -m1 'codegen\|Verifier\|error' "$out" | cut -c1-120)"; fail=1
    elif [ "$acc" != "$want" ]; then echo "  FAIL: $label acc='$acc' (want $want), peak ${mb}MB ($st)"; fail=1
    elif [ -n "$ceil" ] && { [ "$st" != ok ] || [ "$mb" -gt "$ceil" ]; }; then echo "  FAIL: $label peak ${mb}MB ($st), ceiling ${ceil}MB"; fail=1
    else echo "  ok   $label acc=$acc${ceil:+ peak ${mb}MB (ceiling ${ceil}MB)}"; fi
}

leg() { # label kind program want [ceiling]   kind: run | build | release (LLVM AOT)
    local label="$1" kind="$2" prog="$3" want="$4" ceil="${5:-}" mb st
    rm -f "$TMP/leg.exe"
    case "$kind" in
        run) read -r mb st < <(peak "$TMP/leg.txt" "$K" run "$prog") ;;
        build) read -r mb st < <(peak "$TMP/leg.txt" "$K" build "$prog" -o "$TMP/leg.exe") ;;
        release) read -r mb st < <(peak "$TMP/leg.txt" "$K" build --release "$prog" -o "$TMP/leg.exe") ;;
    esac
    if [ "$kind" != run ]; then
        if [ -f "$TMP/leg.exe" ]; then timeout 60 "$TMP/leg.exe" >>"$TMP/leg.txt" 2>&1; else echo "no executable produced" >>"$TMP/leg.txt"; fi
    fi
    check "$label" "$TMP/leg.txt" "$want" "$mb" "$st" "$ceil"
}

# (1)+(2): the fixed 50-site probe on the JIT, the Cranelift AOT and the LLVM AOT.
P50="tests/mem/value_copy_scale.kry"
leg "K=50 JIT" run "$P50" 1275
leg "K=50 AOT (cranelift)" build "$P50" 1275
leg "K=50 AOT (llvm)" release "$P50" 1275

# (3): K=100 generated, compile + run peak memory.
gen 100 "$TMP/s100.kry"
leg "K=100 JIT" run "$TMP/s100.kry" 5050 "$CEIL_MB"
leg "K=100 AOT (cranelift)" build "$TMP/s100.kry" 5050 "$CEIL_MB"
leg "K=100 AOT (llvm)" release "$TMP/s100.kry" 5050 "$CEIL_MB"
[ "$fail" -eq 0 ] && echo "value copy scale pin: ok"
exit "$fail"
