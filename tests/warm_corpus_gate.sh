#!/usr/bin/env bash
# warm_corpus_gate.sh -- a warm CompileSession (kryos watch, the LSP) must
# produce exactly what a cold compile does (v1.5 P6b).
#
# Runs the ignored test `warm_corpus_matches_cold` in
# compiler/crates/kryos-driver/tests/lower_cache.rs: every example and every
# tests/zero_holes fixture is compiled to a Cranelift object cold, then twice
# through one session that the previous fixture left warm (so the first warm
# compile replays a different program's lowering prefix and machine code).
# MIR, diagnostics and object bytes must be identical. KRYOS_CODE_CACHE_CHECK
# makes Cranelift recompile every function it takes from the session cache
# and assert the cached code equals the fresh one.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
export KRYOS_CODE_CACHE_CHECK=1
cd "$ROOT/compiler" || exit 2
out="$(cargo test -q --release -j "${CARGO_JOBS:-1}" -p kryos-driver --test lower_cache warm_corpus_matches_cold -- --ignored --nocapture 2>&1)"
rc=$?
log="${WARM_CORPUS_LOG:-${TMPDIR:-/tmp}/warm_corpus_gate.log}"
printf "%s\n" "$out" > "$log"
printf "%s\n" "$out" | grep -E "warm corpus:|warm compiles differ|panicked|test result"
echo "full output: $log"
if [ "$rc" -eq 0 ]; then
    echo "warm_corpus_gate: PASS"
else
    echo "warm_corpus_gate: FAIL (rc=$rc)"
fi
exit "$rc"
