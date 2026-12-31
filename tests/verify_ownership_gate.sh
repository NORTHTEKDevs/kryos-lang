#!/usr/bin/env bash
# Ownership verifier gate (v1.5 Phase 1, docs/mir-ownership-spec.md section 6).
# Usage: verify_ownership_gate.sh [--update]
# Compiles every tests/zero_holes/*.kry fixture and every ownership-matrix program to MIR
# (`kryos build --emit-mir`, debug = JIT/Cranelift MIR, and `--release --emit-mir` = LLVM MIR)
# with KRYOS_VERIFY_OWNERSHIP=report and collects one "<file> <mode> <fn> <rule>" line per
# finding (sorted, unique). Ratchet against tests/verify_ownership/BASELINE.txt: a finding not
# listed FAILs; a listed finding no longer produced FAILs too (remove it). --update rewrites
# the baseline from this run.
set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
K="${KRYOS_BIN:-$root/compiler/target/release/kryos}"; [ -x "$K" ] || K="$root/compiler/target/release/kryos.exe"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$root/compiler/stdlib}" NO_COLOR=1 KRYOS_VERIFY_OWNERSHIP=report
base="$root/tests/verify_ownership/BASELINE.txt"
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
python "$root/tools/ownership_matrix/gen.py" "$tmp/rows" >/dev/null || { echo "FAIL: matrix generator"; exit 1; }
: > "$tmp/found"
n=0
# v1.5 Task 7: deny mode stops every compile, so the corpus also covers the programs the
# other gates only run or check (a sweep of the repo found false ICEs and leaks there).
extra=$(cd "$root" && ls tests/conformance/*.kry tests/smoke/*.kry compiler/self-host/*.kry; cd "$root" && find examples -name '*.kry' | sort)
for f in "$root"/tests/zero_holes/*.kry "$tmp"/rows/*.kry $(for e in $extra; do echo "$root/$e"; done); do
  case "$f" in
    "$root"/tests/zero_holes/*|"$tmp"/*) name=$(basename "$f" .kry) ;;
    *) name=${f#"$root"/} ;;
  esac
  n=$((n+1))
  for mode in debug release; do
    flag=""; [ $mode = release ] && flag="--release"
    (cd "$(dirname "$f")" && "$K" build $flag --emit-mir "$f" -o "$tmp/out.mir") > /dev/null 2> "$tmp/err" < /dev/null || echo "$name $mode" >> "$tmp/nocompile"
    tr -d '\r' < "$tmp/err" | sed -n -E "s/^kryos: ownership-verify: ([a-z-]+) in ([^ ]+) bb.*/$name $mode \2 \1/p" >> "$tmp/found"
  done
done
sort -u "$tmp/found" > "$tmp/now"
if [ "${1:-}" = "--update" ]; then
  mkdir -p "$(dirname "$base")"; cp "$tmp/now" "$base"
  echo "verify-ownership: baseline updated -- $(wc -l < "$base") findings over $n programs"
  exit 0
fi
touch "$base"
new=$(comm -23 "$tmp/now" <(tr -d '\r' < "$base" | sort -u))
gone=$(comm -13 "$tmp/now" <(tr -d '\r' < "$base" | sort -u))
[ -n "$new" ] && { echo "$new" | sed 's/^/NEW /'; }
[ -n "$gone" ] && { echo "$gone" | sed 's/^/FIXED (remove from BASELINE) /'; }
if [ -n "$new$gone" ]; then
  echo "verify-ownership: FAIL -- $(echo -n "$new" | grep -c .) new, $(echo -n "$gone" | grep -c .) fixed-but-listed"
  exit 1
fi
echo "verify-ownership: PASS -- $n programs, $(wc -l < "$tmp/now") known findings"
