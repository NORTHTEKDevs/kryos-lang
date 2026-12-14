#!/usr/bin/env bash
# mem_discard_result_gate.sh -- a call whose heap result is DISCARDED (a bare
# statement: `pop(xs)`, `mk_tuple(i)`) must release that result.
#
# Builds tests/mem/discard_result.kry on both AOT backends (Cranelift `build`,
# LLVM `build --release`) and runs every LEAK_MODE at N and 4N iterations with
# KRYOS_MEMSTATS=1 and KRYOS_ALLOC_STATS=1. For each run it takes the
# unreleased counts at exit:
#   str  = str_new - str_dealloc
#   arr  = arr_new - arr_dealloc
#   box  = box live (struct / enum / tuple boxes)
# A row PASSES when all three are the same at N and at 4N (a constant
# residue, such as the arrays `main` still holds, is not a leak; anything that
# grows with N is) and the program prints `done <iterations>` with rc 0.
#
# Found by accept.sh on 1.4.0 (finish row A11, `pop_stmt_tuple`): `pop` on an
# array of aggregates lowers to a generated helper (it panics on an empty
# array), so a discarded `pop` took the user-function path, which only kept a
# struct / str / array / map result; a tuple or enum result was a void temp
# and leaked with its heap fields. Any discarded user call returning a tuple
# or an enum leaked the same way.
#
# Honors KRYOS_BIN and KRYOS_STDLIB_DIR like the other gates.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"

if [ -n "${KRYOS_BIN:-}" ]; then
  KRYOS="$KRYOS_BIN"
  [ -x "$KRYOS" ] || { echo "mem-discard: FAIL -- KRYOS_BIN='$KRYOS_BIN' is not executable"; exit 1; }
else
  KRYOS="$ROOT/compiler/target/release/kryos"
  [ -x "$KRYOS" ] || KRYOS="$ROOT/compiler/target/release/kryos.exe"
  [ -x "$KRYOS" ] || { echo "mem-discard: FAIL -- no compiler at compiler/target/release/kryos[.exe]"; exit 1; }
fi

case "${KRYOS_FREE_DIAG:-}" in
  ""|0) ;;
  *) echo "mem-discard: FAIL -- unset KRYOS_FREE_DIAG (its quarantine skips frees)"; exit 1 ;;
esac

PROBE="$ROOT/tests/mem/discard_result.kry"
MODES="pop_tuple pop_enum pop_option pop_struct call_tuple call_enum call_option call_struct"
N=50
N4=200

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# Every mode in the probe must be listed above, and the reverse.
probe_modes="$(grep -o 'mode == "[a-z_]*"' "$PROBE" | sed 's/mode == "//; s/"//' | sort | tr '\n' ' ')"
list_modes="$(printf '%s\n' $MODES | sort | tr '\n' ' ')"
if [ "$probe_modes" != "$list_modes" ]; then
  echo "mem-discard: FAIL -- probe modes [$probe_modes] != gate modes [$list_modes]"; exit 1
fi

# residue <exe> <mode> <iters> -> "str arr box" on stdout, or exits the gate.
residue() {
  local exe="$1" mode="$2" iters="$3" out rc
  out="$(LEAK_MODE="$mode" LEAK_ITERS="$iters" KRYOS_MEMSTATS=1 KRYOS_ALLOC_STATS=1 "$exe" 2>&1 < /dev/null)"
  rc=$?
  if [ $rc -ne 0 ] || ! printf '%s\n' "$out" | grep -qx "done $iters"; then
    echo "FAIL" ; printf '%s\n' "$out" | head -5 >&2; return
  fi
  local sn sd an ad bl
  sn="$(printf '%s\n' "$out" | grep -o 'str_new=[0-9]*' | head -1 | cut -d= -f2)"
  sd="$(printf '%s\n' "$out" | grep -o 'str_dealloc=[0-9]*' | head -1 | cut -d= -f2)"
  an="$(printf '%s\n' "$out" | grep -o 'arr_new=[0-9]*' | head -1 | cut -d= -f2)"
  ad="$(printf '%s\n' "$out" | grep -o 'arr_dealloc=[0-9]*' | head -1 | cut -d= -f2)"
  bl="$(printf '%s\n' "$out" | grep 'alloc-stats\] box' | grep -o 'live=-\?[0-9]*' | cut -d= -f2)"
  if [ -z "$sn" ] || [ -z "$sd" ] || [ -z "$an" ] || [ -z "$ad" ] || [ -z "$bl" ]; then
    echo "FAIL"; echo "no stats report in: $out" | head -3 >&2; return
  fi
  if [ "$bl" -lt 0 ]; then echo "FAIL"; echo "box live $bl < 0 (over-release)" >&2; return; fi
  echo "$((sn - sd)) $((an - ad)) $bl"
}

fails=0
rows=0
for leg in cl ll; do
  exe="$WORK/probe_$leg.exe"
  if [ "$leg" = cl ]; then
    "$KRYOS" build "$PROBE" -o "$exe" < /dev/null > "$WORK/build_$leg.log" 2>&1
  else
    "$KRYOS" build --release "$PROBE" -o "$exe" < /dev/null > "$WORK/build_$leg.log" 2>&1
  fi
  if [ ! -x "$exe" ]; then
    echo "FAIL build [$leg]:"; head -5 "$WORK/build_$leg.log"; fails=$((fails + 1)); continue
  fi
  for mode in $MODES; do
    rows=$((rows + 1))
    a="$(residue "$exe" "$mode" "$N")"
    b="$(residue "$exe" "$mode" "$N4")"
    if [ "$a" = FAIL ] || [ "$b" = FAIL ]; then
      echo "FAIL $mode [$leg]: run failed"; fails=$((fails + 1))
    elif [ "$a" != "$b" ]; then
      echo "FAIL $mode [$leg]: unreleased str/arr/box grows with N: n=$N [$a] n=$N4 [$b]"; fails=$((fails + 1))
    else
      echo "ok   $mode [$leg]: unreleased str/arr/box [$a] at n=$N and n=$N4"
    fi
  done
done

expected_rows=$(( $(printf '%s\n' $MODES | wc -l) * 2 ))
if [ "$rows" -ne "$expected_rows" ]; then
  echo "mem-discard: FAIL -- checked $rows rows, expected $expected_rows"; exit 1
fi
if [ "$fails" -ne 0 ]; then
  echo "mem-discard: FAIL ($fails of $rows rows)"; exit 1
fi
echo "mem-discard: PASS ($rows rows)"
