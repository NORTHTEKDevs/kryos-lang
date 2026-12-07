#!/usr/bin/env bash
# Zero-holes gate runner (v1.4). Usage: run_gate.sh <prefix> [root]
# Runs every tests/zero_holes/<prefix>*.kry on the JIT (`kryos run`), Cranelift AOT (`kryos build`)
# and LLVM AOT (`kryos build --release`) and checks the fixture's header lines:
#   // expect-out: <stdout with lines joined by " | ">
#   // expect-rc: <exit code>                 (default 0)
#   // expect-err: <substring of stderr>      (runtime stderr, every backend)
#   // expect-check: <error code>             (the program must be rejected at check with this code; no run)
#   // expect-test: <substring of `kryos test` output>  (runs `kryos test`; must exit 0)
set -u
prefix="${1:?prefix}"; root="${2:-$(cd "$(dirname "$0")/../.." && pwd)}"
K="${KRYOS_BIN:-$root/compiler/target/release/kryos}"; [ -x "$K" ] || K="$root/compiler/target/release/kryos.exe"
export NO_COLOR=1
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
fail=0; n=0
caller_diag="${KRYOS_FREE_DIAG:-}"
hdr() { sed -n "s|^// $1: ||p" "$2" | head -1 | tr -d '\r'; }
for f in "$root"/tests/zero_holes/"$prefix"*.kry; do
  [ -e "$f" ] || continue; n=$((n+1)); b=$(basename "$f" .kry)
  chk=$(hdr expect-check "$f")
  if [ -n "$chk" ]; then
    out=$("$K" check "$f" 2>&1); rc=$?
    if [ $rc -eq 0 ] || ! grep -q "error\[$chk\]" <<<"$out"; then
      echo "FAIL $b: expected check error $chk, got rc=$rc: $(echo "$out" | grep -m2 error | tr '\n' ' ')"; fail=1
    fi
    continue
  fi
  tst=$(hdr expect-test "$f")
  if [ -n "$tst" ]; then
    out=$("$K" test "$f" 2>&1); rc=$?
    if [ $rc -ne 0 ] || ! grep -qF "$tst" <<<"$out"; then
      echo "FAIL $b: kryos test rc=$rc, want '$tst': $(echo "$out" | tail -4 | tr '\n' ' ')"; fail=1
    fi
    continue
  fi
  want_out=$(hdr expect-out "$f"); want_rc=$(hdr expect-rc "$f"); want_rc=${want_rc:-0}; want_err=$(hdr expect-err "$f")
  # `// free-diag: 1` runs the fixture with the runtime's free diagnostics on,
  # so a double free fails it even when the output happens to be right.
  if [ -n "$(hdr free-diag "$f")" ]; then export KRYOS_FREE_DIAG=1
  elif [ -z "$caller_diag" ]; then unset KRYOS_FREE_DIAG; fi
  for be in JIT CL LL; do
    case $be in
      JIT) "$K" run "$f" >"$tmp/o" 2>"$tmp/e"; rc=$? ;;
      CL|LL) fl=""; [ $be = LL ] && fl="--release"
         if ! (cd "$tmp" && "$K" build $fl "$f" -o "$tmp/$b.$be.exe" >"$tmp/bo" 2>&1); then
           echo "FAIL $b [$be]: build failed: $(grep -m2 -i error "$tmp/bo" | tr '\n' ' ')"; fail=1; continue
         fi
         "$tmp/$b.$be.exe" >"$tmp/o" 2>"$tmp/e"; rc=$? ;;
    esac
    got=$(tr -d '\r' <"$tmp/o" | paste -sd'|' - | sed 's/|/ | /g')
    # A runtime free diagnostic (double free / bad free) fails the fixture even
    # when the output is right: the runtime only survived it by ignoring the free.
    if [ "$rc" != "$want_rc" ] || [ "$got" != "$want_out" ] || { [ -n "$want_err" ] && ! grep -qF "$want_err" "$tmp/e"; }        || grep -q "KRYOS-FREE-DIAG" "$tmp/e"; then
      echo "FAIL $b [$be]: rc=$rc (want $want_rc) out='$got' (want '$want_out') err='$(head -c 200 "$tmp/e" | tr '\n' ' ')'"; fail=1
    fi
  done
done
[ $n -eq 0 ] && { echo "FAIL: no fixtures for prefix $prefix"; exit 1; }
[ $fail -eq 0 ] && echo "PASS zero_holes/$prefix ($n fixtures x 3 backends)"
exit $fail
