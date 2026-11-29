#!/usr/bin/env bash
# Pin (finish item A4, fuzzy/bytes residual): std::fuzzy levenshtein / jaro / jaro_winkler / closest used a
# private lead-byte-only decoder and, on invalid UTF-8, returned a byte-length delta (two different invalid
# strings had distance 0). They now walk with std::utf8::step_at; a byte outside any well-formed sequence gets
# its own code (unit_code), so it never equals a real character (lone 0xC3 vs U+00C3). std::utf8::is_valid and
# step_at share one RFC 3629 rule (overlong, surrogate, > U+10FFFF, truncated are invalid).
# Output must match tests/invalid_utf8_fuzzy_pin/fuzzy.out on JIT and AOT.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
D="tests/invalid_utf8_fuzzy_pin"
want="$(tr -d '\r' < "$D/fuzzy.out")"
fail=0
timeout 300 "$K" build --release "$D/fuzzy.kry" -o "$TMP/w.exe" >"$TMP/w.log" 2>&1 || { echo "  FAIL: AOT build"; tail -3 "$TMP/w.log"; exit 1; }
jit="$(timeout 60 "$K" run "$D/fuzzy.kry" 2>&1 | tr -d '\r')"
aot="$(timeout 60 "$TMP/w.exe" 2>&1 | tr -d '\r')"
for m in JIT AOT; do
    if [ $m = JIT ]; then out="$jit"; else out="$aot"; fi
    if [ "$out" = "$want" ]; then echo "  ok   fuzzy $m"; else
        echo "  FAIL: fuzzy $m"; printf '%s\n' "$out" | sed 's/^/    got: /'; fail=1; fi
done
# ws_encode_text(invalid UTF-8) must panic (rc != 0, message), after the two earlier lines are printed
timeout 300 "$K" build --release "$D/ws_text.kry" -o "$TMP/ws.exe" >"$TMP/ws.log" 2>&1 || { echo "  FAIL: AOT build ws_text"; tail -3 "$TMP/ws.log"; exit 1; }
for m in JIT AOT; do
    if [ $m = JIT ]; then out="$(timeout 60 "$K" run "$D/ws_text.kry" 2>"$TMP/e.txt" | tr -d '')"; rc=${PIPESTATUS[0]}
    else out="$(timeout 60 "$TMP/ws.exe" 2>"$TMP/e.txt" | tr -d '')"; rc=${PIPESTATUS[0]}; fi
    if [ "$out" = "$(printf 'bin 5
ok 7')" ] && grep -q "requires valid UTF-8" "$TMP/e.txt"; then echo "  ok   ws_text $m"; else
        echo "  FAIL: ws_text $m rc=$rc"; printf '%s
' "$out" | sed 's/^/    got: /'; fail=1; fi
done
[ "$fail" -eq 0 ] && echo "invalid-utf8-fuzzy pin: ok"
exit "$fail"
