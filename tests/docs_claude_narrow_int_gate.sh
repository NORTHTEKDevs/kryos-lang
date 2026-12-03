#!/usr/bin/env bash
# Pin: docs must describe narrow-int literal range checks as covering EVERY position (E0111), with `as` the
# explicit truncation route, and must not claim any position is unchecked.
root="${1:-$(cd "$(dirname "$0")/.." && pwd)}"
book="$root/docs/learn/book/20-idioms-and-pitfalls.md"
ref="$root/docs/19-language-reference.md"
for f in "$root/CLAUDE.md" "$book"; do
  if grep -qiE "literals (are not|aren't) range-checked at compile time|only partly range-checked|NOT checked and truncate silently|range-checked only in some positions" "$f"; then
    echo "FAIL docs_claude_narrow_int_gate: stale partial-check claim in $f"; exit 1
  fi
done
grep -q 'E0111' "$root/CLAUDE.md" || { echo "FAIL docs_claude_narrow_int_gate: E0111 not documented"; exit 1; }
grep -q 'range-checked in EVERY position' "$root/CLAUDE.md" || { echo "FAIL docs_claude_narrow_int_gate: every-position rule missing from CLAUDE.md"; exit 1; }
grep -q 'cover every' "$book" || { echo "FAIL docs_claude_narrow_int_gate: book pitfall not updated"; exit 1; }
grep -q 'is a compile error, `E0111`, in every one of those positions' "$ref" || { echo "FAIL docs_claude_narrow_int_gate: language reference (3.1) not updated"; exit 1; }
# D1: a literal that does not fit a narrow binop operand widens the operation (never truncates, never silently wraps).
grep -q 'BINOP RULE (D1)' "$root/CLAUDE.md" || { echo "FAIL docs_claude_narrow_int_gate: D1 binop rule missing from CLAUDE.md"; exit 1; }
grep -q 'WIDENS the operation' "$book" || { echo "FAIL docs_claude_narrow_int_gate: D1 rule missing from the book pitfall"; exit 1; }
grep -q 'WIDENS the operation instead of truncating (decision D1)' "$ref" || { echo "FAIL docs_claude_narrow_int_gate: D1 rule missing from language reference (3.1)"; exit 1; }
if grep -qF 'a binop operand (`a + 300` with `a: u8`' "$root/CLAUDE.md" "$book"; then
  echo "FAIL docs_claude_narrow_int_gate: stale claim that a + 300 (a: u8) is an E0111 binop operand"; exit 1
fi
# R5 (follow-up 5): the one comparison error, and the one range rule, are documented in all four places.
grep -q 'the one exception: a 64-bit operand against a literal no value of its type can equal' "$root/CLAUDE.md" || { echo "FAIL docs_claude_narrow_int_gate: R5 comparison exception missing from CLAUDE.md"; exit 1; }
grep -q 'The one exception to "a comparison never errors"' "$ref" || { echo "FAIL docs_claude_narrow_int_gate: R5 comparison exception missing from language reference (3.1)"; exit 1; }
grep -q 'can equal (`u == -1`' "$book" || { echo "FAIL docs_claude_narrow_int_gate: R5 comparison exception missing from the book pitfall"; exit 1; }
grep -q 'The one exception to "a comparison never errors" (R5)' "$root/docs/claude/FULL-REFERENCE.md" || { echo "FAIL docs_claude_narrow_int_gate: R5 comparison exception missing from FULL-REFERENCE.md"; exit 1; }
grep -q 'One range rule decides all of this' "$ref" || { echo "FAIL docs_claude_narrow_int_gate: range rule missing from language reference (3.1)"; exit 1; }
if grep -qF 'and never errors (`a == 300` is `false` for any `u8` `a`).' "$ref" && ! grep -q 'The one exception to "a comparison never errors"' "$ref"; then
  echo "FAIL docs_claude_narrow_int_gate: stale 'comparisons never error' claim in language reference"; exit 1
fi
# F1 (follow-up 6): constants fold exactly, never wrap; the constant-expression error E0115 and the shift rule are documented.
for f in "$root/CLAUDE.md" "$ref" "$root/docs/claude/FULL-REFERENCE.md"; do
  grep -q 'CONSTANT FOLDING (F1)' "$f" || { echo "FAIL docs_claude_narrow_int_gate: F1 constant folding missing from $f"; exit 1; }
  grep -q 'E0115' "$f" || { echo "FAIL docs_claude_narrow_int_gate: E0115 missing from $f"; exit 1; }
done
grep -q 'CONSTANT arithmetic is exact' "$book" || { echo "FAIL docs_claude_narrow_int_gate: F1 missing from the book pitfall"; exit 1; }
grep -q 'E0115' "$book" || { echo "FAIL docs_claude_narrow_int_gate: E0115 missing from the book pitfall"; exit 1; }
grep -q '### E0115' "$root/docs/error-codes.md" || { echo "FAIL docs_claude_narrow_int_gate: E0115 missing from docs/error-codes.md"; exit 1; }
grep -q '`1 << 63` is `i64::MIN`' "$ref" || { echo "FAIL docs_claude_narrow_int_gate: constant shift rule missing from language reference (3.1)"; exit 1; }
if grep -qF 'Bitwise operators, shifts and compound assignment (`a += 300`) have no wider context and stay `E0111`, and so does a literal above `i64::MAX` next to a narrow operand' "$ref" && ! grep -q 'CONSTANT FOLDING (F1)' "$ref"; then
  echo "FAIL docs_claude_narrow_int_gate: stale pre-folding wording in the language reference"; exit 1
fi
# Follow-up 8: guards, top-level constants, generic u64 calls, shift amounts, the kept rejections and the E0115 message.
grep -q 'MATCH GUARDS, TOP-LEVEL CONSTANTS, GENERIC CALLS AND SHIFT AMOUNTS' "$ref" || { echo "FAIL docs_claude_narrow_int_gate: follow-up 8 rules missing from language reference (3.1)"; exit 1; }
grep -q 'MATCH GUARDS are type-checked' "$root/CLAUDE.md" || { echo "FAIL docs_claude_narrow_int_gate: follow-up 8 rules missing from CLAUDE.md"; exit 1; }
grep -q 'overflows `i64`' "$root/docs/error-codes.md" || { echo "FAIL docs_claude_narrow_int_gate: E0115 step message missing from docs/error-codes.md"; exit 1; }
grep -q 'as u64` does not change the type' "$book" || { echo "FAIL docs_claude_narrow_int_gate: kept as-u64 rule missing from the book pitfall"; exit 1; }
# Follow-up 11: a literal is typed from its own value (u64 above i64::MAX); a negative literal cast is a narrow constant.
for f in "$root/CLAUDE.md" "$ref" "$root/docs/claude/FULL-REFERENCE.md" "$book"; do
  grep -q 'LITERAL TYPE (follow-up 11)' "$f" || { echo "FAIL docs_claude_narrow_int_gate: follow-up 11 literal typing missing from $f"; exit 1; }
done
grep -q 'A literal is typed from its own value' "$root/docs/error-codes.md" || { echo "FAIL docs_claude_narrow_int_gate: follow-up 11 missing from docs/error-codes.md"; exit 1; }
echo "PASS docs_claude_narrow_int_gate"
