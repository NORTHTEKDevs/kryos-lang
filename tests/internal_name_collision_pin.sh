#!/usr/bin/env bash
# internal_name_collision_pin.sh -- a user declaration must never take a
# compiler-internal or runtime symbol name.
#
# Found 2026-11-30: a user `fn kryos_struct_share(..)` (the MIR pseudo-call the
# compiler emits and matches BY NAME) segfaulted the JIT (rc=139) and returned
# 0 on AOT. The same hole exists for every name the compiler or the runtime owns:
# `kryos_*` runtime/pseudo symbols and the `__kryos_*` / `__*` generated
# helpers (drop, clone, state machines...).
#
# Rule pinned: the `kryos_` and `__` prefixes are reserved. A declaration that
# DEFINES such a name (fn with a body, struct, enum, trait, actor, alias, global
# const/let) is rejected with E0509 on both backends. `extern` declarations of
# runtime natives (stdlib, tests) stay legal -- the E0508 shape check and the
# capability table still govern them -- except the compiler-only pseudo-symbol
# `kryos_struct_share`, which is not a runtime symbol at all.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
K="${KRYOS_BIN:-$ROOT/compiler/target/release/kryos.exe}"
[ -x "$K" ] || K="$ROOT/compiler/target/release/kryos"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
W="$(mktemp -d)"
trap 'rm -rf "$W"' EXIT
bad=0

# rejected NAME [CODE_RE] : both `run` (JIT) and `build --release` (AOT) must fail the
# compile with E0509, never crash (rc 139 / 134) and never run.
rejected() {
  local n="$1" re="${2:-E0509}" out rc
  out="$(timeout 120 "$K" run --capabilities-mode=permissive "$W/$n.kry" 2>&1)"; rc=$?
  if [ "$rc" = 0 ] || [ "$rc" -ge 128 ] || ! printf '%s' "$out" | grep -Eq "$re"; then
    echo "FAIL $n (JIT): rc=$rc want compile error $re, got [$(printf '%s' "$out" | head -c 160 | tr '\n' '|')]"; bad=1
  else echo "ok   $n (JIT)  rc=$rc $re"; fi
  out="$(timeout 180 "$K" build --release "$W/$n.kry" -o "$W/$n.aot" 2>&1)"; rc=$?
  if [ "$rc" = 0 ] || [ "$rc" -ge 128 ] || ! printf '%s' "$out" | grep -Eq "$re"; then
    echo "FAIL $n (AOT): rc=$rc want compile error $re, got [$(printf '%s' "$out" | head -c 160 | tr '\n' '|')]"; bad=1
  else echo "ok   $n (AOT)  rc=$rc $re"; fi
}

# accepted NAME EXPECTED : must run on both backends and print EXPECTED.
accepted() {
  local n="$1" want="$2" out rc
  out="$(timeout 120 "$K" run --capabilities-mode=permissive "$W/$n.kry" 2>&1)"; rc=$?
  if [ "$rc" != 0 ] || [ "$out" != "$want" ]; then
    echo "FAIL $n (JIT): rc=$rc want [$want] got [$(printf '%s' "$out" | head -c 160 | tr '\n' '|')]"; bad=1
  else echo "ok   $n (JIT)  [$out]"; fi
  rm -f "$W/$n.aot" "$W/$n.aot.exe"
  if ! timeout 180 "$K" build --release "$W/$n.kry" -o "$W/$n.aot" >"$W/$n.build.log" 2>&1; then
    echo "FAIL $n (AOT build): $(head -c 160 "$W/$n.build.log" | tr '\n' '|')"; bad=1
  else
    local exe="$W/$n.aot"; [ -x "$exe" ] || exe="$W/$n.aot.exe"
    out="$(timeout 60 "$exe" 2>&1)"; rc=$?
    if [ "$rc" != 0 ] || [ "$out" != "$want" ]; then
      echo "FAIL $n (AOT): rc=$rc want [$want] got [$(printf '%s' "$out" | head -c 160 | tr '\n' '|')]"; bad=1
    else echo "ok   $n (AOT)  [$out]"; fi
  fi
}

# --- the reported defect: the pseudo-call name the compiler matches by name
cat > "$W/struct_share.kry" <<'K'
struct P { a: i64, b: str }
fn kryos_struct_share(p: P) -> i64 { 42 }
fn main() {
    let p = P { a: 1, b: "x" }
    println(kryos_struct_share(p))
}
K
rejected struct_share

# --- runtime natives the optimizer / lowering matches by name
cat > "$W/global_get.kry" <<'K'
fn kryos_global_get(i: i64) -> i64 { 7 }
fn main() { println(kryos_global_get(0)) }
K
rejected global_get

cat > "$W/array_get.kry" <<'K'
fn kryos_array_get(a: [i64], i: i64) -> i64 { 99 }
fn main() { println(kryos_array_get([1, 2, 3], 1)) }
K
rejected array_get

# --- generated-helper namespace (drop / clone helpers are `__kryos_drop_<Type>`)
cat > "$W/drop_helper.kry" <<'K'
struct Pt { a: i64, b: str }
fn __kryos_drop_Pt(p: Pt) -> i64 { 5 }
fn main() {
    let p = Pt { a: 1, b: "x" }
    println(__kryos_drop_Pt(p))
}
K
rejected drop_helper

# --- non-fn declarations in the reserved namespace
cat > "$W/global.kry" <<'K'
let mut kryos_hits = 0
fn main() { kryos_hits = 1
    println(kryos_hits) }
K
rejected global

cat > "$W/struct_name.kry" <<'K'
struct kryos_Box { a: i64 }
fn main() { let b = kryos_Box { a: 3 }
    println(b.a) }
K
rejected struct_name

# --- the compiler-only pseudo-symbol is not a runtime native: no extern for it
# (the capability checker, which runs first, already refuses it as an
# unclassified native with E0506; E0509 is the type checker's backstop)
cat > "$W/extern_share.kry" <<'K'
extern {
    fn kryos_struct_share(x: i64) -> i64
}
fn main() { println(kryos_struct_share(1)) }
K
rejected extern_share "E0506|E0509"

# --- a user module one `use` away is checked too (stdlib stays trusted)
mkdir -p "$W/imp"
cat > "$W/imp/helper.kry" <<'K'
pub fn kryos_struct_share(x: i64) -> i64 { x + 1 }
K
cat > "$W/imp/imp_user.kry" <<'K'
use helper::{kryos_struct_share}
fn main() { println(kryos_struct_share(1)) }
K
cp "$W/imp/imp_user.kry" "$W/imp_user.kry"; cp "$W/imp/helper.kry" "$W/helper.kry"
rejected imp_user

# --- controls
cat > "$W/ctl_fn.kry" <<'K'
struct P { a: i64, b: str }
fn share(p: P) -> i64 { p.a + 41 }
fn my_kryos_fn(x: i64) -> i64 { x * 2 }
fn kryos(x: i64) -> i64 { x + 1 }
fn main() {
    let p = P { a: 1, b: "x" }
    println(share(p))
    println(my_kryos_fn(4))
    println(kryos(1))
}
K
accepted ctl_fn $'42\n8\n2'

# stdlib programs whose modules declare runtime natives via extern blocks
cat > "$W/ctl_std.kry" <<'K'
use std::datetime::*
fn main() {
    println(len(now_iso()) > 0)
}
K
accepted ctl_std "true"

# a user extern of a real runtime native (the existing legit pattern)
cat > "$W/ctl_extern.kry" <<'K'
extern {
    fn kryos_process_argc() -> i64
}
fn main() { println(kryos_process_argc() >= 1) }
K
accepted ctl_extern "true"

[ "$bad" = 0 ] && echo "internal_name_collision_pin: PASS" || echo "internal_name_collision_pin: FAIL"
exit $bad
