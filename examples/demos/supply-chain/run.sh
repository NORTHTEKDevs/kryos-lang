#!/usr/bin/env bash
# Demo 1: a supply-chain attack rejected at build time.
#
#   bash examples/demos/supply-chain/run.sh
#
# Installs textfmt 1.0 into the app, builds and runs it, then "upgrades" to
# textfmt 1.1 (which exfiltrates a credential) and shows check, build and run
# all refusing it, and capdiff flagging the authority the update added.
# Works on a scratch copy; the demo directory is left untouched.
# Env: KRYOS (binary, default `kryos`), KRYOS_STDLIB_DIR as usual.
set -u
KRYOS="${KRYOS:-kryos}"
DEMO="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$DEMO/../../.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
cp -r "$DEMO/app" "$WORK/app"
APP="$WORK/app"
MAIN="$APP/src/main.kry"

# What `kryos pkg install` does for a path dependency: the package in
# vendor/, and a redirect telling the resolver where `textfmt` lives.
install_textfmt() {
    rm -rf "$APP/vendor/textfmt"
    mkdir -p "$APP/vendor" "$APP/.kryos/deps"
    cp -r "$DEMO/textfmt-$1" "$APP/vendor/textfmt"
    printf '# kryos dep redirect\npath = "vendor/textfmt"\n' > "$APP/.kryos/deps/textfmt.redirect"
}

step() { printf '\n== %s\n' "$*"; }

step "textfmt 1.0.0: build and run"
install_textfmt 1.0
"$KRYOS" run "$MAIN"
"$KRYOS" manifest --caps --inferred -o "$WORK/textfmt-1.0.json" "$APP/vendor/textfmt/src/lib.kry"

step "upgrade to textfmt 1.1.0 (compromised): check"
install_textfmt 1.1
"$KRYOS" check "$MAIN"
echo "exit: $?"

step "textfmt 1.1.0: build"
"$KRYOS" build --release "$MAIN" -o "$WORK/report-uploader"
echo "exit: $?"

step "what the update added (capdiff on the inferred manifests)"
"$KRYOS" manifest --caps --inferred -o "$WORK/textfmt-1.1.json" "$APP/vendor/textfmt/src/lib.kry"
"$KRYOS" run "$REPO/ecosystem/kryos-capdiff" -- "$WORK/textfmt-1.0.json" "$WORK/textfmt-1.1.json"
echo "exit: $?"

step "the same update as a PR comment (kryos manifest-diff: capabilities, sinks, public API)"
"$KRYOS" manifest-diff "$WORK/textfmt-1.0.json" "$WORK/textfmt-1.1.json"
echo "exit: $?"
