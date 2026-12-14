#!/usr/bin/env bash
# Pin (finish item A20, round 6): the value copies and destructures of the A20 family leak nothing.
# The round-5 lowering leaked every `u.0.x = 5; let (s6, n) = u` (JIT 338MB at 1M) because the
# hand-written `u = (e, u.1); let (s, n) = u` already leaked on master: the destructure's temp alias
# made `u` look unowned, so every release of `u` was stripped. Per mode (tests/mem/value_copy_leak.kry):
# (1) KRYOS_ALLOC_STATS live box count is the same at 1000 and 2000 iterations, JIT and AOT;
# (2) peak working set at 300k iterations stays under the ceiling, JIT and AOT (Windows only).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
PROBE="tests/mem/value_copy_leak.kry"
MODES="destructure rebuild param bindings deep arrays bump tpush tpop tset tdeep tstr tpts tcopy"
# Per-iteration acc of the tuple-projection modes, which must also free everything (live=0) and compute
# the value-semantics answer (tcopy: a copy taken before the write is unaffected).
EXACT="tpush:23 tpop:42 tset:10 tdeep:293 tstr:3 tpts:254 tcopy:121"
ITERS=300000
CEIL_MB=24
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
AOT="$TMP/value_copy_leak.exe"
"$K" build --release "$PROBE" -o "$AOT" >"$TMP/b.log" 2>&1 && [ -f "$AOT" ] || { echo "value-copy-leak: AOT build failed"; tail -5 "$TMP/b.log"; exit 1; }
fail=0
live() { # leg mode iters -> live box count, or "rc<N>" when the probe did not finish cleanly
    local out rc
    if [ "$1" = JIT ]; then
        out="$(LEAK_MODE="$2" LEAK_ITERS="$3" KRYOS_ALLOC_STATS=1 timeout 300 "$K" run "$PROBE" 2>&1)"; rc=$?
    else
        out="$(LEAK_MODE="$2" LEAK_ITERS="$3" KRYOS_ALLOC_STATS=1 timeout 300 "$AOT" 2>&1)"; rc=$?
    fi
    if [ "$rc" -ne 0 ] || ! printf '%s' "$out" | grep -q '^acc='; then echo "rc$rc"; return; fi
    printf '%s\n' "$out" | tr -d '\r' | sed -n 's/.*box allocs=.* live=\([0-9-]*\).*/\1/p'
}
for mode in $MODES; do
    for leg in JIT AOT; do
        a="$(live $leg $mode 1000)"; b="$(live $leg $mode 2000)"
        if [ -n "$a" ] && [ "$a" = "$b" ] && [ "${a#rc}" = "$a" ]; then echo "  ok   $mode $leg live boxes $a at 1000 and 2000 iters"
        else echo "  FAIL: $mode $leg live boxes '$a' at 1000, '$b' at 2000 iters (rcN: the probe failed)"; fail=1; fi
    done
done
for me in $EXACT; do
    mode="${me%%:*}"; per="${me##*:}"
    for leg in JIT AOT; do
        if [ "$leg" = JIT ]; then out="$(LEAK_MODE="$mode" LEAK_ITERS=1000 KRYOS_ALLOC_STATS=1 timeout 300 "$K" run "$PROBE" 2>&1)"
        else out="$(LEAK_MODE="$mode" LEAK_ITERS=1000 KRYOS_ALLOC_STATS=1 timeout 300 "$AOT" 2>&1)"; fi
        out="$(printf '%s\n' "$out" | tr -d '\r')"
        lv="$(printf '%s\n' "$out" | sed -n 's/.*box allocs=.* live=\([0-9-]*\).*/\1/p')"
        acc="$(printf '%s\n' "$out" | sed -n 's/^acc=\([0-9-]*\) .*/\1/p')"
        if [ "$lv" = 0 ] && [ "$acc" = "$((per * 1000))" ]; then echo "  ok   $mode $leg live=0 acc=$acc"
        else echo "  FAIL: $mode $leg live='$lv' (want 0) acc='$acc' (want $((per * 1000)))"; fail=1; fi
    done
done
if command -v powershell >/dev/null 2>&1; then
    win_k="$(cygpath -w "$K")"; win_p="$(cygpath -w "$PROBE")"; win_aot="$(cygpath -w "$AOT")"; win_std="$(cygpath -w "$KRYOS_STDLIB_DIR")"
    for mode in $MODES; do
        aot_b=$(timeout 300 powershell -NoProfile -Command \
          "\$env:LEAK_MODE='$mode'; \$env:LEAK_ITERS='$ITERS'; \$p=Start-Process -FilePath '$win_aot' -PassThru -NoNewWindow -RedirectStandardOutput \$env:TEMP\vcl_aot.txt; \$m=0; while(\$p -and -not \$p.HasExited){try{\$p.Refresh(); if(\$p.PeakWorkingSet64 -gt \$m){\$m=\$p.PeakWorkingSet64}}catch{}; Start-Sleep -Milliseconds 20}; try{\$p.Refresh(); if(\$p.PeakWorkingSet64 -gt \$m){\$m=\$p.PeakWorkingSet64}}catch{}; \$m" 2>/dev/null | tr -d '\r')
        jit_b=$(timeout 300 powershell -NoProfile -Command \
          "\$env:LEAK_MODE='$mode'; \$env:LEAK_ITERS='$ITERS'; \$env:KRYOS_STDLIB_DIR='$win_std'; \$parent=Start-Process -FilePath '$win_k' -ArgumentList @('run','$win_p') -PassThru -NoNewWindow -RedirectStandardOutput \$env:TEMP\vcl_jit.txt; \$m=0; while(\$parent -and -not \$parent.HasExited){try{\$c=Get-Process -Name 'value_copy_leak' -ErrorAction SilentlyContinue; if(\$c){foreach(\$x in @(\$c)){try{\$x.Refresh(); if(\$x.PeakWorkingSet64 -gt \$m){\$m=\$x.PeakWorkingSet64}}catch{}}}}catch{}; Start-Sleep -Milliseconds 15}; \$m" 2>/dev/null | tr -d '\r')
        for leg in AOT JIT; do
            [ "$leg" = AOT ] && bytes="$aot_b" || bytes="$jit_b"
            case "$bytes" in ''|*[!0-9]*) echo "  FAIL: $mode $leg could not read peak RSS"; fail=1; continue ;; esac
            mb=$(( bytes / 1024 / 1024 ))
            if [ "$bytes" -lt 1048576 ]; then echo "  FAIL: $mode $leg did not run (peak ${bytes} bytes)"; fail=1; continue; fi
            if [ "$mb" -le "$CEIL_MB" ]; then echo "  ok   $mode $leg peak ${mb}MB at $ITERS iters (ceiling ${CEIL_MB}MB)"
            else echo "  FAIL: $mode $leg peak ${mb}MB at $ITERS iters (ceiling ${CEIL_MB}MB)"; fail=1; fi
        done
    done
else
    echo "  skip peak-memory legs (no powershell)"
fi
[ "$fail" -eq 0 ] && echo "value copy leak pin: ok"
exit "$fail"
