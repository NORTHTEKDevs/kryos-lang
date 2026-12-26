#!/usr/bin/env bash
# Ownership matrix gate (v1.4 ownership model). Usage: ownership_matrix_gate.sh [row-prefix]
# Generates every (producer, shape) program with tools/ownership_matrix/gen.py and runs each on the
# JIT (`kryos run`), Cranelift AOT (`kryos build`) and LLVM AOT (`kryos build --release`). Per leg:
#   value        stdout at ITERS=200 equals <row>.expect
#   double-free  a KRYOS_FREE_DIAG=1 run prints no KRYOS-FREE-DIAG line
#   leak         KRYOS_MEMSTATS=1 + KRYOS_ALLOC_STATS=1 live counts (arr, str, arc, box) at
#                ITERS=200 and ITERS=400 are equal (nothing grows with the iteration count)
#   build / nomemstats   the leg did not produce a program / its runtime never reported
# Ratchet: tests/ownership_matrix/EXPECTED_RED.txt lists known-red `<row> <leg> <class>` lines.
# A red result not listed FAILs; a listed line that is now green FAILs too (remove it).
# OWN_MATRIX_JOBS (default 2) rows run in parallel.
set -u
prefix="${1:-}"
root="$(cd "$(dirname "$0")/.." && pwd)"
K="${KRYOS_BIN:-$root/compiler/target/release/kryos}"; [ -x "$K" ] || K="$root/compiler/target/release/kryos.exe"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$root/compiler/stdlib}" NO_COLOR=1
unset KRYOS_FREE_DIAG KRYOS_MEMSTATS KRYOS_ALLOC_STATS
red_file="$root/tests/ownership_matrix/EXPECTED_RED.txt"
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
python "$root/tools/ownership_matrix/gen.py" "$tmp/rows" >/dev/null || { echo "FAIL: generator"; exit 1; }
total_rows=$(ls "$tmp/rows"/*.kry | wc -l)

live() { # last [memstats] line + [alloc-stats] arc/box lines -> "arr_live str_live arc_live box_live"
  local ms arc box
  ms=$(grep '^\[memstats\] arr_new=' "$1" | tail -1 |
    sed -E 's/.*arr_new=([0-9]+) arr_freeCALL=[0-9]+ arr_dealloc=([0-9]+).*str_new=([0-9]+) str_freeCALL=[0-9]+ str_dealloc=([0-9]+).*/\1 \2 \3 \4/' |
    awk 'NF==4 { print $1-$2, $3-$4 }')
  arc=$(grep '^\[alloc-stats\] arc ' "$1" | tail -1 | sed -E 's/.*live=(-?[0-9]+).*/\1/')
  box=$(grep '^\[alloc-stats\] box ' "$1" | tail -1 | sed -E 's/.*live=(-?[0-9]+).*/\1/')
  [ -n "$ms" ] && [ -n "$arc" ] && [ -n "$box" ] && echo "$ms $arc $box"
}

run_row() { # $1 = row file; prints one "<row> <leg> <class>" line per red result, "<row> <leg> ok" otherwise
  local f="$1" row w out exp leg exe got l2 l4
  row=$(basename "$f" .kry); w="$tmp/w_$row"; mkdir -p "$w"; exp=$(tr -d '\r' <"${f%.kry}.expect")
  for leg in JIT CL LL; do
    if [ $leg = JIT ]; then
      exe=""
    else
      exe="$w/$row.$leg.exe"; local fl=""; [ $leg = LL ] && fl="--release"
      if ! (cd "$w" && timeout 300 "$K" build $fl "$f" -o "$exe" >"$w/b.$leg" 2>&1) || [ ! -f "$exe" ]; then
        echo "$row $leg build"; continue
      fi
    fi
    runit() { if [ -z "$exe" ]; then timeout 120 "$K" run "$f" "$@"; else timeout 120 "$exe" "$@"; fi; }
    # The value is judged on a normal run: KRYOS_FREE_DIAG quarantines freed blocks, which hides a
    # use-after-free's wrong value (the freed buffer is never recycled under it).
    KRYOS_FREE_DIAG=1 runit 200 >/dev/null 2>"$w/e.$leg"
    got=$(KRYOS_MEMSTATS=1 KRYOS_ALLOC_STATS=1 runit 200 2>"$w/m2.$leg" | tr -d '\r' | head -3 | paste -sd'|')
    local bad=0
    if [ "$got" != "$exp" ]; then echo "$row $leg value"; bad=1; fi
    if grep -q "KRYOS-FREE-DIAG" "$w/e.$leg"; then echo "$row $leg double-free"; bad=1; fi
    KRYOS_MEMSTATS=1 KRYOS_ALLOC_STATS=1 runit 400 >/dev/null 2>"$w/m4.$leg"
    l2=$(live "$w/m2.$leg"); l4=$(live "$w/m4.$leg")
    if [ -z "$l2" ] || [ -z "$l4" ]; then echo "$row $leg nomemstats"; bad=1
    elif [ "$l2" != "$l4" ]; then echo "$row $leg leak"; bad=1; fi
    [ $bad -eq 0 ] && echo "$row $leg ok"
  done
  rm -rf "$w"
}
export -f run_row live; export K tmp

ls "$tmp/rows/${prefix}"*.kry 2>/dev/null | xargs -P "${OWN_MATRIX_JOBS:-2}" -I{} bash -c 'run_row "$@"' _ {} > "$tmp/results.txt"
n=$(ls "$tmp/rows/${prefix}"*.kry 2>/dev/null | wc -l)
[ "$n" -eq 0 ] && { echo "FAIL: no rows match '$prefix'"; exit 1; }
legs=$(awk '{print $1, $2}' "$tmp/results.txt" | sort -u | wc -l)
fail=0
if [ "$legs" -ne $((n * 3)) ]; then echo "FAIL: $legs legs reported, want $((n * 3)) ($n rows x 3)"; fail=1; fi
grep -v ' ok$' "$tmp/results.txt" | sort > "$tmp/red.txt"
{ [ -f "$red_file" ] && grep -v '^#' "$red_file" | grep -v '^$' | awk -v p="$prefix" 'index($1, p) == 1' | tr -d '\r'; } | sort > "$tmp/known.txt"
while read -r l; do echo "FAIL $l"; fail=1; done < <(comm -23 "$tmp/red.txt" "$tmp/known.txt")
while read -r l; do echo "FAIL stale red (now green, remove from EXPECTED_RED.txt): $l"; fail=1; done < <(comm -13 "$tmp/red.txt" "$tmp/known.txt")
if [ -n "${OWN_MATRIX_SAVE:-}" ]; then cp "$tmp/red.txt" "$OWN_MATRIX_SAVE"; fi
known=$(wc -l < "$tmp/known.txt")
[ $fail -eq 0 ] && echo "ownership-matrix: PASS -- $n rows (of $total_rows) x 3 legs, $known known red"
exit $fail
