#!/usr/bin/env bash
# Pin (finish item A5, round 3b): an integer tuple moved into a tuple slot of the same shape at
# other integer widths (`(i32, i32)` into `(i64, i64)`: return, let, argument, struct field, enum /
# Option payload, map / array element, push, closure call, join, nested tuple, array of tuples,
# generic struct / enum instance) keeps its value on JIT and AOT, and a tuple element keeps its own
# declared width everywhere (arith.kry: u8 / i32 / u32 arithmetic through a tuple field and a generic
# instance wraps at the declared width). wide.kry: u64 above 2^63 into an i64 slot is a bit-cast,
# negative i8 / i16 / i32 sign-extend. Expected files are the value-semantic answers.
# Follow-up 3 (coerce_*.kry, num_tuple_width2_err/): one coercion step; every sink, every shape; narrow-literal E0111.
# Follow-up 4 (d1_*, f2_*, f3_*, f4_*, f5_*): a literal that does not fit a narrow operand widens arithmetic and
# comparison (D1) and the widened result is range-checked where it lands; u64 min/max with a literal first; container
# stores cut to the element width; LLVM min/max into a narrow slot; E0111 through block / if / match / generic call; i64.
# Follow-up (A5 residuals): narrowing a tuple truncates and re-extends at the move (narrow_*.kry), unsigned scalar
# widening zero-extends (uwiden.kry), unsigned arrays sort unsigned (usort.kry). Each fixture runs on the JIT,
# Cranelift AOT (`kryos build`, CL) and LLVM AOT (`kryos build --release`, LL).
# Follow-up 6 (fu6_*): constants fold EXACTLY (+ - * / % unary-, << >> & | ^, abs, min, max; truncating / and dividend-signed %),
# `x % 300` of a varying x is bounded by x; constant overflow, division by constant zero and bad shift amounts are E0115 (never
# wrapped); a value that fits 64 bits but not its slot is E0111; a closure result keeps its range through a generic call. An error
# fixture states its code in a `// expect: EXXXX` header (default E0111).
# Follow-up 7 (fu7_*): a constant operation is folded in the type the generated code computes it in. In a u64 context
# (u64 slot / parameter / return / field / element, a u64 operand or comparison) with no negated constant in it: checked u64,
# and the backends compute it as u64 (unsigned / % >>). Anywhere else: checked i64 (`1 << 63` is i64::MIN, `>>` arithmetic).
# Overflow, underflow, i64::MIN / -1, i64::MIN % -1, abs / negation of i64::MIN and shift amounts outside 0..=63 are E0115;
# a literal above i64::MAX in an i64 operation, and a result that does not fit its slot, are E0111.
# Follow-up 8 (fu8_*): a match guard is type-checked (undefined name E0102, non-bool E0100, the range and fold rules
# apply inside it); a top-level constant keeps its declared type where it is used; a constant argument of a generic `T`
# that the slot or another argument decides as u64 is folded as u64 and the call is instantiated at u64; a constant shift
# amount beside a u64 operand is folded as u64 (still 0..=63); `as u64` and intermediate u64 underflow stay E0115.
# Follow-up 9 (fu9_*): the u64 slot passes through nested generic calls at any depth; a top-level i64 / u64 constant used in
# arithmetic is folded and checked exactly in its declared type (K + 1 with K = u64 MAX, I + 1 with I = i64::MAX, Z - 1 with
# Z = 0 are E0115; K / 2, K % 10, K >> 60, K > 5, K - 1 keep their values); negating a constant u64 is E0115; a constant u8 /
# u16 / u32 shifted left past its width is E0115; a narrow integer compared with an out-of-range constant warns.
# Follow-up 10 (fu10_*): a narrow constant left shift fails only when it drops a set bit (the i64 rule: `(1 as i8) << 7` is -128,
# `(3 as i8) << 7` is E0115); chained constant shifts fold step by step; narrow constant `+ - *` is checked in its type
# (`(255 as u8) + 1`, top-level `B: u8 = 200` then `B + 100` are E0115, in-range results keep their value); the declared u64 slot
# reaches generic calls in every position that expects one (tail, return, argument, field, assignment, +=, element, operand).
# Follow-up 11 (fu11_*): a literal is typed from its own value: above i64::MAX it is a u64 wherever it appears (generic T,
# Option.Some(id(MAX)), a closure -> u64, `k < id(MAX)`, `MAX - B` with B: u8 all work; an unannotated `let a = MAX / 2` is a u64
# value; MAX + 1 is E0115); in an i64 or narrower slot it is a type mismatch (E0111), above u64::MAX a parse error (E0009). A negative
# literal cast (`-127 as i8` is `-(127 as i8)`) is a narrow constant (`(-127 as i8) - 2`, `(-2 as i8) << 7` are E0115, in-range
# results fold); negating the MIN of i8 / i16 / i32 / i64 is E0115; constant casts still truncate (`(-129 as i8)` is 127).
# Follow-up 12 (fu12_*): an unannotated generic constructor takes its type parameter from a literal above i64::MAX like
# `id(MAX)` does (Option.Some, Result.Ok / Err, a user generic enum, a generic struct literal, nested forms, `Some(x)`,
# `E::V(x)`): match, `/`, `%`, `>` and printing see a u64 (the checker exports the let type, the MIR no longer reads the
# literal as i64); a for-range with a u64 bound (literal or variable, start above i64::MAX, `..=`) compares unsigned and
# its loop variable is a u64; i64 ranges are unchanged. Red on kryos-a5v12pre.exe: 9 of 9 rows FAIL (.scratch-a5/red12.txt).
# Follow-up 13 (fu13_*): an inclusive `..=` range ends when the index equals the end (tested after the body and on `continue`,
# before the increment), so a range ending at u64::MAX or i64::MAX terminates; lo > hi (range signedness) runs zero times;
# `..` ranges are unchanged. Red on kryos-a5v13pre.exe (.scratch-a5/red13.txt).
# Follow-up 14 (fu14_*): the MIR takes the checker's type for every unannotated `let` (an integer other than u64 stays with
# the MIR's D1 inference), so a generic method return bound to u64 (`Box { v: MAX }.get()`, through two layers, a method
# calling a method) and a call used inline (`b.get() / 2`) are u64; array elements, `if` arms and `match` arms join at the
# widest literal type (`[5, MAX]`, `if c { 5 } else { MAX }`, nested arrays, arrays of Option); a negative constant joined with
# a literal above i64::MAX, and a minus on a literal above 9223372036854775808, are E0111 (`-9223372036854775808` is i64::MIN,
# parens do not matter: the AST has none); an LLVM closure taking an enum (`Option`) parameter gets the enum by value from its
# thunk. Red on kryos-a5v14pre.exe (.scratch-a5/red14.txt).
# Follow-up 16 (fu16_*): an if / block / match whose every result is literal-only is a literal element (one shared helper,
# kryos_ast::is_int_literal_like); a mixed-integer array reports one E0100 (`// expect-count: N` pins the count).
# Follow-up 17 (fu17_*): if / match joins are order-independent like arrays (kryos_ast::typed_join_part in checker and MIR):
# literal-only branches take the typed branch's type and must fit it (E0111); two typed integer branches is E0100, once.
# Follow-up 18 (fu18_*): a trailing if-else statement is its block's value expression (Stmt::as_value_if_expr), typed
# by the same join at any depth: nested if / match branches, let-initialiser blocks, fn bodies and closures.
# The implicit tail of a fn body is checked against the return type like `return` (fu18_implicit_ret_*, fu18_f64_tail_ret),
# and an LLVM switch on an unsigned narrow subject zero-extends it (fu18_match_narrow_lit).
# Follow-up 15 (fu15_*): every module has its own file id in its spans, and the empty-array / block `let` exports are under
# the same collision rule as the others (fu15_span_*, generated at the stdlib's real offsets); a module-level unannotated
# `let` takes the checker's type (joins at the widest literal); array element typing is order-independent (literals take
# the typed elements' type and must fit it, two different typed integer elements without an annotation are E0100).
# Red on kryos-a5v15pre.exe (.scratch-a5/red15.txt).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
fail=0
for f in tests/num_tuple_width2/${ONLY:-}*.kry; do
    [ -f "$f" ] || continue
    name="$(basename "$f" .kry)"
    want="$(tr -d '\r' < "tests/num_tuple_width2/$name.out")"
    # (the always-true / always-false comparison warning of follow-up 9 goes to stderr; it is not program output)
    jit="$(timeout 120 "$K" run "$f" 2>&1 | tr -d '\r' | sed 's/\x1b\[[0-9;]*m//g' | sed '/^warning: \(this comparison is always\|more always-true\)/,/^  = note:/d')"
    if [ "$jit" = "$want" ]; then echo "  ok   $name JIT"; else
        echo "  FAIL: $name JIT"; printf '%s\n' "$jit" | sed 's/^/    got: /' | head -20; fail=1; fi
    for leg in CL LL; do
        if [ "$leg" = CL ]; then bflag=""; else bflag="--release"; fi
        if timeout 300 "$K" build $bflag "$f" -o "$TMP/$name.$leg.exe" >"$TMP/$name.$leg.log" 2>&1; then
            aot="$(timeout 120 "$TMP/$name.$leg.exe" 2>&1 | tr -d '\r')"
            if [ "$aot" = "$want" ]; then echo "  ok   $name $leg"; else
                echo "  FAIL: $name $leg"; printf '%s\n' "$aot" | sed 's/^/    got: /' | head -20; fail=1; fi
        else echo "  FAIL: $name $leg build"; head -4 "$TMP/$name.$leg.log"; fail=1; fi
    done
done
# An out-of-range integer literal in a narrower typed slot is a compile error (E0111) in every
# position (tuple element, struct field, return, array / map element, argument, payload, binop
# operand, negative into unsigned); `as` is the explicit truncation route.
for f in tests/num_tuple_width2_err/${ONLY:-}*.kry; do
    [ -f "$f" ] || continue
    name="$(basename "$f" .kry)"
    # The expected code is the `// expect: EXXXX` header of the fixture (default E0111).
    code="$(sed -n 's|^// expect: \(E[0-9]*\).*|\1|p' "$f" | head -1 | tr -d '\r')"; code="${code:-E0111}"
    out="$(timeout 120 "$K" check "$f" 2>&1 | tr -d '\r')"; rc=$?
    if printf '%s' "$out" | grep -q "$code" && { [ "$code" != E0111 ] || printf '%s' "$out" | grep -q 'out of range'; }; then echo "  ok   $name $code check"; else
        echo "  FAIL: $name expected $code from check"; printf '%s\n' "$out" | sed 's/^/    got: /' | head -6; fail=1; fi
    # An optional `// expect-msg: REGEX` header pins the wording of the diagnostic (follow-up 8, E0115 names its step).
    msg="$(sed -n 's|^// expect-msg: \(.*\)$|\1|p' "$f" | head -1 | tr -d '\r')"
    if [ -n "$msg" ]; then
        if printf '%s' "$out" | sed 's/\x1b\[[0-9;]*m//g' | grep -qE -- "$msg"; then echo "  ok   $name message"; else
            echo "  FAIL: $name message does not match: $msg"; printf '%s\n' "$out" | sed 's/^/    got: /' | head -6; fail=1; fi
    fi
    # An optional `// expect-count: N` header pins how many `error[CODE]` lines check prints (follow-up 16, no duplicates).
    want="$(sed -n 's|^// expect-count: \([0-9]*\).*|\1|p' "$f" | head -1 | tr -d '\r')"
    if [ -n "$want" ]; then
        got="$(printf '%s' "$out" | sed 's/\x1b\[[0-9;]*m//g' | grep -c "^error\[$code\]")"
        if [ "$got" = "$want" ]; then echo "  ok   $name count $want"; else
            echo "  FAIL: $name expected $want $code diagnostics, got $got"; fail=1; fi
    fi
    if timeout 120 "$K" build "$f" -o "$TMP/$name.err.exe" >"$TMP/$name.err.log" 2>&1; then
        echo "  FAIL: $name build succeeded, expected $code"; fail=1
    elif grep -q "$code" "$TMP/$name.err.log"; then echo "  ok   $name $code build"; else
        echo "  FAIL: $name build failed without $code"; head -4 "$TMP/$name.err.log"; fail=1; fi
done
# Follow-up 5 (range rule): ONE recursive range rule judges every integer-typed expression against its
# slot (nested if / block / match, long else-if chains, chained arithmetic, generic passthrough through
# containers). num_tuple_width2_err/r1_* .. r5_* are E0111; r5_* is the one comparison error (a literal no
# 64-bit type can hold). Too-deep or very long forms are never skipped. The *_check fixtures are in-range
# shapes that are too long for the JIT / AOT to run in reasonable time (the else-if lowering is exponential
# in a later phase): they must pass `kryos check`.
for f in tests/num_tuple_width2_check/${ONLY:-}*.kry; do
    [ -f "$f" ] || continue
    name="$(basename "$f" .kry)"
    out="$(timeout 120 "$K" check "$f" 2>&1)"; rc=$?
    if [ "$rc" -eq 0 ] && ! printf '%s' "$out" | grep -q 'error'; then echo "  ok   $name check"; else
        echo "  FAIL: $name expected a clean check"; printf '%s
' "$out" | sed 's/^/    got: /' | head -6; fail=1; fi
done
# Past the parser's nesting caps (E0010) or the checker's: a literal range is NEVER skipped (no fail-open cutoff):
# every deep fixture must be a compile error (E0111 from the range rule, or E0010 from the parser), no panic,
# no stack overflow, and `kryos build` must fail too.
for f in tests/num_tuple_width2_deep/${ONLY:-}*.kry; do
    [ -f "$f" ] || continue
    name="$(basename "$f" .kry)"
    out="$(timeout 120 "$K" check "$f" 2>&1)"; rc=$?
    if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -qE 'E0111|E0010' && ! printf '%s' "$out" | grep -qiE 'panicked|overflowed its stack'; then echo "  ok   $name rejected"; else
        echo "  FAIL: $name expected E0111 or E0010 (rc=$rc)"; printf '%s
' "$out" | sed 's/^/    got: /' | head -6; fail=1; fi
    if timeout 120 "$K" build "$f" -o "$TMP/$name.deep.exe" >"$TMP/$name.deep.log" 2>&1; then
        echo "  FAIL: $name build succeeded, expected an error"; fail=1
    else echo "  ok   $name build rejected"; fi
done
# Follow-up 9: a narrow integer compared with a constant outside its range (`x < 300`, `y == 3000000000`) is a
# warning (the widened comparison is the same for every value), never silent: the fixture names it in `// expect-warn:`.
for f in tests/num_tuple_width2_warn/${ONLY:-}*.kry; do
    [ -f "$f" ] || continue
    name="$(basename "$f" .kry)"
    pat="$(sed -n 's|^// expect-warn: \(.*\)$|\1|p' "$f" | head -1 | tr -d '\r')"
    out="$(timeout 120 "$K" check "$f" 2>&1 | tr -d '\r' | sed 's/\x1b\[[0-9;]*m//g')"
    if printf '%s' "$out" | grep -qE -- "warning: this comparison is $pat" && printf '%s' "$out" | grep -q 'check passed'; then echo "  ok   $name warning"; else
        echo "  FAIL: $name expected a warning matching: $pat"; printf '%s\n' "$out" | sed 's/^/    got: /' | head -6; fail=1; fi
done
# Follow-up 15: every module has its own file id in its source positions, so a `let` in the user's file that sits at
# the same byte offsets as a `let` in a reachable stdlib function keeps its own type (it was exported as neither, or as the
# stdlib one: a `str` typed `[i64]` segfaulted). The probe is generated against the stdlib in use: the user `let` is padded
# to the stdlib `let`'s offset and length. Each case runs on the JIT, Cranelift AOT and LLVM AOT.
span_case() { # name module import call-line needle user-name user-rhs use-line expected
    local name="$1" mod="$2" imp="$3" call="$4" needle="$5" uname="$6" urhs="$7" use="$8" want="$9"
    local src="$KRYOS_STDLIB_DIR/$mod.kry" off line head pad body f="$TMP/$name.kry"
    off="$(LC_ALL=C grep -boF -- "$needle" "$src" | head -1 | cut -d: -f1)"
    if [ -z "$off" ]; then echo "  FAIL: $name needle not found in $mod.kry"; fail=1; return; fi
    line="$(tail -c +$((off + 1)) "$src" | head -1 | tr -d '\r')"
    head=$'use std::'"$mod::{$imp}"$'\nfn main() {\n    '"$call"$'\n    // '
    body="$uname = $urhs"
    pad=$(( off - $(LC_ALL=C; echo ${#head}) - 1 )); local gap=$(( ${#line} - ${#body} ))
    if [ "$pad" -lt 0 ] || [ "$gap" -lt 0 ]; then echo "  FAIL: $name cannot align (pad=$pad gap=$gap)"; fail=1; return; fi
    { printf '%s' "$head"; printf '%*s' "$pad" ''; printf '\n%s%*s = %s\n    %s\n}\n' "$uname" "$gap" '' "$urhs" "$use"; } > "$f"
    local got
    got="$(timeout 120 "$K" run "$f" 2>&1 | tr -d '\r')"
    if [ "$got" = "$want" ]; then echo "  ok   $name JIT"; else echo "  FAIL: $name JIT"; printf '%s\n' "$got" | sed 's/^/    got: /' | head -6; fail=1; fi
    for leg in CL LL; do
        if [ "$leg" = CL ]; then bflag=""; else bflag="--release"; fi
        if timeout 300 "$K" build $bflag "$f" -o "$TMP/$name.$leg.exe" >"$TMP/$name.$leg.log" 2>&1; then
            got="$(timeout 120 "$TMP/$name.$leg.exe" 2>&1 | tr -d '\r')"
            if [ "$got" = "$want" ]; then echo "  ok   $name $leg"; else echo "  FAIL: $name $leg"; printf '%s\n' "$got" | sed 's/^/    got: /' | head -6; fail=1; fi
        else echo "  FAIL: $name $leg build"; head -4 "$TMP/$name.$leg.log"; fail=1; fi
    done
}
if [ -z "${ONLY:-}" ] || [ "${ONLY:-}" = fu15_span ]; then
    span_case fu15_span_lcm math lcm 'println("{lcm(4, 6)}")' 'let absa = if a < 0' 'let a' '[5, 18446744073709551615]' \
        'println("{a[1]} {a[1] / 2}")' $'12\n18446744073709551615 9223372036854775807'
    span_case fu15_span_range_str iter range 'println("{len(range(0, 3))}")' 'let mut result = []' 'let s' '"hi"' \
        'println("{s} {len(s)}")' $'3\nhi 2'
    span_case fu15_span_empty_array math lcm 'println("{lcm(4, 6)}")' 'let absa = if a < 0' 'let mut e' '[]' \
        'e.push("x")
    println("{e[0]} {len(e)}")' $'12\nx 1'
fi
# Follow-up 8: `kryos explain E0115` resolves (it was written but never registered) and names the fixes.
if [ -z "${ONLY:-}" ] || [ "${ONLY:-}" = explain ]; then
    ex="$("$K" explain E0115 2>&1 | tr -d '\r')"
    if printf '%s' "$ex" | grep -q '^E0115:' && printf '%s' "$ex" | grep -q 'wrapping_mul'; then echo "  ok   kryos explain E0115"; else
        echo "  FAIL: kryos explain E0115 does not resolve"; printf '%s\n' "$ex" | head -2 | sed 's/^/    got: /'; fail=1; fi
fi
[ "$fail" -eq 0 ] && echo "num-tuple-width pin2: ok" || echo "num-tuple-width pin2: FAIL"
exit "$fail"
