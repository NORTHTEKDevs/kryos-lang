#!/usr/bin/env bash
# try_temp_leak_pin.sh (1.5.1): a statement temp retained before a call that
# throws inside `try` (an indexed array field of a struct parameter) must be
# released on the edge into the catch. Builds tests/zero_holes/
# mem_try_tail_field_index.kry with the ownership verifier OFF (so the runtime,
# not the verifier, is measured) on Cranelift AOT and LLVM AOT, and requires the
# arrays still alive at exit (KRYOS_MEMSTATS arr_new - arr_dealloc) to stay
# under a bound far below the 400 caught throws the program makes.
set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
K="${KRYOS_BIN:-$root/compiler/target/release/kryos}"; [ -x "$K" ] || K="$root/compiler/target/release/kryos.exe"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$root/compiler/stdlib}" NO_COLOR=1
unset KRYOS_FREE_DIAG KRYOS_ALLOC_STATS
src="$root/tests/zero_holes/mem_try_tail_field_index.kry"
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
fail=0
for leg in cl ll; do
  flags=""; [ "$leg" = ll ] && flags="--release"
  exe="$tmp/p_$leg.exe"
  if ! KRYOS_VERIFY_OWNERSHIP=off "$K" build $flags "$src" -o "$exe" >"$tmp/b_$leg.log" 2>&1; then
    echo "FAIL [$leg]: build: $(tail -2 "$tmp/b_$leg.log" | tr '\n' ' ')"; fail=1; continue
  fi
  line=$(KRYOS_MEMSTATS=1 "$exe" 2>&1 | grep '^\[memstats\] arr_new=' | tail -1)
  new=$(sed -E 's/.*arr_new=([0-9]+).*/\1/' <<<"$line")
  dealloc=$(sed -E 's/.*arr_dealloc=([0-9]+).*/\1/' <<<"$line")
  if [ -z "$new" ] || [ -z "$dealloc" ]; then
    echo "FAIL [$leg]: no memstats line"; fail=1; continue
  fi
  live=$((new - dealloc))
  if [ "$live" -gt 20 ]; then
    echo "FAIL [$leg]: $live arrays alive at exit (arr_new=$new arr_dealloc=$dealloc)"; fail=1
  else
    echo "ok [$leg]: $live arrays alive at exit (arr_new=$new)"
  fi
done
[ $fail -eq 0 ] && echo "PASS try_temp_leak_pin" || { echo "FAIL try_temp_leak_pin"; exit 1; }
