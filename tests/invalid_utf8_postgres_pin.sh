#!/usr/bin/env bash
# Pin (finish item A4, round 8): a TEXT column holding invalid UTF-8 read through pg_query is a loud panic via
# string::utf8_or_panic, never JSON null (postgres-types' String FromSql fails on bad bytes and the old
# try_get_as_string let that failure fall through to None). Valid UTF-8 is the control and prints exactly.
# JIT and AOT, against a one-shot fake postgres wire server (127.0.0.1, ephemeral port, SQL_ASCII).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
D="tests/invalid_utf8_postgres_pin"
fail=0; out=""; rc=0
run_case() { # <value hex> <name hex> <mode> <cmd...>
    local hex="$1" nm="$2" md="$3"; shift 3
    rm -f "$TMP/port"; python -I "$D/server.py" "$hex" "$nm" "$md" >"$TMP/port" 2>/dev/null &
    local sp=$! i=0
    while [ ! -s "$TMP/port" ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
    PIN_PORT="$(tr -d '\r\n' <"$TMP/port")" timeout 60 "$@" >"$TMP/o" 2>&1; rc=$?
    kill $sp 2>/dev/null; wait $sp 2>/dev/null
    out="$(tr -d '\r' <"$TMP/o")"
}
timeout 300 "$K" build --release "$D/query.kry" -o "$TMP/query.exe" >"$TMP/b.log" 2>&1 || { echo "  FAIL: AOT build"; tail -3 "$TMP/b.log"; fail=1; }
for m in JIT AOT; do
    if [ $m = JIT ]; then cmd=("$K" run "$D/query.kry"); else cmd=("$TMP/query.exe"); fi
    run_case 636166c3 61 ok "${cmd[@]}"
    if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "requires valid UTF-8" && ! printf '%s' "$out" | grep -q 'null'; then echo "  ok   bad_text $m"; else
        echo "  FAIL: bad_text $m (rc=$rc, want loud UTF-8 failure)"; printf '%s\n' "$out" | head -4 | sed 's/^/    got: /'; fail=1; fi
    run_case 636166c3a9 61 ok "${cmd[@]}"
    if [ "$rc" -eq 0 ] && [ "$out" = '[{"a":"café"}]' ]; then echo "  ok   good_text $m"; else
        echo "  FAIL: good_text $m (rc=$rc, want [{\"a\":\"café\"}])"; printf '%s\n' "$out" | head -4 | sed 's/^/    got: /'; fail=1; fi
    for nb in 636166c3 ff; do
        run_case 78 $nb ok "${cmd[@]}"
        if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "requires valid UTF-8" && ! printf '%s' "$out" | grep -q '\[\]'; then echo "  ok   bad_name_$nb $m"; else
            echo "  FAIL: bad_name_$nb $m (rc=$rc, want loud UTF-8 failure)"; printf '%s
' "$out" | head -4 | sed 's/^/    got: /'; fail=1; fi
    done
    run_case 78 636166c3a9 ok "${cmd[@]}"
    if [ "$rc" -eq 0 ] && [ "$out" = '[{"café":"x"}]' ]; then echo "  ok   good_name $m"; else
        echo "  FAIL: good_name $m (rc=$rc, want [{\"café\":\"x\"}])"; printf '%s
' "$out" | head -4 | sed 's/^/    got: /'; fail=1; fi
    run_case 78 61 err "${cmd[@]}"
    # v1.4 G5 Z10: a failed query is loud (it read as [] before, the same as no rows).
    if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "query failed: syntax error" && ! printf '%s' "$out" | grep -q '^\['; then echo "  ok   query_error_is_loud $m"; else
        echo "  FAIL: query_error_is_loud $m (rc=$rc, want a loud query failure)"; printf '%s
' "$out" | head -4 | sed 's/^/    got: /'; fail=1; fi
done
[ "$fail" -eq 0 ] && echo "invalid-utf8-postgres pin: ok"
exit "$fail"
