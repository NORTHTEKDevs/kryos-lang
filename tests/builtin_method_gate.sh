#!/usr/bin/env bash
# builtin_method_gate.sh -- builtin method spelling (LEDGER 2026-11-28, "Language
# decisions"): `xs.len()` is `len(xs)` for the builtins len, push, pop, contains,
# starts_with, ends_with, trim, to_upper, to_lower, replace, split, join, substr,
# sort, reverse, abs and to_string, on a builtin receiver the builtin accepts.
#
# What it pins (master rejects every method spelling below with E0107):
#   1. the spelling runs, on the JIT and on LLVM AOT, and prints exactly what the
#      global-call twin prints (and the literal value both are expected to print);
#   2. a method of the receiver's own type wins, a user type never gets the
#      spelling, and the spelling works in every place a call can sit. A method
#      the program declares for a BUILTIN type (`impl Meas for str { fn len }`,
#      `impl i64 { fn abs }`, an alias of map / string / an array type) is never
#      silently replaced by the builtin either: the call is E0107 with a note
#      that names the impl (method syntax cannot call such a method yet), per
#      receiver type, and the other receiver types keep the spelling;
#   3. the capability, ownership and `@pure` verdicts are the global call's own:
#      a closure with authority stored into an array by `fns.push(f)` is judged
#      exactly as `push(fns, f)` (same diagnostics), declared authority is accepted
#      in both spellings, and `--strict-capabilities` needs nothing for either;
#   4. what is refused stays E0107 with a note that says why (a receiver the builtin
#      does not take, a user type, a user impl on the builtin type, a shadowed name
#      incl. an enum variant of that name, an unknown type), and a wrong
#      argument count is reported against the method's own arguments;
#   5. the oracle row `to_array(r).len()` prints 1.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
KRYOS="${KRYOS_BIN:-$ROOT/compiler/target/release/kryos}"
[ -x "$KRYOS" ] || KRYOS="$ROOT/compiler/target/release/kryos.exe"
D=tests/builtin_methods
TMP="$(mktemp -d)"; trap 'rm -rf -- "${TMP:?}"' EXIT
fail=0
ok()  { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
strip_ansi() { sed 's/\x1b\[[0-9;]*m//g' | tr -d '\r'; }

WANT_METHODS="$(cat <<'EOF'
Hello, World
12
HELLO, WORLD
hello, world
true
true
true
Hello, Kryos
Hello
2
Hello+World
4
[0, 1, 2, 3]
[3, 2, 1, 0]
0
true
7
2.5
-7!
2
true
false
EOF
)"
WANT_USER="$(cat <<'EOF'
2
4242
Bag:bag
4
5
3
4
2
4
X
Y
Z
n=3 last=30
3
5
3
three
[3, 1]
10
2
5
3
3
HI
4
a,b,c
1
EOF
)"
WANT_PURE="$(printf '3\nAB')"
WANT_SIBLINGS="$(printf '3\n5\n3\n2.5\nx\n[3, 1, 2]\n-5\n2')"

# run_both <name> <want> -- the program on the JIT and on LLVM AOT must print <want>.
run_both() {
  local name="$1" want="$2" src="$D/$1.kry" out
  out="$(timeout 120 "$KRYOS" run "$src" 2>&1 | strip_ansi)"
  [ "$out" = "$want" ] && ok "$name JIT" || { bad "$name JIT: [$out]"; }
  if timeout 300 "$KRYOS" build --release "$src" -o "$TMP/$name.exe" >"$TMP/$name.build" 2>&1; then
    out="$(timeout 120 "$TMP/$name.exe" 2>&1 | strip_ansi)"
    [ "$out" = "$want" ] && ok "$name AOT" || { bad "$name AOT: [$out]"; }
  else
    bad "$name AOT build: $(strip_ansi < "$TMP/$name.build" | head -3 | tr '\n' ' ')"
  fi
}

# 1. the spelling runs on both backends and equals the global-call twin
run_both methods "$WANT_METHODS"
run_both globals "$WANT_METHODS"
# 2. own methods win, user types never get it, every call position
run_both user_wins "$WANT_USER"
# 2b. impls on builtin types sit in the program; the global form and the spelling on
#     every other receiver type are untouched
run_both user_impl_siblings "$WANT_SIBLINGS"
# 5. the oracle row
run_both to_array_len "1"
# 3c. `@pure` accepts the spelling exactly where it accepts the global call
run_both pure_ok "$WANT_PURE"

# diag <file> [flags] -> the diagnostics' headline lines ("error[E....]: msg"), ANSI stripped
diag() { local f="$1"; shift; timeout 120 "$KRYOS" check "$@" "$f" 2>&1 | strip_ansi | grep -E '^(error|warning)' ; }

# 3a. the same authority verdicts for both spellings
for pair in cap_store cap_make cap_stmt pure_reject; do
  g="$(diag "$D/${pair}_global.kry" | sort)"; m="$(diag "$D/${pair}_method.kry" | sort)"
  if [ -z "$g" ]; then
    bad "$pair: the global spelling was accepted, so this pair pins nothing"
  elif [ "$g" = "$m" ]; then
    ok "$pair: both spellings get the same diagnostics ($(echo "$g" | grep -c '^error\[') errors)"
  else
    bad "$pair: the spellings differ"; echo "--- global"; echo "$g"; echo "--- method"; echo "$m"
  fi
done
# 3b. declared authority is accepted in both spellings
for sp in global method; do
  if timeout 120 "$KRYOS" check "$D/cap_declared_$sp.kry" >"$TMP/cd" 2>&1; then ok "cap_declared_$sp accepted"
  else bad "cap_declared_$sp rejected: $(strip_ansi < "$TMP/cd" | head -3 | tr '\n' ' ')"; fi
done
# 3d. the spelling needs no capability of its own, in the strictest mode
if timeout 120 "$KRYOS" check --strict-capabilities "$D/methods.kry" >"$TMP/st" 2>&1; then
  ok "methods.kry passes --strict-capabilities"
else bad "methods.kry rejected under --strict-capabilities: $(strip_ansi < "$TMP/st" | head -3 | tr '\n' ' ')"; fi

# 4. what is refused stays E0107 with a note that says why
expect_diag() { # <file> <count of E0107> <note substring>...
  local f="$1" want_n="$2"; shift 2
  local out n
  out="$(timeout 120 "$KRYOS" check "$D/$f.kry" 2>&1 | strip_ansi)"
  n="$(echo "$out" | grep -c 'error\[E0107\]')"
  [ "$n" = "$want_n" ] && ok "$f: $n x E0107" || bad "$f: want $want_n x E0107, got $n"
  for s in "$@"; do
    echo "$out" | grep -qF -- "$s" && ok "$f: note \"$s\"" || bad "$f: missing note \"$s\""
  done
}
expect_diag neg_receivers 7 \
  "takes a str, an array or a map as its first argument, not \`i64\`" \
  "is a user type" \
  "takes an array as its first argument, not \`str\`" \
  "takes a number as its first argument, not \`str\`" \
  "takes an array of str as its first argument, not \`i64\`"
expect_diag neg_shadow_var 1 "shadowed here by a variable"
expect_diag neg_shadow_fn 2 "shadowed here by a function"
expect_diag neg_unknown_receiver 1 "type is not known here"
# a method the program declares for a builtin type is never replaced by the builtin
expect_diag neg_user_impl 5 \
  "\`str\` has a method \`len\` declared in this program (\`impl .. for str\`)" \
  "\`i64\` has a method \`abs\` declared in this program (\`impl .. for i64\`)" \
  "(\`impl .. for string\`)" \
  "(\`impl .. for map\`)" \
  "\`[i64]\` has a method \`reverse\` declared in this program (\`impl .. for Nums\`)" \
  "cannot be called with method syntax yet"
# a blanket impl (type-parameter target, bounded or not) that defines the name
# is never replaced by the builtin; fail closed, even when the bound is unmet
expect_diag neg_blanket_unbounded 1 "cannot be called with method syntax yet"
expect_diag neg_blanket_bounded 1 "cannot be called with method syntax yet"
expect_diag neg_blanket_unsat 1 "cannot be called with method syntax yet"
# a blanket impl of another name leaves the spelling alone
run_both blanket_other_name "3"
# a bare name an enum variant owns is not the builtin
expect_diag neg_shadow_variant 1 "shadowed here by the enum variant \`Tok.len\`"
out="$(timeout 120 "$KRYOS" check "$D/neg_arity.kry" 2>&1 | strip_ansi)"
echo "$out" | grep -qF "method \`substr\` expects 2 arguments, found 1" && echo "$out" | grep -qF "method \`pop\` expects 0 arguments, found 1" \
  && ok "neg_arity: counted against the method's own arguments" || bad "neg_arity: $out"

[ $fail -eq 0 ] && echo "builtin-method: PASS" || { echo "builtin-method: FAIL"; exit 1; }
