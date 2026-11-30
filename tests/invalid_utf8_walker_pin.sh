#!/usr/bin/env bash
# Pin (finish item A4, std text walkers). Two rules, one unit model (std::utf8::_seq_len = RFC 3629, the
# rule the runtime's own from_utf8 and byte_at use):
#  1. PARTITION: std::string chars / char_at / reverse / split(s, "") on text with a malformed sequence make
#     every byte outside a well-formed sequence its own unit (step_at), the unit model of byte_at. No byte is
#     dropped, duplicated or merged (before: lead-byte grouping swallowed the character after a broken
#     sequence: chars("a" + E2 82 + "b") was 2 elements), and the unit count equals byte_at's.
#     units.kry must print the lines below; control.kry (valid text, latin-1 buffers, the non-panicking
#     is_valid / codepoint_count predicates, char_code agreeing with byte_at on a half-invalid string) too.
#  2. DECIDE: std::bytes find_byte / find_seq / compare / is_ascii and std::fuzzy levenshtein / jaro /
#     jaro_winkler / closest score or compare over characters, so on a malformed sequence (lone lead byte,
#     truncated tail, stray continuation byte, overlong form, UTF-16 surrogate, above U+10FFFF) they panic with
#     "requires valid UTF-8" (step_at_text). Before: fuzzy returned a byte-length delta (distance 0 for different
#     strings), is_valid accepted overlong / surrogate forms. Each other program in the directory must print
#     BEFORE, never AFTER, and exit non-zero with the message.
# JIT runs every program; AOT runs control, units and a sample of the loud ones (std .kry code is shared).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
D="tests/invalid_utf8_walker_pin"
fail=0
want_ctl="chars 5 é true 4
bytes 1 2 -1 true false
fuzzy 1 1 2 true 1 1 0
ok true true 2
unit 233 233 195 195 195 0 -1
pred false false false false false false
count -1 -1 -1 -1 -1 -1
len 1 4 2 3 3 4"
want_units="lone 1 1 true true 1 true
trunc 4 4 true true 4 true
cont 2 2 true true 2 true
overlong 3 3 true true 3 true
surrogate 3 3 true true 3 true
toobig 4 4 true true 4 true
ctl 5 5 true true 5 true"
loud() { # <mode> <name> <out> <rc>
    if [ "$4" -ne 0 ] && printf '%s' "$3" | grep -q 'requires valid UTF-8' && printf '%s' "$3" | grep -q '^BEFORE$' && ! printf '%s' "$3" | grep -q '^AFTER'; then
        echo "  ok   $2 $1"; else
        echo "  FAIL: $2 $1 (rc=$4, want BEFORE then a loud UTF-8 panic, no AFTER)"; printf '%s\n' "$3" | head -3 | sed 's/^/    got: /'; fail=1; fi
}
for f in "$D"/*.kry; do
    n="$(basename "$f" .kry)"
    if [ "$n" = units ]; then
        out="$(timeout 60 "$K" run "$f" 2>&1 | tr -d '')"; rc=${PIPESTATUS[0]}
        if [ "$rc" -eq 0 ] && [ "$out" = "$want_units" ]; then echo "  ok   units JIT"; else
            echo "  FAIL: units JIT (rc=$rc)"; printf '%s
' "$out" | sed 's/^/    got: /'; fail=1; fi
        timeout 300 "$K" build --release "$f" -o "$TMP/u.exe" >"$TMP/u.log" 2>&1 || { echo "  FAIL: AOT build units"; tail -3 "$TMP/u.log"; fail=1; continue; }
        out="$(timeout 60 "$TMP/u.exe" 2>&1 | tr -d '')"; rc=${PIPESTATUS[0]}
        if [ "$rc" -eq 0 ] && [ "$out" = "$want_units" ]; then echo "  ok   units AOT"; else
            echo "  FAIL: units AOT (rc=$rc)"; printf '%s
' "$out" | sed 's/^/    got: /'; fail=1; fi
        continue
    fi
    if [ "$n" = control ]; then
        out="$(timeout 60 "$K" run "$f" 2>&1 | tr -d '\r')"; rc=${PIPESTATUS[0]}
        if [ "$rc" -eq 0 ] && [ "$out" = "$want_ctl" ]; then echo "  ok   control JIT"; else
            echo "  FAIL: control JIT (rc=$rc)"; printf '%s\n' "$out" | sed 's/^/    got: /'; fail=1; fi
        timeout 300 "$K" build --release "$f" -o "$TMP/c.exe" >"$TMP/c.log" 2>&1 || { echo "  FAIL: AOT build control"; tail -3 "$TMP/c.log"; fail=1; continue; }
        out="$(timeout 60 "$TMP/c.exe" 2>&1 | tr -d '\r')"; rc=${PIPESTATUS[0]}
        if [ "$rc" -eq 0 ] && [ "$out" = "$want_ctl" ]; then echo "  ok   control AOT"; else
            echo "  FAIL: control AOT (rc=$rc)"; printf '%s\n' "$out" | sed 's/^/    got: /'; fail=1; fi
        continue
    fi
    out="$(timeout 60 "$K" run "$f" 2>&1 | tr -d '\r')"; rc=${PIPESTATUS[0]}
    loud JIT "$n" "$out" "$rc"
    case "$n" in lone_jaro|trunc_levenshtein|trunc_find_byte|overlong_find_byte)
        timeout 300 "$K" build --release "$f" -o "$TMP/$n.exe" >"$TMP/$n.log" 2>&1 || { echo "  FAIL: AOT build $n"; tail -3 "$TMP/$n.log"; fail=1; continue; }
        out="$(timeout 60 "$TMP/$n.exe" 2>&1 | tr -d '\r')"; rc=${PIPESTATUS[0]}
        loud AOT "$n" "$out" "$rc";; esac
done
[ "$fail" -eq 0 ] && echo "invalid-utf8-walker pin: ok"
exit "$fail"
