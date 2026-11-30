#!/usr/bin/env bash
# Pin (finish item A4, round 8): json_parse decodes a \uD83D\uDE00 surrogate-pair escape to the one
# scalar U+1F600 (UTF-8 F0 9F 98 80: len 4, unit 128512 then three continuation -1s, the byte_at unit model), keeps a BMP escape exact, and keeps every unpaired surrogate
# (lone high, lone low, high + non-low, reversed pair) a parse error (json_type "null"), never a wrong value.
# Each input runs on JIT and AOT.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
D="tests/json_surrogate_pin"
fail=0
timeout 300 "$K" build --release "$D/parse.kry" -o "$TMP/parse.exe" >"$TMP/b.log" 2>&1 || { echo "  FAIL: AOT build"; tail -3 "$TMP/b.log"; fail=1; }
check() { # <name> <json text> <want>
    for m in JIT AOT; do
        if [ $m = JIT ]; then cmd=("$K" run "$D/parse.kry"); else cmd=("$TMP/parse.exe"); fi
        out="$(PIN_JSON="$2" timeout 60 "${cmd[@]}" 2>&1 | tr -d '\r')"
        if [ "$out" = "$3" ]; then echo "  ok   $1 $m"; else echo "  FAIL: $1 $m"; printf '    want: %s\n    got:  %s\n' "$3" "$out" | head -6; fail=1; fi
    done
}
# a raw (unescaped) multibyte character keeps its UTF-8 bytes (it used to be widened byte by byte to Latin-1)
timeout 300 "$K" build --release "$D/raw.kry" -o "$TMP/raw.exe" >"$TMP/b2.log" 2>&1 || { echo "  FAIL: AOT build raw"; tail -3 "$TMP/b2.log"; fail=1; }
for m in JIT AOT; do
    if [ $m = JIT ]; then cmd=("$K" run "$D/raw.kry"); else cmd=("$TMP/raw.exe"); fi
    out="$(timeout 60 "${cmd[@]}" 2>&1 | tr -d '')"
    if [ "$out" = "len 5 unit3 233" ]; then echo "  ok   raw_utf8 $m"; else echo "  FAIL: raw_utf8 $m"; printf '    want: len 5 unit3 233
    got:  %s
' "$out"; fail=1; fi
done
check pair      '"\ud83d\ude00"'   'string len 4 units 128512 -1 -1 -1'
check pair_up   '"\uD83D\uDE00"'   'string len 4 units 128512 -1 -1 -1'
check pair_ctx  '"a\ud83d\ude00b"' 'string len 6 units 97 128512 98 -1 -1 -1'
check bmp       '"\u00e9"'         'string len 2 units 233 -1'
check lone_high '"\ud800"'         'type null'
check lone_low  '"\ude00"'         'type null'
check high_text '"\ud83dx"'        'type null'
check high_bmp  '"\ud83d\u0041"'   'type null'
check reversed  '"\ude00\ud83d"'   'type null'
[ "$fail" -eq 0 ] && echo "json-surrogate pin: ok"
exit "$fail"
