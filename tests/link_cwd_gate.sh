#!/usr/bin/env bash
# link_cwd_gate.sh -- link.exe looks for a bare library name (kernel32.lib,
# msvcrt.lib, ...) in its current directory before /LIBPATH and %LIB%, so a
# library planted in the directory a user builds from replaced the system one
# (1.5.0 and 1.5.1: LNK1107 on a garbage file, code injection on a real one).
# The link now runs in link.exe's own directory with every path absolute.
#
# For each planted garbage .lib (one per build, in the build's cwd), hello
# built with `build` (Cranelift) and `build --release` (LLVM) into a RELATIVE
# -o path must link, land under the cwd and print hello.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) ;; *) echo "link-cwd: SKIP (Windows MSVC only)"; exit 0;; esac
K="$(cd "$(dirname "${KRYOS_BIN:-compiler/target/release/kryos.exe}")" && pwd)/kryos.exe"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
fail=0
bad() { echo "  FAIL: $*"; fail=1; }

rows=0
for lib in kernel32.lib msvcrt.lib vcruntime.lib ucrt.lib legacy_stdio_definitions.lib \
           ntdll.lib ws2_32.lib kryos_rt.lib kryos_stdlib_native.lib; do
    for leg in build build-release; do
        d="$TMP/$leg-$lib"; mkdir -p "$d/out"
        printf 'fn main() {\n    println("hello")\n}\n' > "$d/hello.kry"
        printf 'planted by link_cwd_gate, not a library\n' > "$d/$lib"
        flags=""; [ "$leg" = build-release ] && flags="--release"
        (cd "$d" && "$K" build $flags hello.kry -o out/hello.exe) > "$d/log" 2>&1
        rc=$?
        rows=$((rows + 1))
        if [ $rc -ne 0 ]; then bad "$leg with a planted $lib: rc=$rc $(grep -o 'LNK[0-9]*.*' "$d/log" | head -1)"; continue; fi
        [ -f "$d/out/hello.exe" ] || { bad "$leg with a planted $lib: no out/hello.exe under the cwd"; continue; }
        got="$("$d/out/hello.exe" 2>&1 | tr -d '\r')"
        [ "$got" = hello ] || bad "$leg with a planted $lib: printed [$got]"
    done
done

if [ $fail -eq 0 ]; then echo "link-cwd: PASS ($rows builds, planted libraries ignored)"; else echo "link-cwd: FAIL"; fi
exit $fail
