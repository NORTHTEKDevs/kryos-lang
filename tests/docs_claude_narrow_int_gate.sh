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
echo "PASS docs_claude_narrow_int_gate"
