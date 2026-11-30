#!/usr/bin/env bash
# ffi_bounds_gate.sh -- raw alloc() bounds pin (closeout 3b row: tests/smoke/test_ffi2.kry rc 0 -> 139).
#
# ptr_read_i64(p, i) / ptr_write_i64(p, i, v) address 8-byte SLOT i (byte i*8).
# test_ffi2.kry wrote slot 8 of an alloc(16) block, i.e. bytes 64..72: a silent
# heap overflow that killed ~1-3% of `kryos run`s (master and tree alike) with an
# access violation in ucrtbase's exit-time stream flush, after all output was
# printed. KRYOS_FFI_BOUNDS=1 makes that overflow deterministic: the runtime
# records every alloc() block and exits 87 with an "[ffi-bounds]" line when an
# access leaves it.
#
# The gate:
#   1. proves the detector is not blind: slot 8 of alloc(16), byte 16 of
#      alloc(16), and free_bytes with the wrong size each exit 87 with the
#      report, and slot 1 / byte 15 / the right size pass (both backends);
#   2. runs tests/smoke/test_ffi2.kry with the knob on: `kryos run` (Cranelift)
#      RUN_ITERS times and the `build --release` (LLVM) binary AOT_ITERS times;
#      every run must be rc 0, print the four ok lines, and report nothing;
#   3. runs the AOT binary AOT_ITERS more times with the knob off (rc 0).
# Honors KRYOS_BIN and KRYOS_STDLIB_DIR like the other gates.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
if [ -n "${KRYOS_BIN:-}" ]; then
  K="$KRYOS_BIN"; [ -x "$K" ] || { echo "ffi-bounds: FAIL -- KRYOS_BIN='$K' is not executable"; exit 1; }
else
  K="compiler/target/release/kryos.exe"; [ -x "$K" ] || K="compiler/target/release/kryos"
fi
RUN_ITERS="${RUN_ITERS:-10}"; AOT_ITERS="${AOT_ITERS:-50}"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
fail=0
bad() { echo "ffi-bounds: FAIL -- $*"; fail=1; }

# probe <name> <expect: ok|report> <body>
probe() {
  local name="$1" want="$2" body="$3" out rc mode
  printf '@capabilities(ffi)\nfn main() {\n%s\n    println("probe_done")\n}\n' "$body" > "$TMP/$name.kry"
  for mode in run aot; do
    if [ "$mode" = run ]; then
      out="$(KRYOS_FFI_BOUNDS=1 timeout 60 "$K" run "$TMP/$name.kry" 2>&1)"; rc=$?
    else
      timeout 120 "$K" build --release "$TMP/$name.kry" -o "$TMP/$name.exe" >/dev/null 2>&1 \
        || { bad "$name: release build failed"; continue; }
      out="$(KRYOS_FFI_BOUNDS=1 timeout 60 "$TMP/$name.exe" 2>&1)"; rc=$?
    fi
    if [ "$want" = report ]; then
      if [ "$rc" -ne 87 ] || ! printf '%s' "$out" | grep -q '^\[ffi-bounds\]' || printf '%s' "$out" | grep -q probe_done; then
        bad "$name [$mode]: expected an [ffi-bounds] report and rc 87, got rc=$rc: $out"
      fi
    else
      if [ "$rc" -ne 0 ] || printf '%s' "$out" | grep -q 'ffi-bounds' || ! printf '%s' "$out" | grep -q probe_done; then
        bad "$name [$mode]: expected a clean run, got rc=$rc: $out"
      fi
    fi
  done
}

probe slot8_of_16 report '    let b = alloc(16)
    ptr_write_i64(b, 8, 42)
    free_bytes(b, 16)'
probe read_slot2_of_16 report '    let b = alloc(16)
    let x = ptr_read_i64(b, 2)
    free_bytes(b, 16)'
probe byte16_of_16 report '    let b = alloc(16)
    ptr_set_byte(b, 16, 1)
    free_bytes(b, 16)'
probe free_wrong_size report '    let b = alloc(16)
    free_bytes(b, 32)'
probe slot1_of_16 ok '    let b = alloc(16)
    ptr_write_i64(b, 1, 42)
    if ptr_read_i64(b, 1) != 42 { println("slot1_mismatch") }
    free_bytes(b, 16)'
probe byte15_of_16 ok '    let b = alloc(16)
    ptr_set_byte(b, 15, 7)
    if ptr_byte_at(b, 15) != 7 { println("byte15_mismatch") }
    free_bytes(b, 16)'

F=tests/smoke/test_ffi2.kry
WANT=$'i64_a_ok\ni64_b_ok\nbuf_to_str_roundtrip_ok\nffi2_ok'
n_bad=0
for i in $(seq 1 "$RUN_ITERS"); do
  out="$(KRYOS_FFI_BOUNDS=1 timeout 60 "$K" run "$F" 2>&1)"; rc=$?
  out="${out//$'\r'/}"
  if [ "$rc" -ne 0 ] || [ "$out" != "$WANT" ]; then n_bad=$((n_bad+1)); [ "$n_bad" -eq 1 ] && echo "  run #$i rc=$rc: $out"; fi
done
[ "$n_bad" -eq 0 ] || bad "test_ffi2 under kryos run + KRYOS_FFI_BOUNDS=1: $n_bad/$RUN_ITERS runs wrong"

if timeout 120 "$K" build --release "$F" -o "$TMP/ffi2.exe" >/dev/null 2>&1; then
  for knob in 1 0; do
    n_bad=0
    for i in $(seq 1 "$AOT_ITERS"); do
      out="$(KRYOS_FFI_BOUNDS=$knob timeout 60 "$TMP/ffi2.exe" 2>&1)"; rc=$?
      out="${out//$'\r'/}"
      if [ "$rc" -ne 0 ] || [ "$out" != "$WANT" ]; then n_bad=$((n_bad+1)); [ "$n_bad" -eq 1 ] && echo "  aot knob=$knob #$i rc=$rc: $out"; fi
    done
    [ "$n_bad" -eq 0 ] || bad "test_ffi2 AOT (--release) KRYOS_FFI_BOUNDS=$knob: $n_bad/$AOT_ITERS runs wrong"
  done
else
  bad "test_ffi2: release build failed"
fi

if [ "$fail" -eq 0 ]; then
  echo "ffi-bounds: PASS (6 probes x 2 backends; test_ffi2 run x$RUN_ITERS, AOT x$AOT_ITERS knob on + x$AOT_ITERS off)"
  exit 0
fi
exit 1
