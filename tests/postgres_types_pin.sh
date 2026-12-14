#!/usr/bin/env bash
# Pin (v1.4 G5: Z08, Z10): pg_query decodes JSON, JSONB, XML, NUMERIC, DATE, TIME, TIMESTAMP, TIMESTAMPTZ,
# UUID and BYTEA columns to their PostgreSQL text form (they read as JSON null before); a column type it cannot
# decode, a malformed value and a failed query are loud failures, never null or []. SQL NULL stays null.
# JIT and AOT, against the one-shot fake wire server of tests/invalid_utf8_postgres_pin (binary results).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
D="tests/invalid_utf8_postgres_pin"
fail=0; out=""; rc=0
run_case() { # <value hex> <mode> <oid> <cmd...>
    local hex="$1" md="$2" oid="$3"; shift 3
    rm -f "$TMP/port"; python -I "$D/server.py" "$hex" 61 "$md" "$oid" >"$TMP/port" 2>/dev/null &
    local sp=$! i=0
    while [ ! -s "$TMP/port" ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
    PIN_PORT="$(tr -d '\r\n' <"$TMP/port")" timeout 60 "$@" >"$TMP/o" 2>&1; rc=$?
    kill $sp 2>/dev/null; wait $sp 2>/dev/null
    out="$(tr -d '\r' <"$TMP/o")"
}
ok() { # <name> <hex> <oid> <expected json value> [server mode]
    run_case "$2" "${5:-ok}" "$3" "${cmd[@]}"
    local want="[{\"a\":$4}]"
    if [ "$rc" -eq 0 ] && [ "$out" = "$want" ]; then echo "  ok   $1 $m"; else
        echo "  FAIL: $1 $m (rc=$rc, want $want)"; printf '%s\n' "$out" | head -3 | sed 's/^/    got: /'; fail=1; fi
}
loud() { # <name> <hex> <mode> <oid> <stderr substring>
    run_case "$2" "$3" "$4" "${cmd[@]}"
    if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -qF "$5" && ! printf '%s' "$out" | grep -qE '^\[|null'; then echo "  ok   $1 $m"; else
        echo "  FAIL: $1 $m (rc=$rc, want a loud failure naming '$5')"; printf '%s\n' "$out" | head -3 | sed 's/^/    got: /'; fail=1; fi
}
timeout 300 "$K" build --release "$D/query.kry" -o "$TMP/query.exe" >"$TMP/b.log" 2>&1 || { echo "  FAIL: AOT build"; tail -3 "$TMP/b.log"; fail=1; }
for m in JIT AOT; do
    if [ $m = JIT ]; then cmd=("$K" run "$D/query.kry"); else cmd=("$TMP/query.exe"); fi
    ok json 7b226b223a317d 114 '"{\"k\":1}"'
    ok jsonb 017b226b223a20317d 3802 '"{\"k\": 1}"'
    ok xml 3c782f3e 142 '"<x/>"'
    ok numeric 0003000100000003000109291a7c 1700 '"12345.678"'
    ok numeric_neg 0001ffff400000011388 1700 '"-0.5"'
    ok numeric_nan 00000000c0000000 1700 '"NaN"'
    ok numeric_zero_scale 0000000000000002 1700 '"0.00"'
    ok numeric_big 0002000200000000000c0d48 1700 '"1234000000"'
    ok date 00002279 1082 '"2024-02-29"'
    ok time 0000000b8837d280 1083 '"13:45:30"'
    ok timestamp 0002b5843dcbd3a0 1114 '"2024-02-29 13:45:30.5"'
    ok timestamp_pre2000 fffc96188bae6100 1114 '"1969-07-20 20:17:40"'
    ok timestamp_inf 7fffffffffffffff 1114 '"infinity"'
    ok timestamptz 0002b5843dcbd3a0 1184 '"2024-02-29 13:45:30.5+00"'
    ok uuid 123e4567e89b12d3a456426614174000 2950 '"123e4567-e89b-12d3-a456-426614174000"'
    ok bytea 00ff 17 '"\\x00ff"'
    ok timestamp_bc ff1fc6472a9cd000 1114 '"0001-01-01 12:00:00 BC"'
    ok timestamptz_bc ff1fc6472a9cd000 1184 '"0001-01-01 12:00:00+00 BC"'
    ok float8_inf 7ff0000000000000 701 '"Infinity"'
    ok float8_neg_inf fff0000000000000 701 '"-Infinity"'
    ok float8_big 7e37e43c8800759c 701 '"1e+300"'
    ok float8_small 3e112e0be826d695 701 '"1e-09"'
    ok float8_e15 430c6bf526340000 701 '"1e+15"'
    ok float8_plain 42dc12218377de40 701 '"123456789012345"'
    ok float8_frac 3ff8000000000000 701 '"1.5"'
    ok float4_e6 49742400 700 '"1e+06"'
    ok float4_plain 47c35000 700 '"100000"'
    ok float4_tenth 3dcccccd 700 '"0.1"'
    ok int4 0000002a 23 '"42"'
    ok null_json 00 114 null null
    loud unknown_type 0000000000000000 ok 600 "cannot decode"
    loud bad_int4 00002a ok 23 "could not be read"
    loud bad_jsonb_version 027b7d ok 3802 "could not be read"
    loud query_error 78 err 25 "syntax error"
done
[ "$fail" -eq 0 ] && echo "postgres types pin: ok"
exit "$fail"
