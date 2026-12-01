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
echo "PASS docs_claude_narrow_int_gate"
