#!/usr/bin/env bash
# Pin (finish item A4, walker residual): std::string chars / char_at / reverse / split(s, "") on text with a
# broken multibyte sequence used to group by the lead byte alone, swallowing the valid character after it
# (chars("a" + E2 82 + "b") was 2 elements, the second 3 bytes). std::utf8::step_at now treats a lead byte
# as a unit only when its whole sequence is present and well formed; otherwise the byte stands alone.
# Output must match tests/invalid_utf8_walker_pin/walkers.out on JIT and AOT.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
D="tests/invalid_utf8_walker_pin"
want="$(tr -d '\r' < "$D/walkers.out")"
fail=0
timeout 300 "$K" build --release "$D/walkers.kry" -o "$TMP/w.exe" >"$TMP/w.log" 2>&1 || { echo "  FAIL: AOT build"; tail -3 "$TMP/w.log"; exit 1; }
jit="$(timeout 60 "$K" run "$D/walkers.kry" 2>&1 | tr -d '\r')"
aot="$(timeout 60 "$TMP/w.exe" 2>&1 | tr -d '\r')"
for m in JIT AOT; do
    if [ $m = JIT ]; then out="$jit"; else out="$aot"; fi
    if [ "$out" = "$want" ]; then echo "  ok   walkers $m"; else
        echo "  FAIL: walkers $m"; printf '%s\n' "$out" | sed 's/^/    got: /'; fail=1; fi
done
[ "$fail" -eq 0 ] && echo "invalid-utf8-walker pin: ok"
exit "$fail"
