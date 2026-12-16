#!/usr/bin/env bash
# mem_raw_alloc_gate.sh -- raw alloc() balance of the stdlib wrappers (1.4.1).
# tests/mem/stdlib_raw_alloc.kry calls every stdlib function that takes a
# scratch buffer from `alloc` (std::crypto hashing / random / uuid, the
# std::process and std::os environment readers, std::db col_text,
# std::fmt.format, std::term read_key, std::string's StringBuilder) ten times.
# Each leaked its buffer in 1.4.0. With KRYOS_ALLOC_STATS=1 the runtime prints
#   [alloc-stats] raw allocs=N frees=M live=L
# and this gate requires, on all three backends (`kryos run`, `kryos build`,
# `kryos build --release`):
#   - rc 0 and the result line "ok";
#   - raw allocs >= 100 (the wrappers really allocated: not a blind count);
#   - raw live == 0;
#   - RAW_MODE=canary (one caller-owned random_bytes block kept) reports
#     live == 1, so a counter that never counts cannot pass.
# Honors KRYOS_BIN and KRYOS_STDLIB_DIR like the other gates.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
unset KRYOS_FREE_DIAG
if [ -n "${KRYOS_BIN:-}" ]; then
  K="$KRYOS_BIN"; [ -x "$K" ] || { echo "mem-raw-alloc: FAIL -- KRYOS_BIN='$K' is not executable"; exit 1; }
else
  K="compiler/target/release/kryos.exe"; [ -x "$K" ] || K="compiler/target/release/kryos"
  [ -x "$K" ] || { echo "mem-raw-alloc: FAIL -- no compiler at compiler/target/release; build it first"; exit 1; }
fi
SRC="tests/mem/stdlib_raw_alloc.kry"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
fail=0
field() { # field <name> <file> -> value from the raw line
  sed -n "s/^\[alloc-stats\] raw .*$1=\(-\{0,1\}[0-9][0-9]*\).*/\1/p" "$2" | tr -d '\r' | head -1
}
check() { # check <leg> <mode> <expected-line> <expected-live> <cmd...>
  local leg="$1" mode="$2" want="$3" wlive="$4"; shift 4
  RAW_MODE="$mode" KRYOS_ALLOC_STATS=1 "$@" < /dev/null > "$TMP/out" 2> "$TMP/err"; local rc=$?
  local line; line=$(tr -d '\r' < "$TMP/out" | tail -1)
  local a l; a=$(field allocs "$TMP/err"); l=$(field live "$TMP/err")
  if [ "$rc" -ne 0 ] || [ "$line" != "$want" ] || [ -z "$a" ] || [ "$l" != "$wlive" ]; then
    echo "mem-raw-alloc: FAIL $leg/$mode -- rc=$rc line='$line' raw allocs=${a:-none} live=${l:-none} (want '$want', live=$wlive)"
    fail=1; return
  fi
  if [ "$mode" = "full" ] && [ "$a" -lt 100 ]; then
    echo "mem-raw-alloc: FAIL $leg/full -- only $a raw allocs: the probe no longer exercises the wrappers"
    fail=1; return
  fi
  echo "mem-raw-alloc: ok $leg/$mode allocs=$a live=$l"
}
"$K" build "$SRC" -o "$TMP/cl.exe" > "$TMP/b1" 2>&1 || { echo "mem-raw-alloc: FAIL -- build failed"; cat "$TMP/b1"; exit 1; }
"$K" build --release "$SRC" -o "$TMP/ll.exe" > "$TMP/b2" 2>&1 || { echo "mem-raw-alloc: FAIL -- build --release failed"; cat "$TMP/b2"; exit 1; }
for mode in full canary; do
  if [ "$mode" = full ]; then want=ok; wl=0; else want=canary; wl=1; fi
  check run "$mode" "$want" "$wl" "$K" run "$SRC"
  check cranelift "$mode" "$want" "$wl" "$TMP/cl.exe"
  check llvm "$mode" "$want" "$wl" "$TMP/ll.exe"
done
if [ "$fail" -ne 0 ]; then exit 1; fi
echo "mem-raw-alloc: PASS -- stdlib wrappers raw-balanced on 3 backends, canary live=1"
