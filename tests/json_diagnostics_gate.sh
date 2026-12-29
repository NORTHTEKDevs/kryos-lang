#!/usr/bin/env bash
# json_diagnostics_gate.sh -- v1.5 P3: `--message-format=json` / `--json` on
# kryos check, build and run. Every stream must be one JSON object per line,
# schema 1, ending in a summary; capability errors must carry inferred_caps and
# a fix that, applied verbatim, makes `kryos check` pass; did-you-mean notes
# become edits; `--json` equals `--message-format=json`; an unknown format is a
# CLI error; and the human output (no flag) is byte-identical to the baselines
# in tests/json_diagnostics/*.human.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
K="${KRYOS:-$ROOT/compiler/target/release/kryos.exe}"
[ -x "$K" ] || K="$ROOT/compiler/target/release/kryos"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
D="$ROOT/tests/json_diagnostics"
PY="${PYTHON:-python}"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
fails=0
pass() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fails=$((fails + 1)); }
check_py() { if "$PY" "$D/check_json.py" "$@" > "$T/py.out" 2>&1; then pass "$1"; else bad "$1"; cat "$T/py.out"; fi; }

cd "$D" || exit 2

# 1. JSON streams from `check`.
for c in type_err typo cap_missing cap_annotated clean; do
  timeout 60 "$K" check --message-format=json "$c.kry" < /dev/null > "$T/$c.json" 2> /dev/null
  rc=$?
  if [ "$c" = cap_missing ]; then
    check_py "$c" "$T/$c.json" "$rc" "$c.kry" "$T/cap_fixed.kry"
  else
    check_py "$c" "$T/$c.json" "$rc"
  fi
done

# 2. The capability fix, applied verbatim, makes the program check clean.
if timeout 60 "$K" check "$T/cap_fixed.kry" < /dev/null > /dev/null 2> "$T/fixed.err"; then
  pass "cap fix applied -> check passes"
else
  bad "cap fix applied -> check passes"; cat "$T/fixed.err"
fi

# 3. --json is the same as --message-format=json.
timeout 60 "$K" check --json type_err.kry < /dev/null > "$T/alias.json" 2> /dev/null
if [ -s "$T/alias.json" ] && cmp -s "$T/alias.json" "$T/type_err.json"; then pass "--json alias"; else bad "--json alias"; fi

# 4. build and run report the same diagnostics.
timeout 120 "$K" build --json type_err.kry -o "$T/te.exe" < /dev/null > "$T/build.json" 2> /dev/null
check_py same_diags "$T/build.json" 1 "$T/type_err.json"
timeout 120 "$K" run --json type_err.kry < /dev/null > "$T/run.json" 2> /dev/null
check_py same_diags "$T/run.json" 1 "$T/type_err.json"

# 5. run --json of a good program: summary first, then the program's output,
#    with the program's exit code.
timeout 120 "$K" run --message-format=json good_run.kry < /dev/null > "$T/run_ok.json" 2> /dev/null
check_py run_ok "$T/run_ok.json" "$?"

# 6. An unknown format is a CLI error (exit 2), not a silent human fallback.
timeout 60 "$K" check --message-format=xml clean.kry < /dev/null > /dev/null 2> "$T/xml.err"
rc=$?
if [ "$rc" = 2 ] && grep -q "message-format" "$T/xml.err"; then pass "unknown format rejected"; else bad "unknown format rejected (rc=$rc)"; cat "$T/xml.err"; fi

# 6b. Edits that must apply cleanly (code review of P3): a capability fix
#     before `pub fn` / `pub actor` (strict and inferred), and a did-you-mean
#     fix that replaces only the misspelled field name.
fix_then_check() { # <fixture> <code-prefix> <mode> -- apply one edit, re-check, repeat (at most 4 rounds) until clean
  cp "$1.kry" "$T/$1_cur.kry"
  for _round in 1 2 3 4; do
    timeout 60 "$K" check --capabilities-mode="$3" --json "$T/$1_cur.kry" < /dev/null > "$T/$1.json" 2> /dev/null
    if [ $? = 0 ]; then pass "fix applies: $1"; return; fi
    if ! "$PY" "$D/check_json.py" apply_fix "$T/$1.json" 1 "$T/$1_cur.kry" "$T/$1_next.kry" "$2" > "$T/py.out" 2>&1; then
      break
    fi
    mv "$T/$1_next.kry" "$T/$1_cur.kry"
  done
  bad "fix applies: $1"; cat "$T/py.out" "$T/$1_cur.kry" | head -14
}
fix_then_check pub_fn E05 strict
fix_then_check pub_actor E05 inferred
timeout 60 "$K" check --json field_typo.kry < /dev/null > "$T/field.json" 2> /dev/null
"$PY" "$D/check_json.py" apply_fix "$T/field.json" 1 field_typo.kry "$T/field_fixed.kry" E0106 > "$T/py.out" 2>&1
out="$(timeout 120 "$K" run "$T/field_fixed.kry" < /dev/null 2> /dev/null)"
if [ "$out" = field ]; then pass "did-you-mean field fix keeps the receiver"; else bad "did-you-mean field fix keeps the receiver (got '$out')"; cat "$T/py.out"; fi

# 6c. No edit where none can be right: a trait default method (the parser
#     takes no annotation there), a site inside deny!(..) (declaring more does
#     not help), and a function value of unproven authority (never `all`).
timeout 60 "$K" check --capabilities-mode=strict --json trait_default.kry < /dev/null > "$T/trait.json" 2> /dev/null
check_py no_edit "$T/trait.json" 1 E0505
timeout 60 "$K" check --json deny_block.kry < /dev/null > "$T/deny.json" 2> /dev/null
check_py no_edit "$T/deny.json" 1 E0505
check_py no_edit "$T/typo.json" 1 E0507

# 6d. An error before compiling still ends the stream with a summary.
timeout 60 "$K" check --json does_not_exist.kry < /dev/null > "$T/nofile.json" 2> /dev/null
check_py early_err "$T/nofile.json" "$?"

# 7. Human output (no flag) unchanged.
for c in type_err typo cap_missing cap_annotated clean; do
  timeout 60 "$K" check "$c.kry" < /dev/null > /dev/null 2> "$T/$c.human"
  if cmp -s "$T/$c.human" "$c.human"; then pass "human check $c"; else bad "human check $c"; diff "$c.human" "$T/$c.human" | head -5; fi
done
timeout 120 "$K" build type_err.kry -o "$T/te2.exe" < /dev/null > /dev/null 2> "$T/b.human"
if cmp -s "$T/b.human" type_err.build.human; then pass "human build"; else bad "human build"; fi
timeout 120 "$K" run type_err.kry < /dev/null > /dev/null 2> "$T/r.human"
if cmp -s "$T/r.human" type_err.run.human; then pass "human run"; else bad "human run"; fi

if [ "$fails" = 0 ]; then
  echo "json-diagnostics: PASS"
  exit 0
fi
echo "json-diagnostics: FAIL ($fails)"
exit 1
