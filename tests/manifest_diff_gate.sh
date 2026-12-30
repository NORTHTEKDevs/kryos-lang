#!/usr/bin/env bash
# manifest_diff_gate.sh -- v1.5 P5: semantic manifest diffs.
#   - `kryos manifest --caps --inferred` lists gated call sites (sinks) and the
#     file's public API, and capdiff still reads that extended manifest with
#     its exit codes unchanged (0 unchanged, 1 widened);
#   - Demo 1: `kryos manifest-diff` of textfmt 1.0 vs 1.0 exits 0 with no
#     changes, 1.0 vs 1.1 exits 1 naming report_usage, its AWS_SECRET_ACCESS_KEY
#     read and its http_post, `--format json` parses as the diff schema, and a
#     manifest with another schema exits 2.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
K="${KRYOS:-$ROOT/compiler/target/release/kryos.exe}"
[ -x "$K" ] || K="$ROOT/compiler/target/release/kryos"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
FX="$ROOT/compiler/crates/kryos-cli/tests/manifest"
CAPDIFF="$ROOT/ecosystem/kryos-capdiff"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
fails=0
pass() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fails=$((fails + 1)); }

# 1. Extended manifests, and capdiff on them.
timeout 120 "$K" manifest --caps --inferred -o "$T/base.json" "$FX/sinks.kry" < /dev/null > "$T/mb.out" 2>&1 || { bad "base manifest"; cat "$T/mb.out"; }
timeout 120 "$K" manifest --caps --inferred -o "$T/head.json" "$FX/sinks_wide.kry" < /dev/null > "$T/mh.out" 2>&1 || { bad "head manifest"; cat "$T/mh.out"; }
if grep -q '"requires"' "$T/base.json" && grep -q '"public"' "$T/base.json"; then pass "manifest carries sinks and public"; else bad "manifest carries sinks and public"; cat "$T/base.json"; fi
timeout 300 "$K" run "$CAPDIFF" -- "$T/base.json" "$T/base.json" < /dev/null > "$T/same.out" 2>&1
if [ $? = 0 ]; then pass "capdiff unchanged extended manifest exits 0"; else bad "capdiff unchanged extended manifest exits 0"; cat "$T/same.out"; fi
timeout 300 "$K" run "$CAPDIFF" -- "$T/base.json" "$T/head.json" < /dev/null > "$T/wide.out" 2>&1
rc=$?
if [ $rc = 1 ] && grep -q "title" "$T/wide.out" && ! grep -q "callee" "$T/wide.out"; then
  pass "capdiff widened extended manifest exits 1, names title only"
else
  bad "capdiff widened extended manifest exits 1 (rc=$rc)"; cat "$T/wide.out"
fi

# 2. Demo 1 (examples/demos/supply-chain): manifest-diff of textfmt 1.0 vs 1.1.
DEMO="$ROOT/examples/demos/supply-chain"
for v in 1.0 1.1; do
  APP="$T/app$v"
  cp -r "$DEMO/app" "$APP"
  mkdir -p "$APP/vendor" "$APP/.kryos/deps"
  cp -r "$DEMO/textfmt-$v" "$APP/vendor/textfmt"
  printf '# kryos dep redirect\npath = "vendor/textfmt"\n' > "$APP/.kryos/deps/textfmt.redirect"
  timeout 120 "$K" manifest --caps --inferred -o "$T/t$v.json" "$APP/vendor/textfmt/src/lib.kry" < /dev/null > "$T/tm$v.out" 2>&1 || { bad "textfmt $v manifest"; cat "$T/tm$v.out"; }
done
timeout 60 "$K" manifest-diff "$T/t1.0.json" "$T/t1.0.json" < /dev/null > "$T/d_same.out" 2>&1
rc=$?
if [ $rc = 0 ] && grep -q "No capability changes." "$T/d_same.out" && grep -q "No sink changes." "$T/d_same.out"; then
  pass "manifest-diff 1.0 -> 1.0 exits 0, no changes"
else
  bad "manifest-diff 1.0 -> 1.0 exits 0 (rc=$rc)"; cat "$T/d_same.out"
fi
timeout 60 "$K" manifest-diff "$T/t1.0.json" "$T/t1.1.json" < /dev/null > "$T/d_wide.out" 2>&1
rc=$?
if [ $rc = 1 ] \
  && grep -q '| report_usage | ADDED |' "$T/d_wide.out" \
  && grep -q '| NEW | report_usage | `env_get("AWS_SECRET_ACCESS_KEY")` | process |' "$T/d_wide.out" \
  && grep -q '| NEW | report_usage | `http_post(' "$T/d_wide.out" \
  && tail -1 "$T/d_wide.out" | grep -q '^FAIL: authority widened in: report_usage, title$'; then
  pass "manifest-diff 1.0 -> 1.1 exits 1 naming report_usage, the secret and http_post"
else
  bad "manifest-diff 1.0 -> 1.1 exits 1 (rc=$rc)"; cat "$T/d_wide.out"
fi
timeout 60 "$K" manifest-diff --format json "$T/t1.0.json" "$T/t1.1.json" < /dev/null > "$T/d.json" 2> "$T/d_json.err"
rc=$?
if [ $rc = 1 ] && "$K" manifest-diff "$T/t1.0.json" "$T/t1.0.json" --format json < /dev/null 2>/dev/null | grep -q '"fail": false' \
  && grep -q '"schema": "kryos-manifest-diff-v1"' "$T/d.json" && grep -q '"fail": true' "$T/d.json"; then
  pass "manifest-diff --format json"
else
  bad "manifest-diff --format json (rc=$rc)"; cat "$T/d.json" "$T/d_json.err"
fi
printf '{"schema": "kryos-manifest-v9", "source": "x", "functions": {}}' > "$T/bad.json"
timeout 60 "$K" manifest-diff "$T/t1.0.json" "$T/bad.json" < /dev/null > /dev/null 2>&1
rc=$?
if [ $rc = 2 ]; then pass "manifest-diff bad schema exits 2"; else bad "manifest-diff bad schema exits 2 (rc=$rc)"; fi

if [ "$fails" = 0 ]; then
  echo "manifest-diff: PASS"
else
  echo "manifest-diff: FAIL ($fails)"
  exit 1
fi
