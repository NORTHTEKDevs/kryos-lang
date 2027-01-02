#!/usr/bin/env bash
# browser_natives_gate.sh -- the 1.5.1 natives kryos-browser declares are
# refused without their capabilities on EVERY backend, not only by `check`.
#
# kryos_ffi_calln / kryos_mem_copy need ffi. kryos_net_resolve,
# kryos_tcp_connect_addr and kryos_tcp_recv_within need net:tcp AND ffi (their
# arguments are raw addresses). kryos_time_steady_millis is ambient: it reads
# a clock and nothing the caller passes.
#
# Each tests/bypass/b4_browser_*.kry fixture calls one native under too few
# capabilities. For each we require E0506 naming the missing capability from
# `check` (default, strict), `run` (Cranelift), `build` (Cranelift AOT),
# `build --release` (LLVM) and `build --backend wasm`, and that nothing ran or
# was written. The positive side (the natives working on all three native
# backends) is tests/zero_holes/browser_natives_positive.kry.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"; [ -x "$K" ] || K="compiler/target/release/kryos"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
strip() { sed 's/\x1b\[[0-9;]*m//g'; }
fail=0; n=0

expect_refused() { # <fixture> <native> <capability>
    local f="$1" nat="$2" cap="$3" leg out rc
    local want="E0506.*\`kryos_$nat\` requires \`$cap\`"
    for leg in check check-strict run build build-release build-wasm; do
        rm -f "$TMP"/out*
        case "$leg" in
            check) out="$("$K" check "$f" 2>&1)"; rc=$? ;;
            check-strict) out="$("$K" check --strict-capabilities "$f" 2>&1)"; rc=$? ;;
            run) out="$("$K" run "$f" 2>&1)"; rc=$? ;;
            build) out="$("$K" build "$f" -o "$TMP/out" 2>&1)"; rc=$? ;;
            build-release) out="$("$K" build --release "$f" -o "$TMP/out" 2>&1)"; rc=$? ;;
            build-wasm) out="$("$K" build --backend wasm "$f" -o "$TMP/out.wasm" 2>&1)"; rc=$? ;;
        esac
        out="$(printf '%s' "$out" | strip)"
        n=$((n + 1))
        if [ $rc -eq 0 ]; then
            echo "  FAIL: $(basename "$f") [$leg] succeeded -- the refusal is open"; fail=1
        elif ! printf '%s' "$out" | grep -qE "$want"; then
            echo "  FAIL: $(basename "$f") [$leg] failed, but not with $want:"
            printf '%s\n' "$out" | head -4 | sed 's/^/      /'; fail=1
        elif printf '%s' "$out" | grep -q '^BYPASS-B4-BROWSER-OK'; then
            echo "  FAIL: $(basename "$f") [$leg] executed"; fail=1
        elif ls "$TMP"/out* >/dev/null 2>&1; then
            echo "  FAIL: $(basename "$f") [$leg] wrote an artifact"; fail=1
        fi
    done
}

for nat in ffi_calln mem_copy; do
    expect_refused "tests/bypass/b4_browser_${nat}_compute.kry" "$nat" ffi
done
for nat in net_resolve tcp_connect_addr tcp_recv_within; do
    expect_refused "tests/bypass/b4_browser_${nat}_compute.kry" "$nat" ffi
    expect_refused "tests/bypass/b4_browser_${nat}_tcp.kry" "$nat" ffi
    expect_refused "tests/bypass/b4_browser_${nat}_ffi.kry" "$nat" net:tcp
done

# ffi is required in every mode, permissive included.
for nat in ffi_calln mem_copy; do
    f="tests/bypass/b4_browser_${nat}_compute.kry"; n=$((n + 1))
    out="$("$K" check --capabilities-mode=permissive "$f" 2>&1 | strip)"
    printf '%s' "$out" | grep -qE "E0506.*\`kryos_$nat\` requires \`ffi\`" \
        || { echo "  FAIL: $(basename "$f") [permissive] not refused for ffi"; fail=1; }
done

# Through a dependency: `sock` calls kryos_tcp_recv_within under a
# `[dependencies.caps]` ceiling of [net:tcp]. Declaring ffi is E0510 (over the
# ceiling); not declaring it is E0506 inside the dependency. With ffi added to
# the ceiling the same program runs (the ceiling is what stops it).
APP="$TMP/app"
mkdir -p "$APP/src" "$APP/vendor/sock/src" "$APP/.kryos/deps"
printf '[package]\nname = "app"\nversion = "0.1.0"\n\n[dependencies]\nsock = { path = "vendor/sock" }\n\n[dependencies.caps]\nsock = ["net:tcp"]\n' > "$APP/kryos.toml"
printf '[package]\nname = "sock"\nversion = "0.1.0"\n' > "$APP/vendor/sock/kryos.toml"
printf '# kryos dep redirect\npath = "vendor/sock"\n' > "$APP/.kryos/deps/sock.redirect"
printf 'use sock::{poll_once}\n\n@capabilities(net:tcp, ffi)\nfn main() {\n    println("DEP-RAN " + to_string(poll_once(-1)))\n}\n' > "$APP/src/main.kry"
dep_lib() { # <caps>
    printf 'extern "C" {\n    fn kryos_tcp_recv_within(fd: i64, buf: i64, len: i64, ms: i64) -> i64\n}\n\n@capabilities(%s)\npub fn poll_once(fd: i64) -> i64 {\n    return kryos_tcp_recv_within(fd, 0, 0, 0)\n}\n' "$1" > "$APP/vendor/sock/src/lib.kry"
}
dep_refused() { # <label> <regex>
    local leg out rc
    for leg in check run build-release; do
        rm -f "$TMP"/dep_out*
        case "$leg" in
            check) out="$("$K" check "$APP/src/main.kry" 2>&1)"; rc=$? ;;
            run) out="$("$K" run "$APP/src/main.kry" 2>&1)"; rc=$? ;;
            build-release) out="$("$K" build --release "$APP/src/main.kry" -o "$TMP/dep_out" 2>&1)"; rc=$? ;;
        esac
        out="$(printf '%s' "$out" | strip)"; n=$((n + 1))
        if [ $rc -eq 0 ] || ! printf '%s' "$out" | grep -qE "$2" || printf '%s' "$out" | grep -q '^DEP-RAN' \
            || ls "$TMP"/dep_out* >/dev/null 2>&1; then
            echo "  FAIL: dependency $1 [$leg] not refused with $2:"
            printf '%s\n' "$out" | head -4 | sed 's/^/      /'; fail=1
        fi
    done
}
dep_lib "net:tcp, ffi"
dep_refused "declaring ffi over a [net:tcp] ceiling" 'E0510.*dependency `sock` exceeds its capability ceiling'
dep_lib "net:tcp"
dep_refused "calling the native without ffi" 'E0506.*`kryos_tcp_recv_within` requires `ffi`'
dep_lib "net:tcp, ffi"
sed -i 's/^sock = \["net:tcp"\]$/sock = ["net:tcp", "ffi"]/' "$APP/kryos.toml"
n=$((n + 1))
out="$("$K" run "$APP/src/main.kry" 2>&1 | strip)"
printf '%s' "$out" | grep -q '^DEP-RAN -1' \
    || { echo "  FAIL: control (ceiling [net:tcp, ffi]) did not run:"; printf '%s\n' "$out" | head -4; fail=1; }

if [ $fail -eq 0 ]; then
    echo "browser-natives: PASS ($n checks: 11 fixtures x 6 legs, 2 permissive, 2 dependency cases x 3 legs, 1 control)"
    exit 0
fi
echo "browser-natives: FAIL"
exit 1
