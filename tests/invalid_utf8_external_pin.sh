#!/usr/bin/env bash
# Pin (finish item A4, round 6): bytes that come from OUTSIDE the program (a stdin line, an environment
# value) are never answered for with "" or U+FFFD. A stdin line that is not valid UTF-8 keeps its exact
# bytes (len 3 for "ok\xC3", and the NEXT line is still delivered); printing it panics loudly. An
# environment value that cannot be held exactly (a non-Unicode Windows value) panics instead of reading as
# unset. Each program runs on JIT and AOT.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
KABS="$(cd "$(dirname "$K")" && pwd)/$(basename "$K")"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
D="tests/invalid_utf8_external_pin"
fail=0
out=""; rc=0
# run_in <stdin-printf-format> <cmd...>: sets out and rc (pipefail makes rc the program's)
run_in() {
    local inp="$1"; shift
    printf "$inp" | timeout 60 "$@" >"$TMP/o" 2>&1; rc=$?
    out="$(tr -d '\r' <"$TMP/o")"
}
# check <name> <mode> <1 = want exact output, 0 = want loud panic text> <want>
check() {
    local n="$1" m="$2" z="$3" want="$4"
    if [ "$z" = 1 ]; then
        if [ "$rc" -eq 0 ] && [ "$out" = "$want" ]; then echo "  ok   $n $m"; else
            echo "  FAIL: $n $m (rc=$rc, want exact output)"; printf '%s\n' "$out" | head -4 | sed 's/^/    got: /'; fail=1; fi
    else
        if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "$want"; then echo "  ok   $n $m"; else
            echo "  FAIL: $n $m (rc=$rc, want loud panic '$want')"; printf '%s\n' "$out" | head -3 | sed 's/^/    got: /'; fail=1; fi
    fi
}
for n in read_line_exact read_line_text env_value; do
    timeout 300 "$K" build --release "$D/$n.kry" -o "$TMP/$n.exe" >"$TMP/$n.log" 2>&1 || { echo "  FAIL: AOT build $n"; tail -3 "$TMP/$n.log"; fail=1; }
done
want_exact="len 3
next [second]"
run_in 'ok\xc3\nsecond\n' "$K" run "$D/read_line_exact.kry";  check read_line_exact JIT 1 "$want_exact"
run_in 'ok\xc3\nsecond\n' "$TMP/read_line_exact.exe";         check read_line_exact AOT 1 "$want_exact"
run_in 'ok\xc3\nsecond\n' "$K" run "$D/read_line_text.kry";   check read_line_text JIT 0 "requires valid UTF-8"
run_in 'ok\xc3\nsecond\n' "$TMP/read_line_text.exe";          check read_line_text AOT 0 "requires valid UTF-8"
run_in 'okk\nsecond\n' "$K" run "$D/read_line_exact.kry";     check read_line_ctl JIT 1 "$want_exact"
# environment value: needs a way to set a non-Unicode value (PowerShell on Windows, raw bytes elsewhere)
if command -v powershell.exe >/dev/null 2>&1; then
    WEXE="$(cygpath -w "$TMP/env_value.exe")"
    for m in JIT AOT; do
        if [ $m = JIT ]; then cmd="& '$(cygpath -w "$KABS")' run '$D/env_value.kry'"; else cmd="& '$WEXE'"; fi
        timeout 120 powershell.exe -NoProfile -Command "[Environment]::SetEnvironmentVariable('BADV', 'a'+[char]0xD800+'b', 'Process'); $cmd; exit \$LASTEXITCODE" >"$TMP/o" 2>&1; rc=$?
        out="$(tr -d '\r' <"$TMP/o")"; check env_value $m 0 "not valid Unicode"
        timeout 120 powershell.exe -NoProfile -Command "[Environment]::SetEnvironmentVariable('BADV', 'abc', 'Process'); $cmd; exit \$LASTEXITCODE" >"$TMP/o" 2>&1; rc=$?
        out="$(tr -d '\r' <"$TMP/o")"; check env_value_ctl $m 1 "len 3"
    done
else
    BADV="$(printf 'a\xc3b')" timeout 60 "$K" run "$D/env_value.kry" >"$TMP/o" 2>&1; rc=$?
    out="$(tr -d '\r' <"$TMP/o")"; check env_value JIT 1 "len 4"
fi
[ "$fail" -eq 0 ] && echo "invalid-utf8-external pin: ok"
exit "$fail"
