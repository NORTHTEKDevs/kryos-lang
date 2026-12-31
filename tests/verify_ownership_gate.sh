#!/usr/bin/env bash
# Ownership verifier gate (v1.5 Phase 1, docs/mir-ownership-spec.md section 6).
# Usage: verify_ownership_gate.sh [--update | --update-nocompile]
# Compiles every tests/zero_holes/*.kry fixture and every ownership-matrix program to MIR
# (`kryos build --emit-mir`, debug = JIT/Cranelift MIR, and `--release --emit-mir` = LLVM MIR)
# with KRYOS_VERIFY_OWNERSHIP=report and collects one "<file> <mode> <fn> <rule>" line per
# finding (sorted, unique). Ratchet against tests/verify_ownership/BASELINE.txt: a finding not
# listed FAILs; a listed finding no longer produced FAILs too (remove it). --update rewrites
# the baseline from this run.
# v1.6 B5: a program that does not compile is checked against
# tests/verify_ownership/NOCOMPILE.txt ("<file> <mode>", the expected rejections) the same way,
# so a compile failure can no longer hide a program from the verifier. --update-nocompile
# rewrites only that list (the findings are still ratcheted).
set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
K="${KRYOS_BIN:-$root/compiler/target/release/kryos}"; [ -x "$K" ] || K="$root/compiler/target/release/kryos.exe"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$root/compiler/stdlib}" NO_COLOR=1 KRYOS_VERIFY_OWNERSHIP=report
base="$root/tests/verify_ownership/BASELINE.txt"
nocomp="$root/tests/verify_ownership/NOCOMPILE.txt"
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
python "$root/tools/ownership_matrix/gen.py" "$tmp/rows" >/dev/null || { echo "FAIL: matrix generator"; exit 1; }
: > "$tmp/found"
: > "$tmp/nocompile"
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
    # awk -v, not sed: $name is a path with '/' for the non-zero_holes corpus, which broke
    # the s/// and silently dropped every finding there (v1.6 B5). A compiler crash is a
    # finding too, never an expected rejection.
    tr -d '\r' < "$tmp/err" | awk -v nm="$name" -v md="$mode" '
      /^kryos: ownership-verify: [a-z-]+ in [^ ]+ bb/ { print nm, md, $5, $3; next }
      /internal compiler error|panicked at/ && !ice { print nm, md, "-", "ice"; ice = 1 }' >> "$tmp/found"
  done
done
sort -u "$tmp/found" > "$tmp/now"
sort -u "$tmp/nocompile" > "$tmp/nocomp_now"
if [ "${1:-}" = "--update" ]; then
  mkdir -p "$(dirname "$base")"; cp "$tmp/now" "$base"; cp "$tmp/nocomp_now" "$nocomp"
  echo "verify-ownership: baseline updated -- $(wc -l < "$base") findings, $(wc -l < "$nocomp") expected rejections over $n programs"
  exit 0
fi
if [ "${1:-}" = "--update-nocompile" ]; then
  mkdir -p "$(dirname "$nocomp")"; cp "$tmp/nocomp_now" "$nocomp"
  echo "verify-ownership: NOCOMPILE.txt updated -- $(wc -l < "$nocomp") expected rejections"
fi
touch "$base" "$nocomp"
ratchet() { # $1 = this run (sorted), $2 = listed file, $3 = label
  local new gone
  new=$(comm -23 "$1" <(tr -d '\r' < "$2" | sort -u))
  gone=$(comm -13 "$1" <(tr -d '\r' < "$2" | sort -u))
  [ -n "$new" ] && { echo "$new" | sed "s/^/NEW $3 /"; }
  [ -n "$gone" ] && { echo "$gone" | sed "s/^/STALE $3 (remove from $(basename "$2")) /"; }
  [ -z "$new$gone" ]
}
fail=0
ratchet "$tmp/now" "$base" finding || fail=1
ratchet "$tmp/nocomp_now" "$nocomp" nocompile || fail=1
if [ $fail -ne 0 ]; then
  echo "verify-ownership: FAIL"
  exit 1
fi
echo "verify-ownership: PASS -- $n programs, $(wc -l < "$tmp/now") known findings, $(wc -l < "$tmp/nocomp_now") expected rejections"
