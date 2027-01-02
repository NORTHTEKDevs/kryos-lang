#!/usr/bin/env bash
# jit_symbols_gate.sh -- every runtime symbol must be registered with the JIT.
#
# WHY: `kryos run` AOT-compiles and links the runtime staticlibs, so it never
# sees this problem. `kryos test` and `kryos repl` use the IN-PROCESS Cranelift
# JIT, and there an unregistered runtime symbol is not a diagnostic --
# cranelift-jit panics the whole process ("can't resolve symbol X", rc=101).
#
# Measured 2026-08-14: `kryos test` on a file whose `@test` body built a basic
# struct literal panicked on `kryos_calloc`. Auditing every `pub extern "C" fn`
# in kryos-rt + kryos-stdlib-native against jit.rs found **141** unregistered
# symbols, not one -- actors, channels, async, base64, checked arithmetic and
# more. So `kryos test`/`kryos repl` were a minefield, and the only reason it
# looked fine is that nothing exercised them beyond trivial programs.
#
# This compares the two lists directly. It is a SOURCE-level check on purpose:
# catching this at runtime requires a program that happens to touch the missing
# symbol, which is exactly the sampling problem that let 141 accumulate.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 1
command -v python3 >/dev/null 2>&1 || { echo "jit-symbols: SKIP (no python3)"; exit 0; }

python3 - <<'PYEOF'
import re, glob, sys

jit = open('compiler/crates/kryos-codegen-cranelift/src/jit.rs', encoding='utf-8').read()
registered = set(re.findall(r'jit_builder\.symbol\(\s*"([a-z0-9_]+)"', jit))

exported = set()
for pat in ('compiler/crates/kryos-rt/src/**/*.rs',
            'compiler/crates/kryos-stdlib-native/src/**/*.rs'):
    for f in glob.glob(pat, recursive=True):
        s = open(f, encoding='utf-8', errors='replace').read()
        # 1.5.1: `pub unsafe extern "C" fn` natives count too (the old
        # pattern skipped every one of them).
        exported |= set(re.findall(r'pub (?:unsafe )?extern "C" fn ([a-z0-9_]+)', s))

# 1.5.1: the `unsafe` natives 1.5.0 shipped unregistered (most sit behind the
# sqlite / tls / postgres features). A baseline that may only shrink: register
# one and delete it here. Carried over to v1.6.
KNOWN_UNREGISTERED = set("""
kryos_array_free_typed kryos_array_oob_panic kryos_async_block_on
kryos_async_spawn_task kryos_db_bind_int kryos_db_bind_null kryos_db_bind_text
kryos_db_close kryos_db_col_count kryos_db_col_int kryos_db_col_is_null
kryos_db_col_text_copy kryos_db_col_text_len kryos_db_exec kryos_db_finalize
kryos_db_open kryos_db_open_memory kryos_db_prepare kryos_db_step
kryos_db_stmt_execute kryos_db_stmt_finalize kryos_db_stmt_prepare
kryos_db_stmt_query kryos_fs_read kryos_fs_write kryos_pg_close
kryos_pg_connect kryos_pg_exec kryos_pg_query kryos_tls_close
kryos_tls_connect kryos_tls_recv kryos_tls_send kryos_tls_server_config
kryos_tuple_box_release_if_ne
""".split())

missing = sorted(exported - registered - KNOWN_UNREGISTERED)
stale = sorted(KNOWN_UNREGISTERED & registered) + sorted(KNOWN_UNREGISTERED - exported)
print("  runtime symbols exported: %d" % len(exported))
print("  registered with the JIT : %d" % len(exported & registered))
print("  known unregistered (1.5.0 baseline): %d" % len(KNOWN_UNREGISTERED - registered))
if stale:
    print("  STALE baseline entries (registered or gone, delete them): " + " ".join(stale))
    print("jit-symbols: FAIL -- the baseline must only shrink")
    sys.exit(1)
if not missing:
    print("jit-symbols: PASS -- every runtime symbol outside the baseline is reachable from `kryos test`/`repl`")
    sys.exit(0)
print("  MISSING: %d" % len(missing))
for m in missing[:25]:
    print("    " + m)
if len(missing) > 25:
    print("    ... and %d more" % (len(missing) - 25))
print("jit-symbols: FAIL -- these would panic `kryos test`/`kryos repl` (rc=101), not diagnose")
sys.exit(1)
PYEOF
