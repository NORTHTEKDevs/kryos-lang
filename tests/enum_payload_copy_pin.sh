#!/usr/bin/env bash
# Pin (finish item A20 follow-up 3): a struct / tuple moved or copied into an enum or Option payload is its
# own value. A later in-place write to the source local (`t.1[0] = 9`, `s.x = 5`, `s.arr[0] = 5`) must not
# show through the payload: enum ctor, Option.Some, ctor inside a fn, ctor through a fn arg, Option
# reassignment, struct payload, payload taken from a tuple field. tests/mem/enum_payload_copy.kry prints one
# line per case; every line must be "ok" and none may be missing, on JIT, Cranelift AOT and LLVM AOT. The three
# "known" lines (a parameter stored into a literal/payload) are the post-1.4 value-semantics aliasing item: they are
# printed, not failed; a "fixed-known" line means that item was fixed and this pin should be tightened.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
K="$(cd "$(dirname "$K")" && pwd -W 2>/dev/null || pwd)/$(basename "$K")"
PROBE="tests/mem/enum_payload_copy.kry"
WANT_OK=10
WANT_KNOWN=3
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
fail=0
"$K" build "$PROBE" -o "$TMP/cl.exe" >"$TMP/b1.log" 2>&1 && [ -f "$TMP/cl.exe" ] || { echo "enum-payload-copy: cranelift AOT build failed"; tail -5 "$TMP/b1.log"; exit 1; }
"$K" build --release "$PROBE" -o "$TMP/ll.exe" >"$TMP/b2.log" 2>&1 && [ -f "$TMP/ll.exe" ] || { echo "enum-payload-copy: llvm AOT build failed"; tail -5 "$TMP/b2.log"; exit 1; }
for leg in JIT CL LL; do
    case "$leg" in
        JIT) out="$(timeout 300 "$K" run "$PROBE" 2>&1)" ;;
        CL) out="$(timeout 300 "$TMP/cl.exe" 2>&1)" ;;
        LL) out="$(timeout 300 "$TMP/ll.exe" 2>&1)" ;;
    esac
    out="$(printf '%s' "$out" | tr -d '\r')"
    nok=$(printf '%s\n' "$out" | grep -c '^ok ')
    nknown=$(printf '%s\n' "$out" | grep -cE '^(known|fixed-known) ')
    printf '%s\n' "$out" | grep -E '^(known|fixed-known) ' | sed "s/^/    [$leg] /"
    if printf '%s\n' "$out" | grep -q '^BAD' || [ "$nok" -ne "$WANT_OK" ] || [ "$nknown" -ne "$WANT_KNOWN" ]; then
        echo "  FAIL: $leg ($nok ok, want $WANT_OK)"; printf '%s\n' "$out" | grep -vE '^(ok|known|fixed-known) ' | sed 's/^/    /'; fail=1
    else
        echo "  ok   $leg $nok/$WANT_OK"
    fi
done
[ "$fail" -eq 0 ] && echo "enum payload copy pin: ok"
exit "$fail"
