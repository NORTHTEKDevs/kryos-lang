#!/usr/bin/env bash
# Pin (finish item A4, round 8): std::db col_text on a BLOB column is a loud runtime error naming the
# column type (it used to return "" silently), a TEXT column holding invalid UTF-8 stays loud
# (requires valid UTF-8), and a valid TEXT column still reads exactly. JIT and AOT.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
D="tests/db_col_text_pin"
fail=0
timeout 300 "$K" build --release "$D/col.kry" -o "$TMP/col.exe" >"$TMP/b.log" 2>&1 || { echo "  FAIL: AOT build"; tail -3 "$TMP/b.log"; fail=1; }
for m in JIT AOT; do
    if [ $m = JIT ]; then cmd=("$K" run "$D/col.kry"); else cmd=("$TMP/col.exe"); fi
    run() { PIN_MODE="$1" timeout 60 "${cmd[@]}" >"$TMP/o" 2>&1; rc=$?; out="$(tr -d '\r' <"$TMP/o")"; }
    run blob
    if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -qi "BLOB" && ! printf '%s' "$out" | grep -q '^done'; then echo "  ok   blob $m"; else echo "  FAIL: blob $m (rc=$rc, want loud BLOB error)"; printf '%s\n' "$out" | head -4 | sed 's/^/    got: /'; fail=1; fi
    run badtext
    if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "requires valid UTF-8"; then echo "  ok   bad_text $m"; else echo "  FAIL: bad_text $m (rc=$rc, want loud UTF-8 failure)"; printf '%s\n' "$out" | head -4 | sed 's/^/    got: /'; fail=1; fi
    run good
    if [ "$rc" -eq 0 ] && [ "$out" = $'len 5 [café]\ndone' ]; then echo "  ok   good_text $m"; else echo "  FAIL: good_text $m (rc=$rc)"; printf '%s\n' "$out" | head -4 | sed 's/^/    got: /'; fail=1; fi
done
[ "$fail" -eq 0 ] && echo "db-col-text pin: ok"
exit "$fail"
