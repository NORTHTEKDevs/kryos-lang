#!/usr/bin/env bash
# 1.4.1 per-batch gate (docs/plans/v1.4.1-ownership-followup.md, Global Constraints).
# Run ALONE (it uses the release binary throughout; never rebuild while it runs).
# Usage: bash tools/loop/batch_gate.sh <out-dir>
# Needs compiler/target/release/kryos built. Writes <out-dir>/summary.txt; every
# line must say rc=0, zero_holes must show 0 FAIL, and the last line is ALLDONE.
set -u
R="$(cd "$(dirname "$0")/../.." && pwd)"
O="${1:?usage: batch_gate.sh <out-dir>}"
mkdir -p "$O"
rm -f "$O/summary.txt" "$O/zh_fail.log"
cd "$R"
export KRYOS_STDLIB_DIR="$R/compiler/stdlib"
export PATH="$R/compiler/target/release:$PATH"
unset KRYOS_FREE_DIAG
rec() { echo "$1 rc=$2 $3" >> "$O/summary.txt"; }

for g in tests/ownership_matrix_gate.sh tests/type_soundness.sh tests/no_double_free.sh tests/mem_balance_gate.sh \
  tests/mem_raw_alloc_gate.sh tests/mem_enum_array_push_gate.sh tests/minilisp_gate.sh tests/mem_leakmode_unwind_gate.sh tests/value_copy_leak_pin.sh \
  tests/fmt_deep_leak_pin.sh tests/security_gate.sh tools/loop/escape_status.sh tests/bypass_gate.sh tests/browser_natives_gate.sh tests/crt_static_gate.sh tests/link_cwd_gate.sh \
  tests/authority_surface_gate.sh tests/inferred_soundness.sh tests/capability_matrix_gate.sh tests/diagnostics_gate.sh \
  tests/postgres_types_pin.sh tests/invalid_utf8_postgres_pin.sh tests/decl_order_gate.sh tests/concurrency_smoke.sh \
  tests/docs_claude_narrow_int_gate.sh tests/docs_stability_stale_gate.sh tests/docs_status_gate.sh \
  tests/hardrule6_doc_pin.sh tools/loop/check-docs-truth.sh tools/loop/check-escapes-documented.sh \
  tools/loop/check-threat-model-claims.sh tests/ecosystem_check.sh tests/jit_symbols_gate.sh \
  tests/verify_ownership_gate.sh tests/broker_gate.sh tests/broker_caps_parity_gate.sh tests/mem_diff_gate.sh tests/json_diagnostics_gate.sh tests/dep_ceiling_gate.sh tests/manifest_diff_gate.sh \
  tests/smt_verify_gate.sh; do
  n=$(basename "$g" .sh)
  bash "$g" > "$O/g_$n.log" 2>&1 < /dev/null
  rec "$g" $? "$(tail -1 "$O/g_$n.log" | tr -d '\r' | cut -c1-150)"
done

# Self-host sources (CI selfhost-stage1 job; PR #47 lesson).
sf=0
for f in compiler/self-host/*.kry; do
  kryos check "$f" > "$O/sh_tmp.log" 2>&1 < /dev/null || { sf=$((sf+1)); echo "== $f" >> "$O/selfhost_fail.log"; cat "$O/sh_tmp.log" >> "$O/selfhost_fail.log"; }
done
rec "self-host check" $sf "($sf files failed)"
kryos run compiler/self-host/stage1_mini_parser.kry > "$O/stage1.log" 2>&1 < /dev/null
rec "stage1_mini_parser" $? "$(tail -1 "$O/stage1.log" | tr -d '\r')"

python tools/docs-examples/check.py > "$O/docs_examples.log" 2>&1 < /dev/null
rec "docs-examples" $? "$(tail -1 "$O/docs_examples.log" | tr -d '\r')"

p=0; f=0
for k in tests/zero_holes/*.kry; do
  b=$(basename "$k" .kry)
  if bash tests/zero_holes/run_gate.sh "$b" > "$O/zh_tmp.log" 2>&1 < /dev/null && ! grep -q '^FAIL' "$O/zh_tmp.log"; then
    p=$((p+1))
  else
    f=$((f+1)); grep '^FAIL' "$O/zh_tmp.log" >> "$O/zh_fail.log"
  fi
done
rec "zero_holes" $f "$p PASS $f FAIL"

(cd compiler && cargo test -q --workspace --no-fail-fast -j 2) > "$O/cargo_test.log" 2>&1 < /dev/null
rec "cargo test" $? "$(grep -E '^test result' "$O/cargo_test.log" | grep -v ' 0 failed' | head -3 | tr '\n' ' ')"
echo ALLDONE >> "$O/summary.txt"
