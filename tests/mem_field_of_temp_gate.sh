#!/usr/bin/env bash
# mem_field_of_temp_gate.sh -- peak-RSS gate for LEDGER item A17: a field read
# off an if / match temporary (`len(match c { 0 => mk(i), _ => mk(i + 1) }.name)`)
# must release the struct the branches built, wherever the read sits: a plain
# statement, a short-circuit operand, an if / elif / while condition, a return,
# a match subject, two reads in one statement, an arm of another match, a call
# argument, an interpolation, and a str / array / map / tuple / enum / struct
# field read stored by `let`, a field assignment or an array literal.
# Probe: tests/mem/field_of_temp_leak.kry. Measured on the Cranelift AOT
# (`kryos build`) and on the `kryos run` path (the compiled program runs as a
# CHILD named after the probe). Also checks that both backends print the same
# answer. Honors KRYOS_BIN. Windows-only (PowerShell PeakWorkingSet64 polling);
# skips elsewhere, like the other mem_* gates.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
KRYOS="${KRYOS_BIN:-$ROOT/compiler/target/release/kryos}"
[ -x "$KRYOS" ] || KRYOS="$ROOT/compiler/target/release/kryos.exe"
PROBE="$ROOT/tests/mem/field_of_temp_leak.kry"
ITERS=300000
CEIL_MB=12
MODES="plain plain_if sc_and sc_or while_sc elif_sc ret_and let_ifcond match_subj two let_q let_str fa_enum fa_tuple fa_str fa_struct arr_lit tuple_idx arr_field map_field fn_field nested_arm global_store push arg interp c_k c_p c_fa_k blk_arm blk_mut ctl_named"

if ! command -v powershell >/dev/null 2>&1; then
  echo "mem-field-of-temp: SKIP (no powershell -- Windows-only, like the other mem_* gates)"
  exit 0
fi

win_kryos="$(cygpath -w "$KRYOS" 2>/dev/null || echo "$KRYOS")"
win_probe="$(cygpath -w "$PROBE" 2>/dev/null || echo "$PROBE")"
win_stdlib="$(cygpath -w "$KRYOS_STDLIB_DIR" 2>/dev/null || echo "$KRYOS_STDLIB_DIR")"
aot_bin="$(mktemp -u).exe"
win_aot="$(cygpath -w "$aot_bin" 2>/dev/null || echo "$aot_bin")"
trap 'rm -f "$aot_bin"' EXIT

"$KRYOS" build "$PROBE" -o "$aot_bin" >/dev/null 2>&1 || { echo "mem-field-of-temp: Cranelift AOT build failed"; exit 1; }

fail=0
check() { # leg mode bytes
  local leg="$1" mode="$2" bytes="$3"
  case "$bytes" in ''|*[!0-9]*) bytes="" ;; esac
  if [ -z "$bytes" ]; then
    echo "mem-field-of-temp: $leg $mode -- could not read peak RSS (rerun if this flakes)"
    fail=1
    return
  fi
  local mb=$(( bytes / 1024 / 1024 ))
  echo "mem-field-of-temp: $leg $mode peak RSS ${mb}MB (ceiling ${CEIL_MB}MB) at ${ITERS} iters"
  [ "$mb" -gt "$CEIL_MB" ] && { echo "mem-field-of-temp: $leg $mode FAIL -- leak"; fail=1; }
}

for mode in $MODES; do
  aot_bytes=$(powershell -NoProfile -Command     "\$env:LEAK_MODE='$mode'; \$env:LEAK_ITERS='$ITERS'; \$p=Start-Process -FilePath '$win_aot' -PassThru -NoNewWindow -RedirectStandardOutput \$env:TEMP\mfot_aot.txt; \$m=0; while(-not \$p.HasExited){try{\$p.Refresh(); if(\$p.PeakWorkingSet64 -gt \$m){\$m=\$p.PeakWorkingSet64}}catch{}; Start-Sleep -Milliseconds 20}; try{\$p.Refresh(); if(\$p.PeakWorkingSet64 -gt \$m){\$m=\$p.PeakWorkingSet64}}catch{}; \$m" 2>/dev/null | tr -d '')
  check CRANELIFT-AOT "$mode" "$aot_bytes"

  # `kryos run` execs the compiled program as a CHILD named after the probe
  # stem; poll that child, not the driver (which never shows the leak).
  jit_bytes=$(powershell -NoProfile -Command     "\$env:LEAK_MODE='$mode'; \$env:LEAK_ITERS='$ITERS'; \$env:KRYOS_STDLIB_DIR='$win_stdlib'; \$parent=Start-Process -FilePath '$win_kryos' -ArgumentList @('run','$win_probe') -PassThru -NoNewWindow -RedirectStandardOutput \$env:TEMP\mfot_jit.txt; \$m=0; while(-not \$parent.HasExited){try{\$c=Get-Process -Name 'field_of_temp_leak' -ErrorAction SilentlyContinue; if(\$c){foreach(\$x in @(\$c)){try{\$x.Refresh(); if(\$x.PeakWorkingSet64 -gt \$m){\$m=\$x.PeakWorkingSet64}}catch{}}}}catch{}; Start-Sleep -Milliseconds 15}; \$m" 2>/dev/null | tr -d '')
  check JIT "$mode" "$jit_bytes"
done

# The answers must agree between the backends (a release of the wrong thing
# would show up as garbage before it shows up as a leak).
for mode in $MODES; do
  a=$(LEAK_MODE="$mode" LEAK_ITERS=2000 "$aot_bin" 2>&1 | tr -d '')
  j=$(LEAK_MODE="$mode" LEAK_ITERS=2000 "$KRYOS" run "$PROBE" 2>&1 | tr -d '')
  if [ "$a" != "$j" ]; then
    echo "mem-field-of-temp: $mode FAIL -- AOT printed '$a', JIT printed '$j'"
    fail=1
  fi
  n=$(LEAK_MODE="$mode" LEAK_ITERS=3000 KRYOS_FREE_DIAG=1 "$aot_bin" 2>&1 >/dev/null | grep -c "KRYOS-FREE-DIAG")
  [ "$n" -ne 0 ] && { echo "mem-field-of-temp: $mode FAIL -- double free ($n free-diag reports)"; fail=1; }
done

if [ "$fail" -eq 0 ]; then
  echo "mem-field-of-temp: PASS"
else
  exit 1
fi
