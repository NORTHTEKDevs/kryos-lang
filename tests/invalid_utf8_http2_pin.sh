#!/usr/bin/env bash
# Pin (finish item A4, round 7): bytes read off the wire by the reqwest-backed readers (http2_get,
# http2_post, http2_request body and headers) follow the same rule as the plain-TCP http_request: invalid
# UTF-8 is a loud panic through string::utf8_or_panic, never U+FFFD (.text()), never "" (header
# to_str().unwrap_or("")). A valid-UTF-8 response is the control and must still print exactly.
# Each program runs on JIT and AOT against a one-shot local server (127.0.0.1, ephemeral port).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
D="tests/invalid_utf8_http2_pin"
fail=0; out=""; rc=0
# run_case <server-kind> <cmd...>: starts a one-shot server, runs the program with PIN_URL set
run_case() {
    local kind="$1"; shift
    rm -f "$TMP/port"; python -I "$D/server.py" "$kind" >"$TMP/port" 2>/dev/null &
    local sp=$! i=0
    while [ ! -s "$TMP/port" ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
    PIN_URL="http://127.0.0.1:$(tr -d '\r\n' <"$TMP/port")/" timeout 60 "$@" >"$TMP/o" 2>&1; rc=$?
    kill $sp 2>/dev/null; wait $sp 2>/dev/null
    out="$(tr -d '\r' <"$TMP/o")"
}
loud() { # <name> <mode>
    if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "requires valid UTF-8"; then echo "  ok   $1 $2"; else
        echo "  FAIL: $1 $2 (rc=$rc, want loud UTF-8 failure)"; printf '%s\n' "$out" | head -4 | sed 's/^/    got: /'; fail=1; fi
}
exact() { # <name> <mode> <want>
    if [ "$rc" -eq 0 ] && [ "$out" = "$3" ]; then echo "  ok   $1 $2"; else
        echo "  FAIL: $1 $2 (rc=$rc, want exact output)"; printf '%s\n' "$out" | head -6 | sed 's/^/    got: /'; fail=1; fi
}
for n in get_body post_body req_header; do
    timeout 300 "$K" build --release "$D/$n.kry" -o "$TMP/$n.exe" >"$TMP/$n.log" 2>&1 || { echo "  FAIL: AOT build $n"; tail -3 "$TMP/$n.log"; fail=1; }
done
for m in JIT AOT; do
    for n in get_body post_body req_header; do
        if [ $m = JIT ]; then cmd=("$K" run "$D/$n.kry"); else cmd=("$TMP/$n.exe"); fi
        case $n in
            req_header) bad=bad_header ;;
            *) bad=bad_body ;;
        esac
        run_case "$bad" "${cmd[@]}"; loud "$n" $m
    done
    # a bad body must also be loud through http2_request (full-response reader)
    if [ $m = JIT ]; then cmd=("$K" run "$D/req_header.kry"); else cmd=("$TMP/req_header.exe"); fi
    run_case bad_body "${cmd[@]}"; loud req_body $m
    # controls: valid UTF-8 body and header keep printing exactly
    if [ $m = JIT ]; then cmd=("$K" run "$D/get_body.kry"); else cmd=("$TMP/get_body.exe"); fi
    run_case good "${cmd[@]}"; exact get_ctl $m "len 5 b0 99"
    if [ $m = JIT ]; then cmd=("$K" run "$D/req_header.kry"); else cmd=("$TMP/req_header.exe"); fi
    run_case good "${cmd[@]}"; if [ "$rc" -eq 0 ] && printf '%s' "$out" | grep -q '^200$' && printf '%s' "$out" | tail -1 | grep -q '^café$'; then echo "  ok   req_ctl $m"; else echo "  FAIL: req_ctl $m (rc=$rc)"; printf '%s\n' "$out" | head -8 | sed 's/^/    got: /'; fail=1; fi
    # a valid non-ASCII header value is kept exactly (to_str() used to collapse it to "")
    run_case good_header "${cmd[@]}"; if [ "$rc" -eq 0 ] && printf '%s' "$out" | grep -q '^x-raw: café$'; then echo "  ok   req_hdr_ctl $m"; else echo "  FAIL: req_hdr_ctl $m (rc=$rc)"; printf '%s
' "$out" | head -8 | sed 's/^/    got: /'; fail=1; fi
done
[ "$fail" -eq 0 ] && echo "invalid-utf8-http2 pin: ok"
exit "$fail"
