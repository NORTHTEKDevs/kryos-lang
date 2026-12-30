#!/usr/bin/env bash
# manifest_diff_gate.sh -- v1.5 P5: semantic manifest diffs.
#   - `kryos manifest --caps --inferred` lists gated call sites (sinks) and the
#     file's public API, and capdiff still reads that extended manifest with
#     its exit codes unchanged (0 unchanged, 1 widened);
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

if [ "$fails" = 0 ]; then
  echo "manifest-diff: PASS"
else
  echo "manifest-diff: FAIL ($fails)"
  exit 1
fi
