#!/usr/bin/env bash
# Pin (v1.4 G3, A9 / G3-N3): `to_string` of a 4000-deep recursive enum (and of a struct holding it),
# ten times, keeps a bounded peak working set on JIT, Cranelift AOT and LLVM AOT. The synthesized
# `__kryos_fmt_<T>` helper leaked its recursive `to_string(field)` result at every level (quadratic:
# ~145 MB per call at this depth, ~1.4 GB for the run). Windows peak-RSS legs need powershell.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
PROBE="tests/mem/fmt_deep_leak.kry"
CEIL_MB=64
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
fail=0
CL="$TMP/fmt_deep_leak.cl.exe"; LL="$TMP/fmt_deep_leak.ll.exe"
"$K" build "$PROBE" -o "$CL" >"$TMP/cl.log" 2>&1 || { echo "fmt-deep-leak: CL build failed"; tail -3 "$TMP/cl.log"; exit 1; }
"$K" build --release "$PROBE" -o "$LL" >"$TMP/ll.log" 2>&1 || { echo "fmt-deep-leak: LL build failed"; tail -3 "$TMP/ll.log"; exit 1; }
outs="$(timeout 300 "$K" run "$PROBE" 2>&1 | tr -d '\r')|$(timeout 300 "$CL" 2>&1 | tr -d '\r')|$(timeout 300 "$LL" 2>&1 | tr -d '\r')"
first="${outs%%|*}"
case "$first" in total=*) ;; *) echo "  FAIL: JIT output '$first'"; fail=1 ;; esac
[ "$outs" = "$first|$first|$first" ] && echo "  ok   outputs agree ($first)" || { echo "  FAIL: outputs differ: $outs"; fail=1; }
if command -v powershell >/dev/null 2>&1; then
    peak() { # exe [args] -> peak working set bytes of the process named fmt_deep_leak*
        timeout 300 powershell -NoProfile -Command \
          "\$env:KRYOS_STDLIB_DIR='$(cygpath -w "$KRYOS_STDLIB_DIR")'; \$p=Start-Process -FilePath '$1' $2 -PassThru -NoNewWindow -RedirectStandardOutput \$env:TEMP\fdl_out.txt; \$m=0; while(\$p -and -not \$p.HasExited){try{foreach(\$x in @(Get-Process -Name 'fmt_deep_leak*' -ErrorAction SilentlyContinue)){\$x.Refresh(); if(\$x.PeakWorkingSet64 -gt \$m){\$m=\$x.PeakWorkingSet64}}}catch{}; Start-Sleep -Milliseconds 15}; \$m" 2>/dev/null | tr -d '\r'
    }
    for leg in JIT CL LL; do
        case $leg in
            JIT) b="$(peak "$(cygpath -w "$K")" "-ArgumentList @('run','$(cygpath -w "$PROBE")')")" ;;
            CL) b="$(peak "$(cygpath -w "$CL")" "")" ;;
            LL) b="$(peak "$(cygpath -w "$LL")" "")" ;;
        esac
        case "$b" in ''|*[!0-9]*) echo "  FAIL: $leg could not read peak RSS"; fail=1; continue ;; esac
        mb=$(( b / 1024 / 1024 ))
        if [ "$b" -lt 1048576 ]; then echo "  FAIL: $leg did not run (peak $b bytes)"; fail=1
        elif [ "$mb" -le "$CEIL_MB" ]; then echo "  ok   $leg peak ${mb}MB (ceiling ${CEIL_MB}MB)"
        else echo "  FAIL: $leg peak ${mb}MB (ceiling ${CEIL_MB}MB)"; fail=1; fi
    done
else
    echo "  skip peak-memory legs (no powershell)"
fi
[ "$fail" -eq 0 ] && echo "fmt deep leak pin: ok"
exit "$fail"
