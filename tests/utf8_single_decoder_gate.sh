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

# 7. wire / C-string readers (round 7): reqwest `.text()` decodes invalid UTF-8 as U+FFFD, and
#    `to_str().unwrap_or(..)` / `.ok()` / `unwrap_or_default()` collapse a header value or a driver result to
#    a default. Wire text goes through string::utf8_or_panic (`.bytes()`, `HeaderValue::as_bytes()`).
code() { sed 's#^[[:space:]]*//.*$##' "$1"; }
hits=""
for f in $(find $RT $NAT -name '*.rs'); do
    h="$(code "$f" | grep -nE '\.text\(\)')"
    [ -n "$h" ] && hits="$hits$f: $h"$'
'
done
[ -z "$hits" ] && echo "  ok   no reqwest .text() (U+FFFD substitution) in native/rt" || chk "reqwest .text() decodes wire bytes lossily" "$hits"
hits=""
for f in $(find $RT $NAT -name '*.rs'); do
    h="$(code "$f" | perl -0777 -ne 'while (/\.to_str\(\)\s*\.(unwrap_or_default|unwrap_or|ok\(\))/g) { print "$&
"; }')"
    [ -n "$h" ] && hits="$hits$f: $h"$'
'
done
[ -z "$hits" ] && echo "  ok   no to_str().unwrap_or / .ok() collapse of a header value or C string" || chk "to_str() collapsed to a default" "$hits"
# unwrap_or_default() only where it answers for a missing handle / failed transport, never a decode:
# builtins.rs kryos_println_str (null handle; the decode itself panics in kryos_str_text) and http_get
# (Option<Vec<u8>> transport failure, bytes are never decoded)
declare -A UOD=( [$RT/builtins.rs]=2 )
for f in $(find $RT $NAT -name '*.rs'); do
    got=$(code "$f" | grep -c 'unwrap_or_default()'); want=${UOD[$f]:-0}
    [ "$got" = "$want" ] || chk "unwrap_or_default() count in $f is $got, allowlist says $want"
done
for f in "${!UOD[@]}"; do got=$(code "$f" | grep -c 'unwrap_or_default()'); [ "$got" = "${UOD[$f]}" ] || chk "unwrap_or_default() count in $f is $got, allowlist says ${UOD[$f]}"; done
grep -q 'utf8_or_panic' $NAT/http2.rs && grep -q 'utf8_or_panic' $NAT/postgres.rs && echo "  ok   http2 / postgres readers decode through utf8_or_panic" || chk "http2.rs / postgres.rs no longer decode through string::utf8_or_panic"
# 8. a decode error swallowed and then defaulted on external data (round 8). A text read that can fail and
#    is then answered with None / null / "" / Value::Null is the same collapse as .ok()/unwrap_or, just
#    spelled with `if let Ok`, `match ... Err(_) =>` or a driver's try_get. The decode must reach
#    string::utf8_or_panic (or panic_invalid_utf8) and a read error on a text column must panic.
#    (a) postgres `try_get::<_, String>` / `try_get::<_, Option<String>>` decode with from_utf8 inside the driver and
#        fail on bad bytes (the result used to fall through to JSON null); read raw bytes instead.
hits=""
for f in $(find $RT $NAT -name '*.rs'); do
    h="$(code "$f" | grep -nE 'try_get::<[^>]*String')"
    [ -n "$h" ] && hits="$hits$f: $h"$'\n'
done
[ -z "$hits" ] && echo "  ok   no try_get::<String> (driver-side UTF-8 decode that falls through to null)" || chk "try_get::<String> swallows invalid UTF-8" "$hits"
#    (b) a driver row read answered with a default: row.get(..).unwrap_or(..) / .unwrap_or_default()
hits=""
for f in $(find $NAT -name '*.rs'); do
    h="$(code "$f" | perl -0777 -ne 'while (/\brow\.get(?:_ref)?(?:::<[^>]*>)?\([^()]*\)\s*\.(unwrap_or_default|unwrap_or|ok\(\))/g) { print "$&\n"; }')"
    [ -n "$h" ] && hits="$hits$f: $h"$'\n'
done
[ -z "$hits" ] && echo "  ok   no row.get(..).unwrap_or / .ok() (driver read error turned into a default)" || chk "driver row read collapsed to a default" "$hits"
#    (c) `if let Ok(..) = from_utf8(..)`: the Err case is silently skipped. Only the uncaught-exception labels of a
#        failing program (exception.rs, 5 sites: they fall back to a fixed message) may do it.
declare -A IFLET=( [$RT/exception.rs]=5 )
for f in $(find $RT $NAT -name '*.rs'); do
    got=$(code "$f" | grep -cE 'if let Ok\([^)]*\) *= *(std::str::)?from_utf8\('); want=${IFLET[$f]:-0}
    [ "$got" = "$want" ] || chk "if let Ok(..) = from_utf8(..) count in $f is $got, allowlist says $want"
done
for f in "${!IFLET[@]}"; do got=$(code "$f" | grep -cE 'if let Ok\([^)]*\) *= *(std::str::)?from_utf8\('); [ "$got" = "${IFLET[$f]}" ] || chk "if let Ok(..) = from_utf8(..) count in $f is $got, allowlist says ${IFLET[$f]}"; done
echo "  ok   if let Ok(..) = from_utf8(..) only in the exception.rs diagnostics (checked above)"
#    (d) `match from_utf8(..) { .. Err(..) => <arm> }` where the Err arm does not panic / propagate (an Err arm that
#        yields "", None, 0, a default or a lossy value). The decoders themselves (string.rs) are the one place that
#        answers per unit.
hits=""
for f in $(find $RT $NAT -name '*.rs' ! -path "$RT/string.rs"); do
    h="$(code "$f" | perl -0777 -ne 'while (/match\s+(?:std::str::)?from_utf8\((?:[^()]|\((?:[^()]|\([^()]*\))*\))*\)\s*\{.{0,300}?Err\([^)]*\)\s*=>\s*(.{0,80})/gs) { my $a=$1; print "match from_utf8 Err arm: $a\n" unless $a =~ /^\s*\{?\s*(?:crate::|kryos_rt::string::|unreachable|panic|return\s+Err|std::process)/; }')"
    [ -n "$h" ] && hits="$hits$f: $h"$'\n'
done
[ -z "$hits" ] && echo "  ok   every match from_utf8(..) Err arm panics" || chk "match from_utf8 Err arm does not panic" "$hits"

#    (e) postgres: a driver query error defaulted without looking for a UTF-8 source (round 9). A column NAME that
#        is invalid UTF-8 fails inside the driver and used to be answered like any query error ("[]"). The
#        `.query(..)` Err arm must bind the error and pass it to error_is_invalid_utf8 before any default.
h="$(code $NAT/postgres.rs | perl -0777 -ne 'while (/\.query\((?:[^()]|\([^()]*\))*\)\s*\{\s*Ok\([^)]*\)\s*=>\s*[^,{]+,\s*Err\(\s*(\w+)\s*\)\s*=>\s*\{(.{0,400}?)\}\s*\}/gs) { print "ok
" if $2 =~ /error_is_invalid_utf8\(\s*&$1\s*\)/; }')"
[ -n "$h" ] && echo "  ok   postgres .query(..) Err arm checks error_is_invalid_utf8 before defaulting" || chk "postgres.rs .query(..) Err arm must call error_is_invalid_utf8(&e) before defaulting to NULL"

[ "$fail" -eq 0 ] && echo "utf8-single-decoder gate: ok"
exit "$fail"
