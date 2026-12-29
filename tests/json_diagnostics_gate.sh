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
