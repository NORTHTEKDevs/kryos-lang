#!/usr/bin/env bash
# broker_gate.sh -- ecosystem/kryos-tool-broker proves its own tests ran.
#
# 1. `kryos test --path` over the package must report "N passed, 0 failed"
#    with N equal to the number of @test functions in its tests/ directory:
#    `kryos test` skips a file that does not compile and still exits 0, so a
#    green exit code alone can hide every test of that file.
# 2. Each test file's `main` driver is built with LLVM AOT and run; it must
#    exit 0 and print its "k/k ... passed" line.
# 3. verify_log.kry, the external verifier, must accept a real log, refuse a
#    tampered one and the wrong key, and with --require-signed refuse a log
#    with an unsigned tail.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
K="${KRYOS:-$ROOT/compiler/target/release/kryos.exe}"
[ -x "$K" ] || K="$ROOT/compiler/target/release/kryos"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
PKG="$ROOT/ecosystem/kryos-tool-broker"
T="$(mktemp -d)"
# The package tests name their logs with this tag, so concurrent runs never
# share (or delete) each other's logs; clean ours up on exit.
export KRYOS_BROKER_TEST_TAG="gate$$"
LOGDIR="${TEMP:-${TMPDIR:-/tmp}}"
trap 'rm -rf "$T"; rm -f "$LOGDIR"/kryos-broker-test-gate$$-*.log' EXIT
fail=0
bad() { echo "broker-gate: FAIL -- $1"; fail=1; }

# ---- 1. the test runner ran every test ------------------------------------
want=$(cat "$PKG"/tests/test_*.kry | grep -c '^@test')
out="$(cd "$PKG" && timeout 900 "$K" test --path . 2>&1)"
rc=$?
summary="$(printf '%s\n' "$out" | sed 's/\x1b\[[0-9;]*m//g' | grep -E '^Tests:' | tail -1)"
got=$(printf '%s\n' "$summary" | sed -n 's/^Tests: \([0-9]*\) passed.*/\1/p')
failed=$(printf '%s\n' "$summary" | sed -n 's/.* \([0-9]*\) failed.*/\1/p')
if [ $rc -ne 0 ] || [ "${failed:-x}" != "0" ] || [ "${got:-0}" != "$want" ]; then
  bad "kryos test rc=$rc, '$summary', expected $want passed"
  printf '%s\n' "$out" | tail -8
fi

# ---- 2. every driver under AOT ---------------------------------------------
for f in "$PKG"/tests/test_*.kry; do
  n=$(basename "$f" .kry)
  k=$(grep -c '^@test' "$f")
  if ! (cd "$PKG" && timeout 900 "$K" build --release "tests/$n.kry" -o "$T/$n.exe" > "$T/$n.build" 2>&1); then
    bad "$n: AOT build failed"; tail -5 "$T/$n.build"; continue
  fi
  o="$(cd "$PKG" && timeout 300 "$T/$n.exe" 2>&1)"
  r=$?
  # Count the PASS lines main printed, one per @test it actually called.
  ran=$(printf '%s\n' "$o" | grep -c '^PASS test_')
  if [ $r -ne 0 ] || [ "$ran" != "$k" ] || ! printf '%s\n' "$o" | grep -q "^$k/$k .* passed$"; then
    bad "$n: AOT run rc=$r, $ran PASS lines, expected $k"; printf '%s\n' "$o" | tail -3
  fi
done

# ---- 3. the external verifier ------------------------------------------------
V="$T/verify_log.exe"
D="$T/log_driver.exe"
if ! (cd "$PKG" && timeout 900 "$K" build --release verify_log.kry -o "$V" > "$T/v.build" 2>&1 &&
      timeout 900 "$K" build --release tests/log_driver.kry -o "$D" > "$T/d.build" 2>&1); then
  bad "verifier or log driver failed to build"; tail -5 "$T/v.build" "$T/d.build"
else
  expect() { # expect <rc> <label> <verifier args...>
    local want_rc=$1 label=$2; shift 2
    timeout 120 "$V" "$@" > "$T/v.out" 2>&1
    local r=$?
    # Each exit code must come with the verifier's own verdict line, so a
    # crash that happens to exit 1 cannot pass as a detected tamper.
    local line="OK"
    [ "$want_rc" -eq 1 ] && line="FAIL: "
    [ "$want_rc" -eq 2 ] && line="usage: "
    if [ $r -ne "$want_rc" ] || ! grep -q "^$line" "$T/v.out"; then
      bad "verify_log $label: rc=$r, expected $want_rc with '$line'"; tail -4 "$T/v.out"
    fi
  }
  pub=$(timeout 120 "$D" "$T/signed.log" signed | sed -n 's/^pub=//p')
  pub2=$(timeout 120 "$D" "$T/other.log" signed | sed -n 's/^pub=//p')
  tpub=$(timeout 120 "$D" "$T/tail.log" tail | sed -n 's/^pub=//p')
  if [ ${#pub} -ne 64 ] || [ ${#pub2} -ne 64 ] || [ ${#tpub} -ne 64 ]; then
    bad "log driver did not print a 64-hex key"
  else
    grep -q 'secret-argument' "$T/signed.log" && bad "a dispatch argument reached the log"
    expect 0 "good signed log" "$T/signed.log" "$pub"
    expect 0 "good signed log --require-signed" "$T/signed.log" "$pub" --require-signed
    expect 1 "wrong key" "$T/signed.log" "$pub2"
    expect 0 "unsigned tail (no flag)" "$T/tail.log" "$tpub"
    expect 1 "unsigned tail --require-signed" "$T/tail.log" "$tpub" --require-signed
    sed '4s/"agent"/"agenT"/' "$T/signed.log" > "$T/edit.log"
    cmp -s "$T/signed.log" "$T/edit.log" && bad "tamper step changed nothing"
    expect 1 "edited record" "$T/edit.log" "$pub"
    sed '2d' "$T/signed.log" > "$T/del.log"
    expect 1 "deleted record" "$T/del.log" "$pub"
    : > "$T/empty.log"
    expect 1 "empty log --require-signed" "$T/empty.log" "$pub" --require-signed
    sed '1d' "$T/signed.log" > "$T/noopen.log"
    expect 1 "open record cut" "$T/noopen.log" "$pub"
    expect 2 "usage" "$T/signed.log"
    expect 2 "non-hex key" "$T/signed.log" "zz"
  fi
fi

if [ $fail -ne 0 ]; then exit 1; fi
echo "broker-gate: PASS -- $want tests ran, $(ls "$PKG"/tests/test_*.kry | wc -l) AOT drivers, verifier 11 cases"
