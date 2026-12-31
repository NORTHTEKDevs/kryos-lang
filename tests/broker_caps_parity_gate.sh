#!/usr/bin/env bash
# broker_caps_parity_gate.sh -- the tool broker's runtime capability matching
# (ecosystem/kryos-tool-broker/src/caps.kry, cap_satisfies) must agree with the
# compiler's (Capability::satisfies in kryos-capabilities/src/model.rs).
#
# For every held x required pair below, the compiler is asked directly: a
# `main` declaring @capabilities(<held>) that calls a builtin needing
# <required> is checked under --strict-capabilities. Accepted = satisfied.
# The broker is asked through tests/caps_parity_driver.kry. Any disagreement
# fails the gate. A probe that fails for a reason other than capabilities
# (no "capabilit" in the diagnostics) fails the gate too, so a broken probe
# can never pass as "not satisfied".
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
K="${KRYOS:-$ROOT/compiler/target/release/kryos.exe}"
[ -x "$K" ] || K="$ROOT/compiler/target/release/kryos"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT

HELD="all net net:http net:tcp io fs fs:read fs:write ffi crypto process env db compute bogus"
REQ="fs:read fs:write net:http net:tcp process crypto ffi"

probe_call() {
  case "$1" in
    fs:read) echo 'let _x = file_read("p")' ;;
    fs:write) echo 'let _x = file_write("p", "c")' ;;
    # The global builtin, not std::net::http_get: that wrapper is annotated
    # with the coarse @capabilities(net), so it would test its annotation.
    net:http) echo 'let _x = http2_get("http://h")' ;;
    net:tcp) echo 'let _x = tcp_connect("h", 1)' ;;
    process) echo 'let _x = env_get("K")' ;;
    crypto) echo 'let _x = sha256("s")' ;;
    ffi) echo 'let _x = alloc(8)' ;;
  esac
}

pairs=""
for h in $HELD; do for r in $REQ; do pairs="$pairs $h/$r"; done; done

# shellcheck disable=SC2086
broker_out="$(cd "$ROOT/ecosystem/kryos-tool-broker" && timeout 300 "$K" run tests/caps_parity_driver.kry $pairs 2>&1)"
rc=$?
if [ $rc -ne 0 ]; then
  echo "broker-caps-parity: FAIL -- broker driver rc=$rc"
  echo "$broker_out" | tail -5
  exit 1
fi

n=0; bad=0
for h in $HELD; do
  for r in $REQ; do
    n=$((n + 1))
    f="$T/p_$n.kry"
    {
      echo "@capabilities($h)"
      echo 'fn main() {'
      echo "    $(probe_call "$r")"
      echo '}'
    } > "$f"
    out="$(timeout 120 "$K" check --strict-capabilities "$f" 2>&1)"
    crc=$?
    if [ $crc -eq 0 ]; then
      comp=1
    else
      comp=0
      if ! echo "$out" | grep -qi 'capabilit'; then
        echo "broker-caps-parity: FAIL -- probe $h/$r failed for a non-capability reason:"
        echo "$out" | head -5
        exit 1
      fi
    fi
    brk="$(echo "$broker_out" | grep -F -x -e "$h/$r 0" -e "$h/$r 1" | awk '{print $2}')"
    if [ -z "$brk" ]; then
      echo "broker-caps-parity: FAIL -- broker gave no verdict for $h/$r"
      exit 1
    fi
    if [ "$brk" != "$comp" ]; then
      echo "MISMATCH $h/$r broker=$brk compiler=$comp"
      bad=$((bad + 1))
    fi
  done
done

if [ $bad -ne 0 ]; then
  echo "broker-caps-parity: FAIL -- $bad of $n pairs disagree"
  exit 1
fi
echo "broker-caps-parity: PASS -- $n pairs, broker == compiler"
