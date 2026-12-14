#!/usr/bin/env bash
# Pin (finish item A20): a tuple is a VALUE on both backends. A copy of a tuple (`let mut u = t`,
# `u = t`, an element / field / map / global read, `push(a, t)`, `S { p: t }`, `m[k] = t`, a struct
# or array copy holding one) must not change when another holder writes through a tuple projection
# (`u.0 = v`, `s.p.0 = v`, `arr[i].0 = v`, `m[k].1.0 = v`, `G.0 = v`, `u.0.x = v`, `u.0.arr[i] = v`,
# `push(u.0.arr, v)`), and vice versa. Programs 0..N: 0 is the finish-line program, the rest are the
# shapes four earlier fixes and their verifiers recorded; 13 is the round-5 verifier's residuals (a
# struct leaving a tuple through a method that writes `self`, a by-value argument the callee writes,
# an immutable binding written through, a guarded match arm). Each expected output is the
# value-semantic answer, checked on the JIT (`kryos run`) and the AOT (`kryos build --release`).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
fail=0
for f in tests/tuple_value_pin_*.kry; do
    i="${f#tests/tuple_value_pin_}"; i="${i%.kry}"
    want="$(tr -d '\r' < "tests/tuple_value_pin_$i.out")"
    jit="$(timeout 120 "$K" run "$f" 2>&1 | tr -d '\r')"
    if [ "$jit" = "$want" ]; then echo "  ok   tuple value $i JIT"; else
        echo "  FAIL: tuple value $i JIT"; diff <(printf '%s\n' "$want") <(printf '%s\n' "$jit") | sed 's/^/    /' | head -16; fail=1; fi
    if timeout 300 "$K" build --release "$f" -o "$TMP/p$i.exe" >"$TMP/b$i.log" 2>&1; then
        aot="$(timeout 60 "$TMP/p$i.exe" 2>&1 | tr -d '\r')"
        if [ "$aot" = "$want" ]; then echo "  ok   tuple value $i AOT"; else
            echo "  FAIL: tuple value $i AOT"; diff <(printf '%s\n' "$want") <(printf '%s\n' "$aot") | sed 's/^/    /' | head -16; fail=1; fi
    else echo "  FAIL: AOT build $i"; tail -5 "$TMP/b$i.log"; fail=1; fi
done
[ "$fail" -eq 0 ] && echo "tuple value pin: ok"
exit "$fail"
