#!/usr/bin/env bash
# Diagnostics gate: error-message/error-code quality regressions.
#
# Kryos is evaluated by people writing real programs for the first time; a
# confusing or cascading diagnostic on a common mistake is a real defect even
# when the compiler correctly rejects the program. This gate pins down two
# concrete cascade fixes (an already-reported error must not cascade into a
# wall of unrelated noise) plus the presence of error codes that used to be
# silently missing (so `kryos explain <code>` has something to explain).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="compiler/target/release/kryos.exe"; [ -x "$K" ] || K="compiler/target/release/kryos"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
fail=0

# 1. A `[dyn Trait]` array (rejected with E0110) must not ALSO poison a
#    later use of the array (`for h in handlers { h.handle() }`) into a
#    second, unrelated "no method `handle` found for type `i64`" error --
#    the for-loop's element type must inherit the Error poison, not default
#    to i64.
cat > "$TMP/dyn_container_use.kry" <<'KRY'
trait Handler {
    fn handle(self: Self) -> str
}
struct A {}
impl Handler for A {
    fn handle(self: A) -> str { return "a" }
}
struct B {}
impl Handler for B {
    fn handle(self: B) -> str { return "b" }
}
fn main() {
    let handlers: [dyn Handler] = [A{}, B{}]
    for h in handlers {
        println(h.handle())
    }
}
KRY
out="$("$K" check "$TMP/dyn_container_use.kry" 2>&1)"
err_count=$(grep -c 'error\[E[0-9]' <<<"$out")
if [ "$err_count" -eq 1 ] && grep -q "E0110" <<<"$out" && ! grep -q "no method \`handle\`" <<<"$out"; then
    echo "  ok   dyn-container array use doesn't cascade into a bogus E0107"
else
    echo "  FAIL: expected exactly 1 error (E0110), got:"; echo "$out" | sed 's/^/    /'; fail=1
fi

# 2. A reserved keyword used as a name (`let match: i64 = 5`), then
#    referenced later in expression position (`to_string(match)`), must
#    produce the ONE root-cause error plus the one legitimate follow-on
#    error (bare `match` can't start an expression) -- not a wall of
#    "unexpected end of file" errors from the match-expression parser
#    consuming real closing delimiters it doesn't own.
cat > "$TMP/reserved_word.kry" <<'KRY'
fn main() {
    let match: i64 = 5
    println(to_string(match))
}
KRY
out="$("$K" check "$TMP/reserved_word.kry" 2>&1)"
err_count=$(grep -c 'error\[E[0-9]' <<<"$out")
if [ "$err_count" -le 2 ] && grep -q "reserved keyword 'match' cannot be used as a name" <<<"$out" \
   && ! grep -q "end of file" <<<"$out"; then
    echo "  ok   reserved-keyword-as-name doesn't cascade to end-of-file noise ($err_count errors)"
else
    echo "  FAIL: expected <=2 errors, no EOF cascade, got:"; echo "$out" | sed 's/^/    /'; fail=1
fi

# 3. Every diagnostic below must carry an explainable error code (used to be
#    silently code-less, so `kryos explain` had nothing to look up).
cat > "$TMP/semicolon.kry" <<'KRY'
fn main() {
    let x: i64 = 5;
    println(to_string(x))
}
KRY
out="$("$K" check "$TMP/semicolon.kry" 2>&1)"
if grep -q "error\[E0009\]" <<<"$out"; then
    echo "  ok   semicolon error carries E0009"
else
    echo "  FAIL: semicolon error missing a code:"; echo "$out" | sed 's/^/    /'; fail=1
fi

cat > "$TMP/unterminated.kry" <<'KRY'
fn main() {
    let json: str = "{\"a\":1}"
    println(json)
}
KRY
out="$("$K" check "$TMP/unterminated.kry" 2>&1)"
if grep -q "error\[E0009\]" <<<"$out"; then
    echo "  ok   unterminated-string error carries E0009"
else
    echo "  FAIL: unterminated-string error missing a code:"; echo "$out" | sed 's/^/    /'; fail=1
fi

cat > "$TMP/dup_import.kry" <<'KRY'
use std::csv::{parse}
use std::json::{parse}
fn main() { println("x") }
KRY
out="$("$K" check "$TMP/dup_import.kry" 2>&1)"
if grep -q "error\[E0205\]" <<<"$out"; then
    echo "  ok   duplicate-import error carries E0205"
else
    echo "  FAIL: duplicate-import error missing E0205:"; echo "$out" | sed 's/^/    /'; fail=1
fi

cat > "$TMP/unknown_export.kry" <<'KRY'
use std::string::{capitalize_words}
fn main() { println(capitalize_words("hi")) }
KRY
out="$("$K" check "$TMP/unknown_export.kry" 2>&1)"
if grep -q "error\[E0204\]" <<<"$out"; then
    echo "  ok   unknown-export error carries E0204"
else
    echo "  FAIL: unknown-export error missing E0204:"; echo "$out" | sed 's/^/    /'; fail=1
fi

# 4. `kryos explain` must actually resolve the new codes end to end.
for code in E0204 E0205; do
    if "$K" explain "$code" 2>&1 | grep -q "^$code:"; then
        echo "  ok   kryos explain $code resolves"
    else
        echo "  FAIL: kryos explain $code did not resolve"; fail=1
    fi
done

# 5. Non-regression: legitimate match expressions (multi-arm, or-patterns,
#    enum payloads) must still compile and run correctly after the
#    match-scrutinee-failure early-bailout change.
cat > "$TMP/sanity_match.kry" <<'KRY'
enum Shape {
    Circle(f64),
    Rect(f64, f64),
    Empty,
}
fn area(s: Shape) -> f64 {
    match s {
        Circle(r)  => return 3.14159 * r * r,
        Rect(w, h) => return w * h,
        Empty      => return 0.0,
    }
}
fn main() {
    println(to_string(area(Shape.Circle(2.0))))
    match 5 {
        1 | 2 | 3 => println("low"),
        _ => println("high"),
    }
}
KRY
out="$("$K" run "$TMP/sanity_match.kry" 2>&1)"
if [ "$out" = "$(printf '12.56636\nhigh')" ]; then
    echo "  ok   ordinary match expressions still compile and run correctly"
else
    echo "  FAIL: match sanity check regressed:"; echo "$out" | sed 's/^/    /'; fail=1
fi

# 6. A stray token at block-statement level that `parse_primary`'s
#    unexpected-token fallback deliberately does not consume (a bare `,`,
#    or a misplaced `)`/`]`/`}` with no enclosing call/array/struct-literal
#    to eat it) must be REJECTED with a diagnostic, not hang the parser
#    forever. `parse_module` already has a no-progress guard for the exact
#    same class at the top-level-declaration loop (comment there cites a
#    fuzzer-found 2-byte input, "}:"); `parse_block_stmts` lacked the
#    equivalent guard one level down the grammar -- any complete statement
#    followed by a stray `,` (e.g. `map<str, i64>` mistyped as a value
#    expression, or a plain trailing comma) hung `kryos check`/`run`/`build`
#    indefinitely with ZERO output, unkillable except by the OS. Bounded
#    with `timeout` since a `conf_*.kry` conformance test can't express
#    "must not hang" (matches the `docs_status_gate`/`utf8_invalid_string_gate`
#    precedent for assertions a normal exit-0 conformance file can't make).
cat > "$TMP/stray_comma.kry" <<'KRY'
fn main() {
    let x = 5
    ,
    println(to_string(x))
}
KRY
if command -v timeout >/dev/null 2>&1; then
    out="$(timeout 10 "$K" check "$TMP/stray_comma.kry" 2>&1)"
    rc=$?
    if [ "$rc" -eq 124 ]; then
        echo "  FAIL: stray trailing comma HANGS kryos check (timed out after 10s)"; fail=1
    elif grep -q "unexpected token ','" <<<"$out"; then
        echo "  ok   stray trailing comma is rejected promptly (rc=$rc), no hang"
    else
        echo "  FAIL: stray comma didn't hang but also didn't get the expected diagnostic:"
        echo "$out" | sed 's/^/    /'; fail=1
    fi
else
    echo "  skip stray-comma-hang check (no 'timeout' command available)"
fi

# 7. LEDGER item 9 (the `||`-continuation trap, CLAUDE.md hard rule 1): the
#    parser has no newline awareness, so a fresh line starting with `||`
#    silently continues the PREVIOUS statement's expression as boolean-or
#    instead of starting a new statement (e.g. an empty-param closure
#    literal) -- a SILENT WRONG VALUE with no diagnostic. W0001 now detects
#    the dangerous shape (first `||` in the expression, right after a
#    newline) without changing the merge behavior itself (backward compat:
#    the value stays whatever the merge produces). Three shapes, all real:
#    (a) the true bug MUST warn, (b) an established multi-line boolean-or
#    CHAIN (`is_digit`-style, `||` already used earlier in the SAME
#    statement) must NOT warn -- shipped in this repo's own
#    examples/real/*.kry, (c) a multi-line bitwise-or BIT-PACKING chain
#    (single `|`, not `||`) must NOT warn -- shipped in
#    examples/cdp_bot.kry and examples/websocket_client.kry; single `|` is
#    deliberately OUT of scope for W0001 (see the parser's own comment at
#    the warning site) because that exact "first occurrence, newline-led"
#    shape is common and legitimate for bit-packing, unlike `||`.
cat > "$TMP/pipe_pipe_trap.kry" <<'KRY'
fn main() {
    let a: bool = false
    let b: bool = true
    let c: bool = a
    || b
    println(to_string(c))
}
KRY
out="$("$K" run "$TMP/pipe_pipe_trap.kry" 2>&1)"
if grep -q "warning\[W0001\]" <<<"$out" && grep -q "^true$" <<<"$out"; then
    echo "  ok   newline-led first-occurrence \`||\` warns (W0001) AND the documented merge behavior (c=true) is unchanged"
else
    echo "  FAIL: expected a W0001 warning plus unchanged merge output 'true':"; echo "$out" | sed 's/^/    /'; fail=1
fi

cat > "$TMP/pipe_pipe_chain_ok.kry" <<'KRY'
fn is_digit(c: str) -> bool {
    return c == "0" || c == "1" || c == "2" || c == "3" || c == "4"
        || c == "5" || c == "6" || c == "7" || c == "8" || c == "9"
}
fn main() {
    println(to_string(is_digit("5")))
}
KRY
out="$("$K" check "$TMP/pipe_pipe_chain_ok.kry" 2>&1)"
if ! grep -q "W0001" <<<"$out"; then
    echo "  ok   an established multi-line \`||\` chain (is_digit-style) does not false-positive"
else
    echo "  FAIL: legitimate multi-line boolean-or chain triggered W0001:"; echo "$out" | sed 's/^/    /'; fail=1
fi

cat > "$TMP/pipe_bitpack_ok.kry" <<'KRY'
fn pack(a: i64, b: i64, c: i64, d: i64) -> i64 {
    let v = (a << 24)
        | (b << 16)
        | (c << 8)
        | d
    return v
}
fn main() {
    println(to_string(pack(1, 2, 3, 4)))
}
KRY
out="$("$K" check "$TMP/pipe_bitpack_ok.kry" 2>&1)"
if ! grep -q "W0001" <<<"$out"; then
    echo "  ok   a multi-line single-\`|\` bitwise-or bit-packing chain does not false-positive"
else
    echo "  FAIL: legitimate multi-line bitwise-or chain triggered W0001:"; echo "$out" | sed 's/^/    /'; fail=1
fi

if "$K" explain W0001 2>&1 | grep -q "^W0001:"; then
    echo "  ok   kryos explain W0001 resolves"
else
    echo "  FAIL: kryos explain W0001 did not resolve"; fail=1
fi

# 7b. W0001 EXTENSION (this wave): the SAME first-occurrence-after-a-newline
#     heuristic applied above to `||` now ALSO covers `-`, `[`, and `(` --
#     the other three tokens CLAUDE.md hard rule 1 names as ambiguous
#     continuation openers (unary-vs-infix `-`, array-literal-vs-index `[`,
#     paren-expr-vs-call `(`). Each gets one MUST-warn trap shape (with the
#     merge output pinned, proving the underlying merge is unchanged, only
#     detected) and one MUST-NOT-warn legitimate shape drawn from real style
#     used elsewhere in this repo (operator-TRAILING continuation for `-`,
#     multi-line array-literal call args for `[`/`(`, an established
#     multi-line chain for `[`).
cat > "$TMP/minus_trap.kry" <<'KRY'
fn main() {
    let a = 5
    -1
    println(to_string(a))
}
KRY
out="$("$K" run "$TMP/minus_trap.kry" 2>&1)"
if grep -q "warning\[W0001\]" <<<"$out" && grep -q "^4$" <<<"$out"; then
    echo "  ok   newline-led first-occurrence \`-\` warns (W0001) AND the documented merge behavior (a=4) is unchanged"
else
    echo "  FAIL: expected a W0001 warning plus unchanged merge output '4':"; echo "$out" | sed 's/^/    /'; fail=1
fi

cat > "$TMP/minus_chain_ok.kry" <<'KRY'
fn main() {
    let total = 100 -
        10 -
        5
    println(to_string(total))
}
KRY
out="$("$K" check "$TMP/minus_chain_ok.kry" 2>&1)"
if ! grep -q "W0001" <<<"$out"; then
    echo "  ok   an operator-TRAILING multi-line subtraction chain does not false-positive"
else
    echo "  FAIL: legitimate operator-trailing subtraction chain triggered W0001:"; echo "$out" | sed 's/^/    /'; fail=1
fi

cat > "$TMP/lbracket_trap.kry" <<'KRY'
fn main() {
    let arr = [10, 20, 30]
    let x = arr
    [0]
    println(to_string(x))
}
KRY
out="$("$K" run "$TMP/lbracket_trap.kry" 2>&1)"
if grep -q "warning\[W0001\]" <<<"$out" && grep -q "^10$" <<<"$out"; then
    echo "  ok   newline-led first-occurrence \`[\` warns (W0001) AND the documented merge behavior (x=10) is unchanged"
else
    echo "  FAIL: expected a W0001 warning plus unchanged merge output '10':"; echo "$out" | sed 's/^/    /'; fail=1
fi

cat > "$TMP/lbracket_chain_ok.kry" <<'KRY'
fn get_matrix() -> [[i64]] {
    return [[1, 2], [3, 4]]
}
fn main() {
    let m = get_matrix()
    let v = m[0]
        [1]
    println(to_string(v))
}
KRY
out="$("$K" check "$TMP/lbracket_chain_ok.kry" 2>&1)"
if ! grep -q "W0001" <<<"$out"; then
    echo "  ok   an established multi-line chained-index chain (m[0] then [1]) does not false-positive"
else
    echo "  FAIL: legitimate chained multi-line index access triggered W0001:"; echo "$out" | sed 's/^/    /'; fail=1
fi

cat > "$TMP/lparen_trap.kry" <<'KRY'
fn square(x: i64) -> i64 {
    return x * x
}
@capabilities()
fn main() {
    let f = square
    (5)
    println(to_string(f))
}
KRY
out="$("$K" run "$TMP/lparen_trap.kry" 2>&1)"
if grep -q "warning\[W0001\]" <<<"$out" && grep -q "^25$" <<<"$out"; then
    echo "  ok   newline-led first-occurrence \`(\` warns (W0001) AND the documented merge behavior (f=25) is unchanged"
else
    echo "  FAIL: expected a W0001 warning plus unchanged merge output '25':"; echo "$out" | sed 's/^/    /'; fail=1
fi

cat > "$TMP/lparen_calls_ok.kry" <<'KRY'
fn make(a: [str], b: [str]) -> i64 {
    return len(a) + len(b)
}
fn main() {
    let n = make(
        ["a", "b"],
        ["c", "d", "e"]
    )
    println(to_string(n))
}
KRY
out="$("$K" check "$TMP/lparen_calls_ok.kry" 2>&1)"
if ! grep -q "W0001" <<<"$out"; then
    echo "  ok   a multi-line call with array-literal arguments (json_object-style) does not false-positive"
else
    echo "  FAIL: legitimate multi-line call with array-literal args triggered W0001:"; echo "$out" | sed 's/^/    /'; fail=1
fi

# 7c. `kryos fmt` must NOT launder a W0001-triggering ambiguous continuation:
#     an AST-based re-emit prints the already-merged reading back out in
#     clean canonical formatting, deleting the original line break that was
#     the only trace the source was ever ambiguous -- and previously did so
#     with ZERO diagnostic, because `format_source` parses via the
#     diagnostic-discarding `parse()`, not `parse_with_diagnostics()`. `kryos
#     fmt` now refuses (skips, leaves the file untouched) any file with a
#     live W0001, the same policy it already uses for an un-anchorable
#     comment. Byte-for-byte untouched is the assertion, not just "still
#     contains a `-`" -- a partial reformat around the ambiguity would be a
#     regression of its own.
cat > "$TMP/fmt_asi_trap.kry" <<'KRY'
fn check_a() -> bool { return true }
fn check_b() -> bool { println("check_b called") return false }

@capabilities()
fn main() {
    let ready: bool = check_a()
    || check_b()
    println("ready={ready}")

    let a = 5
    -1
    println("a={a}")

    let arr = [10, 20, 30]
    let x = arr
    [0]
    println("x={x}")
}
KRY
before_hash="$(md5sum "$TMP/fmt_asi_trap.kry" | cut -d' ' -f1)"
fmt_out="$("$K" fmt "$TMP/fmt_asi_trap.kry" 2>&1)"
after_hash="$(md5sum "$TMP/fmt_asi_trap.kry" | cut -d' ' -f1)"
if [ "$before_hash" = "$after_hash" ] && grep -q "skipped" <<<"$fmt_out" && grep -qi "ambiguous" <<<"$fmt_out"; then
    echo "  ok   kryos fmt refuses to launder a W0001-triggering file (byte-identical, reports skipped)"
else
    echo "  FAIL: kryos fmt should have left the ambiguous file byte-identical and reported a skip:"; echo "$fmt_out" | sed 's/^/    /'; fail=1
fi

cat > "$TMP/fmt_clean.kry" <<'KRY'
fn main() {
let x=1
println(to_string(x))
}
KRY
"$K" fmt "$TMP/fmt_clean.kry" >/dev/null 2>&1
if grep -q "let x = 1" "$TMP/fmt_clean.kry"; then
    echo "  ok   kryos fmt still reformats an ordinary (non-ambiguous) file"
else
    echo "  FAIL: kryos fmt did not reformat an ordinary file (over-broad refusal):"; cat "$TMP/fmt_clean.kry" | sed 's/^/    /'; fail=1
fi

# 8. LEDGER item 24: `let x: any = <bool>` used to fail the LLVM AOT build
#    outright ("%_0 defined with type 'i1' but expected 'i64'") while the
#    identical source silently misrendered on the Cranelift JIT (printed
#    `1`, not `true`) -- a crash on one backend paired with a silent wrong
#    answer on the other, for the SAME program. `any` has no runtime type
#    tag (item 6, ABI-blocked design note) and a `bool` (i1) or `f64`
#    (double) value's native representation is not i64-shaped like the
#    erased slot expects, so this is now a clean compile-time rejection
#    (E0110) instead of letting either backend discover it downstream. Pin
#    BOTH shapes and BOTH backends so a regression cannot silently reopen
#    either half of the divergence.
cat > "$TMP/any_bool_direct.kry" <<'KRY'
fn main() {
    let x: any = true
    println(to_string(x))
}
KRY
check_out="$("$K" check "$TMP/any_bool_direct.kry" 2>&1)"
run_out="$("$K" run "$TMP/any_bool_direct.kry" 2>&1)"
build_out="$("$K" build --release "$TMP/any_bool_direct.kry" -o "$TMP/any_bool_direct.exe" 2>&1)"
if grep -q "E0110" <<<"$check_out" && grep -q "E0110" <<<"$run_out" && grep -q "E0110" <<<"$build_out"; then
    echo "  ok   \`let x: any = true\` is rejected with E0110 on check/run/build, not a silent-wrong/crash split"
else
    echo "  FAIL: expected E0110 from check+run+build, got:"
    echo "$check_out" | sed 's/^/    check: /'
    echo "$run_out" | sed 's/^/    run:   /'
    echo "$build_out" | sed 's/^/    build: /'
    fail=1
fi

cat > "$TMP/any_f64_direct.kry" <<'KRY'
fn main() {
    let x: any = 3.14
    println(to_string(x))
}
KRY
check_out="$("$K" check "$TMP/any_f64_direct.kry" 2>&1)"
if grep -q "E0110" <<<"$check_out"; then
    echo "  ok   \`let x: any = 3.14\` (same class -- f64 also isn't i64-shaped) is rejected with E0110"
else
    echo "  FAIL: expected E0110, got:"; echo "$check_out" | sed 's/^/    /'; fail=1
fi

# No over-rejection: an i64/str value (already i64-shaped: a plain value or
# a pointer) into an `any` slot must keep compiling and running clean.
cat > "$TMP/any_i64_str_ok.kry" <<'KRY'
fn main() {
    let a: any = 42
    let b: any = "hello"
    println(to_string(a))
}
KRY
check_out="$("$K" check "$TMP/any_i64_str_ok.kry" 2>&1)"
if [ -z "$check_out" ]; then
    echo "  ok   \`let x: any = <i64|str>\` still compiles clean (no over-rejection)"
else
    echo "  FAIL: legitimate i64/str-into-any rejected:"; echo "$check_out" | sed 's/^/    /'; fail=1
fi

# LEDGER item 42: `comptime` is not a compile-time evaluator (HANDOFF defers
# that past 1.0), and MIR lowering keeps only the block's VALUE. That made
# non-value uses fail SILENTLY and inconsistently -- measured 2026-08-14, a
# `println` inside a comptime block never reached MIR at all and vanished,
# while an assignment survived as `_0 = const 99_i64` and took effect. A debug
# print disappearing while the mutation beside it lands is the trap: the user
# concludes the block did not run, and is wrong.
cat > "$TMP/comptime_stmt_pos.kry" <<'KRY'
fn main() {
    comptime {
        println("INSIDE")
    }
    println("AFTER")
}
KRY
if "$K" check "$TMP/comptime_stmt_pos.kry" >"$TMP/ct1" 2>&1; then
    echo "  FAIL: a comptime block in statement position still compiles (its body vanishes silently)"; fail=1
elif grep -q "E0110" "$TMP/ct1"; then
    echo "  ok   comptime in statement position is rejected (E0110), not silently dropped"
else
    echo "  FAIL: rejected, but not with E0110:"; tail -3 "$TMP/ct1" | sed 's/^/    /'; fail=1
fi

# NO-CASCADE complement: the VALUE form is the supported shape and is what all
# real uses in this repo do (examples/all_features.kry, fibonacci_showcase,
# and the e2e/native comptime corpus). It must keep working, and must still
# produce the right number -- not merely compile.
cat > "$TMP/comptime_value_ok.kry" <<'KRY'
fn main() {
    let x = comptime { 6 * 7 }
    let y = comptime { (100 + 200) * 3 - 50 }
    println(to_string(x) + " " + to_string(y))
}
KRY
if out="$("$K" run "$TMP/comptime_value_ok.kry" 2>&1)" && [ "$out" = "42 850" ]; then
    echo "  ok   comptime VALUE form still compiles AND evaluates correctly (42 850)"
else
    echo "  FAIL: the comptime value form regressed: $out"; fail=1
fi

# 9. LEDGER known_failures: diag_e0009_misattributed_span_in_loop.kry (folded
#    here, file deleted). A bare `{` inside a string opens interpolation
#    (CLAUDE.md hard rule 4); when the author instead meant a literal brace
#    for embedded JSON (`\"category\":\"`), the content after `{` is not a
#    valid Kryos expression -- it starts with a stray `\`. The lexer's
#    interpolation-tracking sub-loop used to swallow that `\` as a silent,
#    diagnostic-less `Error` token and keep chasing tokens, which let the
#    very next `\"` recurse into `scan_string` as a FRESH string literal;
#    that phantom string could consume real, unrelated source (here: an
#    entire `while` loop body) until it happened to close on the loop's own
#    `}`, corrupting the token stream and misattributing the eventual
#    E0009 to an unrelated string 6 lines later (`s = s + \"]\"`) instead of
#    the true bad line. Fix: the interpolation loop now recognizes an
#    `Error`-kind token immediately and reports E0009 AT that byte, instead
#    of letting the runaway recursive-string cascade happen.
cat > "$TMP/e0009_span.kry" <<'KRY'
fn build(n: i64) -> str {
    let mut s: str = "["
    let mut i: i64 = 0
    while i < n {
        s = s + "{\"category\":\"" + "x" + "\",\"amount\":" + to_string(i) + ",\"note\":\"" + "y" + "\"}"
        if i < n - 1 {
            s = s + ","
        }
        i = i + 1
    }
    s = s + "]"
    return s
}

fn main() {
    println(build(3))
}
KRY
out="$("$K" check "$TMP/e0009_span.kry" 2>&1)"
arrow_line="$(grep -m1 -- "-->" <<<"$out")"
if grep -q "error\[E0009\]" <<<"$out" && grep -q ":5:" <<<"$arrow_line" && ! grep -q ":11:" <<<"$arrow_line"; then
    echo "  ok   E0009 for an unescaped-brace JSON string points at the true bad line (5), not the misattributed one (11)"
else
    echo "  FAIL: expected E0009 arrow on line 5, not line 11:"; echo "$out" | sed 's/^/    /'; fail=1
fi

# Non-regression: the CORRECTLY-escaped version of the same shape (doubled
# braces, the documented fix for the mistake above) must still compile and
# run clean -- the interpolation-error detection must not over-reject
# legitimate `{{`/`}}`-escaped JSON building inside a loop.
cat > "$TMP/e0009_span_fixed.kry" <<'KRY'
fn build(n: i64) -> str {
    let mut s: str = "["
    let mut i: i64 = 0
    while i < n {
        s = s + "{{\"category\":\"" + "x" + "\",\"amount\":" + to_string(i) + ",\"note\":\"" + "y" + "\"}}"
        if i < n - 1 {
            s = s + ","
        }
        i = i + 1
    }
    s = s + "]"
    return s
}

fn main() {
    println(build(2))
}
KRY
out="$("$K" run "$TMP/e0009_span_fixed.kry" 2>&1)"
expected='[{"category":"x","amount":0,"note":"y"},{"category":"x","amount":1,"note":"y"}]'
if [ "$out" = "$expected" ]; then
    echo "  ok   the correctly-escaped ({{/}}) version of the same shape still compiles and runs correctly"
else
    echo "  FAIL: escaped-brace non-regression case broke: $out"; fail=1
fi

# 135. A compiler builtin named as a VALUE (`let f = exit`) has no function body
#      to take the address of. It used to lower to a closure over a function
#      that does not exist: a Cranelift verifier error / LLVM undefined symbol
#      (or a panic in the JIT). It is now an E0110 diagnostic; a direct call,
#      a user fn as a value, and a closure wrapping the builtin still work.
for bn in exit println len; do
    printf 'fn main() {
    let f = %s
    println("after")
}
' "$bn" > "$TMP/bval_$bn.kry"
    out="$("$K" run "$TMP/bval_$bn.kry" 2>&1)"; rc=$?
    if [ $rc -ne 0 ] && echo "$out" | grep -q "E0110" && ! echo "$out" | grep -qiE "codegen \(|verifier|panicked|clang"; then
        echo "  ok   \`let f = $bn\` is a clean E0110 diagnostic"
    else
        echo "  FAIL: \`let f = $bn\` (rc=$rc) is not a clean E0110 diagnostic:"; echo "$out" | head -3 | sed 's/^/    /'; fail=1
    fi
done
cat > "$TMP/bval_ok.kry" <<'KRY'
fn twice(x: i64) -> i64 { return x * 2 }
fn main() {
    let g = twice
    let h = |s: str| len(s)
    println(g(4))
    println(h("abc"))
    exit(0)
}
KRY
out="$("$K" run "$TMP/bval_ok.kry" 2>&1)"
if [ "$out" = "$(printf '8
3')" ]; then
    echo "  ok   direct builtin call, user fn value, and closure-wrapped builtin still run"
else
    echo "  FAIL: builtin-as-value non-regression case broke: $out"; fail=1
fi
# Trait default method BODIES are type-checked like impl method bodies (LEDGER item 122).
# Before, `check_decl_inner` had no arm for `Decl::Trait`, so a type error in a default
# body was accepted (and a deny! block there was never judged). Pinned for a plain trait,
# a generic trait, and a nested fn inside a default method; each must be rejected E0100.
cat > "$TMP/tdm_plain.kry" <<'KRY'
trait Runner {
    fn go(self: Self) {
        let x: i64 = "not an int"
        println(x)
    }
}
struct R1 {}
impl Runner for R1 {}
fn main() { R1 {}.go() }
KRY
cat > "$TMP/tdm_generic.kry" <<'KRY'
trait Conv<T> {
    fn one(self: Self) -> i64 { return 1 }
    fn two(self: Self) -> i64 {
        let y: str = self.one()
        return 2
    }
}
struct S {}
impl Conv<i64> for S {}
fn main() { println(to_string(S {}.two())) }
KRY
cat > "$TMP/tdm_nested.kry" <<'KRY'
trait T2 {
    fn f(self: Self) -> i64 {
        fn inner() -> i64 {
            let q: i64 = "x"
            return 1
        }
        return inner()
    }
}
struct S {}
impl T2 for S {}
fn main() { println(to_string(S {}.f())) }
KRY
for n in tdm_plain tdm_generic tdm_nested; do
    out="$("$K" check "$TMP/$n.kry" 2>&1)"; rc=$?
    if [ $rc -ne 0 ] && printf '%s' "$out" | grep -q "E0100"; then
        echo "  ok   $n: a type error in a trait default method body is rejected (E0100)"
    else
        echo "  FAIL: $n: trait default method body not checked (rc=$rc): $out" | head -3; fail=1
    fi
done
cat > "$TMP/tdm_ok.kry" <<'KRY'
trait Greeter {
    fn name(self: Self) -> str
    fn hello(self: Self) -> str {
        let n: str = self.name()
        return "hello " + n
    }
}
struct P {}
impl Greeter for P {
    fn name(self: P) -> str { return "p" }
}
fn main() { println(P {}.hello()) }
KRY
out="$("$K" run "$TMP/tdm_ok.kry" 2>&1)"
if [ "$out" = "hello p" ]; then
    echo "  ok   a well-typed default method that calls a required method through self still runs"
else
    echo "  FAIL: well-typed default method over-rejected or misrun: $out"; fail=1
fi
# Walking a default body is for TYPES only: its capability effects are given back, so a
# legitimate default method that hands a handed-in closure array to a deny! helper through
# `self.pass(..)` is still accepted (master accepts it; judging it widened the shared row
# of the field `ys` and rejected it E0110). The deny! verdict on a default body is
# escape 122 and stays open.
cat > "$TMP/tdm_deny_ctl.kry" <<'KRY'
@capabilities(fs:read)
fn secret() -> fn() -> str { return || file_read("secret.txt") }
fn safe() -> str { return "safe" }
struct W { ys: [fn() -> str] }
fn run_w(w: W) { let f = || "h"
    deny!(fs:read) { for f in w.ys { println(f()) } }
}
trait Rn {
    fn pass(self: Self, fns: [fn() -> str]) -> [fn() -> str]
    fn go(self: Self, fns: [fn() -> str]) {
        let w = W { ys: self.pass(fns) }
        run_w(w)
    }
}
struct R1 {}
impl Rn for R1 { fn pass(self: Self, fns: [fn() -> str]) -> [fn() -> str] { return fns } }
@capabilities(fs:read)
fn main() {
    let r = safe
    R1 {}.go([safe, r])
}
KRY
out="$("$K" check "$TMP/tdm_deny_ctl.kry" 2>&1)"; rc=$?
if [ $rc -eq 0 ]; then
    echo "  ok   a default method feeding a deny! helper through self.pass(..) is still accepted"
else
    echo "  FAIL: default-body walk leaked capability state and over-rejected (rc=$rc): $out" | head -3; fail=1
fi

# 1.4.1 (verifier L3): a closure's `return` that does not fit its declared
# `-> dyn T` named the enclosing function (`function main declared to return`).
cat > "$TMP/closure_dyn_ret.kry" <<'KRY'
trait T {
    fn v(self) -> i64
}
struct S { n: i64 }
impl T for S {
    fn v(self) -> i64 {
        return self.n
    }
}
fn main() {
    let s3 = S { n: 3 }
    let f = || -> dyn T { return s3 }
    println(f().v())
}
KRY
out="$("$K" check "$TMP/closure_dyn_ret.kry" 2>&1)"; rc=$?
if [ $rc -ne 0 ] && grep -q "error\[E0100\]" <<<"$out" && grep -q "closure (in \`main\`)" <<<"$out" \
    && ! grep -q "function \`main\` declared" <<<"$out"; then
    echo "  ok   a closure's return mismatch names the closure, not main"
else
    echo "  FAIL: closure return mismatch message (rc=$rc): $(grep -m1 error <<<"$out")"; fail=1
fi

if [ $fail -eq 0 ]; then
    echo "diagnostics-gate: PASS"
else
    echo "diagnostics-gate: FAIL"
fi
exit $fail
