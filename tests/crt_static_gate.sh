#!/usr/bin/env bash
# crt_static_gate.sh -- KRYOS_CRT=static (1.5.1, Windows MSVC): the program
# carries its C runtime inside, so it starts on a machine without the Visual
# C++ package. kryos-browser's tools/needs.py refuses an exe that imports
# vcruntime / msvcp / msvcr / ucrtbase / api-ms-win-crt / concrt / vcomp.
#
#   1. build kryos_rt.lib and kryos_stdlib_native.lib with +crt-static into
#      target/crt-static/ (skip with CRT_STATIC_PREBUILT=1 when they exist);
#   2. hello and the browser-natives fixture, linked with KRYOS_CRT=static by
#      `build` (Cranelift) and `build --release` (LLVM): they run, print what
#      the DLL-CRT build prints, and import no C runtime DLL;
#   3. the default link is unchanged: it still imports the DLL CRT;
#   4. a bad KRYOS_CRT value is an error and writes no exe.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) ;; *) echo "crt-static: SKIP (Windows MSVC only)"; exit 0;; esac
K="${KRYOS_BIN:-compiler/target/release/kryos.exe}"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
PY="$(command -v python3 || command -v python)"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
strip() { sed 's/\x1b\[[0-9;]*m//g'; }
fail=0
bad() { echo "  FAIL: $*"; fail=1; }

# The import reader itself: both import directories, delay-load included.
"$PY" -I tests/pe_imports_test.py > "$TMP/pe_test.log" 2>&1 || { bad "tests/pe_imports_test.py"; cat "$TMP/pe_test.log"; }

LIBS="compiler/target/crt-static/x86_64-pc-windows-msvc/release"
if [ "${CRT_STATIC_PREBUILT:-0}" != 1 ]; then
    (cd compiler && CARGO_TARGET_DIR=target/crt-static RUSTFLAGS="-C target-feature=+crt-static" \
        cargo build -j 1 --release --target x86_64-pc-windows-msvc -p kryos-rt -p kryos-stdlib-native) \
        > "$TMP/libs.log" 2>&1 || { bad "building the +crt-static libraries"; tail -20 "$TMP/libs.log"; exit 1; }
fi
for l in kryos_rt.lib kryos_stdlib_native.lib; do
    [ -f "$LIBS/$l" ] || { bad "$LIBS/$l missing"; exit 1; }
done

printf 'fn main() {\n    println("hello static")\n}\n' > "$TMP/hello.kry"
progs="$TMP/hello.kry tests/zero_holes/browser_natives_positive.kry"
for prog in $progs; do
    name="$(basename "$prog" .kry)"
    want="$("$K" run "$prog" 2>&1 | strip)"
    for leg in build build-release; do
        flag=""; [ "$leg" = build-release ] && flag="--release"
        exe="$TMP/${name}_${leg}.exe"
        if ! KRYOS_CRT=static "$K" build $flag "$prog" -o "$exe" > "$TMP/b.log" 2>&1; then
            bad "$name [$leg] KRYOS_CRT=static build failed:"; strip < "$TMP/b.log" | head -8; continue
        fi
        got="$("$exe" 2>&1)"
        [ "$got" = "$want" ] || { bad "$name [$leg] static exe printed something else:"; printf '%s\n' "$got" | head -4; }
        if imports="$("$PY" tests/pe_imports.py "$exe" --no-crt --no-delay 2> "$TMP/crt.err")"; then
            echo "  ok   $name [$leg] imports: $(printf '%s' "$imports" | tr '\n' ' ')"
        else
            bad "$name [$leg] $(cat "$TMP/crt.err")"
        fi
    done
done

"$K" build --release "$TMP/hello.kry" -o "$TMP/dyn.exe" > /dev/null 2>&1 || bad "default build failed"
if "$PY" tests/pe_imports.py "$TMP/dyn.exe" --no-crt > /dev/null 2>&1; then
    bad "the default (DLL CRT) link no longer imports the C runtime: the default changed"
else
    echo "  ok   default link still uses the DLL CRT"
fi

out="$(KRYOS_CRT=mt "$K" build --release "$TMP/hello.kry" -o "$TMP/bad.exe" 2>&1 | strip)"
printf '%s' "$out" | grep -q 'KRYOS_CRT must be `static` or `dynamic`, got `mt`' || bad "KRYOS_CRT=mt not rejected: $out"
[ -f "$TMP/bad.exe" ] && bad "KRYOS_CRT=mt wrote an exe"

if [ $fail -eq 0 ]; then echo "crt-static: PASS"; exit 0; fi
echo "crt-static: FAIL"; exit 1
