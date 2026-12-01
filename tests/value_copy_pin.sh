#!/usr/bin/env bash
# Pin (finish item A20 family, language-wide): a struct / tuple / array value bound to another
# holder is independent of its source when either side is written, on both backends: a struct copy
# holding an array of structs (`let mut b2 = b; b2.pts[0].x = 55`), an array of structs, nested
# arrays and structs in arrays, a struct copy held in a tuple, a whole-struct reassignment
# (`s5 = a; s5.x = 33`, JIT), an immutable array or array-of-structs binding of a source written
# afterwards (`let ib = ia; ia[0] = 50`). Program 1: a tuple / struct / array reassigned from a call
# that reads the old value (`a = bump(a)`: the JIT released the old tuple before the call, "array
# index out of bounds"; AOT `m = idn(m)` too). Expected outputs are the value-semantic answers.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
fail=0
for f in tests/value_copy_pin_*.kry; do
    i="${f#tests/value_copy_pin_}"; i="${i%.kry}"
    want="$(tr -d '\r' < "tests/value_copy_pin_$i.out")"
    jit="$(timeout 120 "$K" run "$f" 2>&1 | tr -d '\r')"
    if [ "$jit" = "$want" ]; then echo "  ok   value copy $i JIT"; else
        echo "  FAIL: value copy $i JIT"; diff <(printf '%s\n' "$want") <(printf '%s\n' "$jit") | sed 's/^/    /' | head -16; fail=1; fi
    if timeout 300 "$K" build --release "$f" -o "$TMP/p$i.exe" >"$TMP/b$i.log" 2>&1; then
        aot="$(timeout 60 "$TMP/p$i.exe" 2>&1 | tr -d '\r')"
        if [ "$aot" = "$want" ]; then echo "  ok   value copy $i AOT"; else
            echo "  FAIL: value copy $i AOT"; diff <(printf '%s\n' "$want") <(printf '%s\n' "$aot") | sed 's/^/    /' | head -16; fail=1; fi
    else echo "  FAIL: AOT build $i"; tail -5 "$TMP/b$i.log"; fail=1; fi
done
[ "$fail" -eq 0 ] && echo "value copy pin: ok"
exit "$fail"
