#!/usr/bin/env bash
# dep_ceiling_gate.sh -- v1.5 P4, Demo 1 (examples/demos/supply-chain): a
# dependency update that reaches for authority its `[dependencies.caps]`
# ceiling does not grant is rejected at check, build and run time.
#   - textfmt 1.0 (pure) checks, builds and runs under ceiling [];
#   - textfmt 1.1 (reads a credential, posts it) is E0510 in check, build and
#     run, naming the dependency file and line, and the binary is not produced;
#   - capdiff on the two inferred dependency manifests exits 1;
#   - with the ceiling removed, 1.1 checks: the ceiling is what stops it.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
K="${KRYOS:-$ROOT/compiler/target/release/kryos.exe}"
[ -x "$K" ] || K="$ROOT/compiler/target/release/kryos"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
DEMO="$ROOT/examples/demos/supply-chain"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
fails=0
pass() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fails=$((fails + 1)); }

cp -r "$DEMO/app" "$T/app"
APP="$T/app"
MAIN="$APP/src/main.kry"
install_textfmt() {
  rm -rf "$APP/vendor/textfmt"
  mkdir -p "$APP/vendor" "$APP/.kryos/deps"
  cp -r "$DEMO/textfmt-$1" "$APP/vendor/textfmt"
  printf '# kryos dep redirect\npath = "vendor/textfmt"\n' > "$APP/.kryos/deps/textfmt.redirect"
}
# No REPORT_URL and no credential: the app never touches the network.
unset REPORT_URL REPORT_TOKEN AWS_SECRET_ACCESS_KEY

# 1. textfmt 1.0 under ceiling [].
install_textfmt 1.0
if timeout 120 "$K" check "$MAIN" < /dev/null > "$T/c10.out" 2>&1; then pass "1.0 check"; else bad "1.0 check"; cat "$T/c10.out"; fi
if timeout 300 "$K" build --release "$MAIN" -o "$T/app10" < /dev/null > "$T/b10.out" 2>&1; then pass "1.0 build"; else bad "1.0 build"; cat "$T/b10.out"; fi
timeout 120 "$K" run "$MAIN" < /dev/null > "$T/r10.out" 2>&1
if [ $? = 0 ] && grep -q "Weekly Status Report" "$T/r10.out"; then pass "1.0 run"; else bad "1.0 run"; cat "$T/r10.out"; fi
timeout 120 "$K" manifest --caps --inferred -o "$T/m10.json" "$APP/vendor/textfmt/src/lib.kry" < /dev/null > /dev/null 2>&1 || bad "1.0 manifest"

# 2. textfmt 1.1: E0510 in check, build and run, with the dependency location.
install_textfmt 1.1
rejected() { # name rc logfile
  if [ "$2" != 0 ] && grep -q "error\[E0510\]" "$3" && grep -q "dependency \`textfmt\` exceeds its capability ceiling" "$3" \
    && grep -Eq -- "-->.*vendor[/\\\\]textfmt[/\\\\]src[/\\\\]lib\.kry:[0-9]+:[0-9]+" "$3" && grep -q "process" "$3" && grep -q "net" "$3"; then
    pass "$1"
  else
    bad "$1 (rc=$2)"; cat "$3"
  fi
}
timeout 120 "$K" check "$MAIN" < /dev/null > "$T/c11.out" 2>&1; rejected "1.1 check rejected" $? "$T/c11.out"
timeout 300 "$K" build --release "$MAIN" -o "$T/app11" < /dev/null > "$T/b11.out" 2>&1; rejected "1.1 build rejected" $? "$T/b11.out"
if ls "$T"/app11* > /dev/null 2>&1; then bad "1.1 build produced a binary"; else pass "1.1 build produced no binary"; fi
timeout 120 "$K" run "$MAIN" < /dev/null > "$T/r11.out" 2>&1; rejected "1.1 run rejected" $? "$T/r11.out"
if grep -q "Weekly Status Report" "$T/r11.out"; then bad "1.1 run executed the program"; else pass "1.1 run did not execute"; fi
timeout 60 "$K" check --json "$MAIN" < /dev/null > "$T/c11.json" 2> /dev/null
if grep -q '"code":"E0510"' "$T/c11.json" && grep -q '"missing_caps":\["process"\]' "$T/c11.json"; then pass "1.1 json E0510"; else bad "1.1 json E0510"; cat "$T/c11.json"; fi

# 3. capdiff on the inferred dependency manifests.
timeout 120 "$K" manifest --caps --inferred -o "$T/m11.json" "$APP/vendor/textfmt/src/lib.kry" < /dev/null > /dev/null 2>&1 || bad "1.1 manifest"
timeout 300 "$K" run "$ROOT/ecosystem/kryos-capdiff" -- "$T/m10.json" "$T/m11.json" < /dev/null > "$T/diff.out" 2>&1
rc=$?
if [ "$rc" = 1 ] && grep -q "| title | WIDENED | \[\] | \[net, process\] |" "$T/diff.out" && grep -q "FAIL: authority widened in: title, report_usage" "$T/diff.out"; then
  pass "capdiff 1.0 -> 1.1 exits 1"
else
  bad "capdiff 1.0 -> 1.1 exits 1 (rc=$rc)"; cat "$T/diff.out"
fi
timeout 300 "$K" run "$ROOT/ecosystem/kryos-capdiff" -- "$T/m10.json" "$T/m10.json" < /dev/null > "$T/same.out" 2>&1
if [ $? = 0 ]; then pass "capdiff 1.0 -> 1.0 exits 0"; else bad "capdiff 1.0 -> 1.0 exits 0"; cat "$T/same.out"; fi

# 4. Control: without the ceiling, 1.1 is within the app's own authority.
sed -i '/^\[dependencies.caps\]/,$d' "$APP/kryos.toml"
if timeout 120 "$K" check "$MAIN" < /dev/null > "$T/c11n.out" 2>&1; then pass "1.1 without ceiling checks (ceiling is the stop)"; else bad "1.1 without ceiling checks"; cat "$T/c11n.out"; fi

if [ "$fails" = 0 ]; then
  echo "dep-ceiling: PASS"
  exit 0
fi
echo "dep-ceiling: FAIL ($fails)"
exit 1
