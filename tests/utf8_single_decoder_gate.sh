#!/usr/bin/env bash
# Single-decoder gate (finish item A4). Every A4 refutation was a text reader that decided for itself
# what to do with invalid UTF-8 (answer for "", substitute U+FFFD or "<invalid utf-8>", test the WHOLE
# string and fall back to the first byte, group by the lead byte, call from_utf8_unchecked), so each
# per-shape fix left the next private decoder behind. The rule is now one decision point per layer:
#   Rust:  kryos_rt::string::utf8_or_panic / panic_invalid_utf8 (text), unit_at (char_code, byte_at)
#   .kry:  std::utf8::_seq_len (what is well formed) -> step_at (partition, = byte_at's unit model) and
#          step_at_text (panics; every routine that decides from characters)
# This gate fails when a new decision point appears, so the rule cannot rot back into per-shape fixes.
# Each allowlist entry below is a decode that answers for a DIAGNOSTIC of an already-failing program or
# for bytes that never become program data; a new one needs a reason added here.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
RT=compiler/crates/kryos-rt/src; NAT=compiler/crates/kryos-stdlib-native/src; STD=compiler/stdlib
fail=0
chk() { echo "  FAIL: $1"; shift; printf '%s\n' "$@" | sed 's/^/    /'; fail=1; }

# 1. no "<invalid utf-8>" sentinel in code (comments may name it)
hits="$(grep -rn '"<invalid utf-8>"\|<invalid utf-8>' $RT $NAT --include=*.rs | grep -Ev '^[^:]+:[0-9]+:\s*//')"
[ -z "$hits" ] && echo "  ok   no <invalid utf-8> sentinel in code" || chk "sentinel string in code" "$hits"

# 2. from_utf8(..) must not be followed by unwrap_or / .ok() / unwrap_or_default (the collapse-to-"" shape)
hits=""
for f in $(find $RT $NAT -name '*.rs'); do
    h="$(sed 's#^[[:space:]]*//.*$##' "$f" | perl -0777 -ne 'while (/(std::str::)?from_utf8\((?:[^()]|\((?:[^()]|\([^()]*\))*\))*\)\s*\.(unwrap_or_default|unwrap_or|ok\(\))/g) { print "$&
"; }')"
    [ -n "$h" ] && hits="$hits$f: $h"$'
'
done
[ -z "$hits" ] && echo "  ok   no from_utf8(..).unwrap_or / .ok() collapse" || chk "from_utf8 collapsed to a default" "$hits"

# 3. from_utf8_lossy only where it decodes a diagnostic of a failing program (panic text, uncaught-exception
#    label, double-free report) -- exact count per file
declare -A LOSSY=( [$RT/builtins.rs]=2 [$RT/exception.rs]=1 [$RT/executor.rs]=1 [$RT/panic.rs]=3 [$RT/string.rs]=1 )
for f in $(grep -rl 'from_utf8_lossy' $RT $NAT --include=*.rs); do
    got=$(grep -c 'from_utf8_lossy' "$f"); want=${LOSSY[$f]:-0}
    [ "$got" = "$want" ] || chk "from_utf8_lossy count in $f is $got, allowlist says $want"
done
for f in "${!LOSSY[@]}"; do got=$(grep -c 'from_utf8_lossy' "$f"); [ "$got" = "${LOSSY[$f]}" ] || chk "from_utf8_lossy count in $f is $got, allowlist says ${LOSSY[$f]}"; done

# 4. from_utf8_unchecked: trace.rs (symbol names the compiler itself emitted) and re.rs (only behind the
#    token kryos_regex_check_text issued for exactly this text; any other token re-validates and panics)
declare -A UNCHK=( [$RT/trace.rs]=7 [$NAT/re.rs]=2 )
for f in $(grep -rl 'from_utf8_unchecked' $RT $NAT --include=*.rs); do
    got=$(grep -c 'from_utf8_unchecked' "$f"); want=${UNCHK[$f]:-0}
    [ "$got" = "$want" ] || chk "from_utf8_unchecked count in $f is $got, allowlist says $want"
done

# 5. one unit decoder: utf8_chunks only in string::unit_at and the base64_encode byte walk
declare -A CHUNKS=( [$RT/string.rs]=1 [$NAT/bindings.rs]=1 )
for f in $(grep -rl 'utf8_chunks' $RT $NAT --include=*.rs); do
    got=$(grep -c 'utf8_chunks()' "$f"); want=${CHUNKS[$f]:-0}
    [ "$got" = "$want" ] || chk "utf8_chunks() count in $f is $got, allowlist says $want"
done
grep -q 'unit_at' $RT/builtins.rs && grep -q 'unit_at' $NAT/bindings.rs && echo "  ok   char_code and byte_at share string::unit_at" || chk "char_code / byte_at no longer share string::unit_at"

# 6. .kry: no private lead-byte decoder outside std::utf8 (a comparison of a byte against a lead-byte bound)
hits="$(grep -nE '(>=|<|>|<=) *(192|194|224|240|244|248)\b' $STD/*.kry | grep -v "^$STD/utf8.kry" | grep -Ev ':[0-9]+: *//' | grep -E 'char_code|byte_at|\bb\b|\bcb\b')"
[ -z "$hits" ] && echo "  ok   no lead-byte decoder in std .kry outside utf8.kry" || chk "private UTF-8 decoder in stdlib" "$hits"
grep -q 'unit_code' $STD/*.kry && chk "unit_code is back (a second stray-byte convention)" || echo "  ok   no second stray-byte convention (unit_code)"
for f in bytes fuzzy; do grep -q 'step_at_text' $STD/$f.kry && ! grep -qE 'step_at\(' $STD/$f.kry || chk "$f.kry must walk with step_at_text (a deciding routine refuses malformed text)"; done
grep -q 'step_at(' $STD/string.kry || chk "string.kry no longer walks with step_at"

[ "$fail" -eq 0 ] && echo "utf8-single-decoder gate: ok"
exit "$fail"
