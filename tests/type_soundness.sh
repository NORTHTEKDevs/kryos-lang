#!/usr/bin/env bash
# type_soundness.sh -- regression gate for type-system soundness holes that
# previously type-checked clean and then segfaulted (or died at link time)
# at runtime. Encodes audit backlog #13/#19 (Result/Option payload bridge),
# #18/#34 (dyn Trait coercion without an impl), and #89 (unchecked generic
# trait bounds). If a refactor reopens one of these, this gate turns red.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"
KRYOS="${KRYOS_BIN:-$ROOT/compiler/target/release/kryos}"
[ -x "$KRYOS" ] || KRYOS="$ROOT/compiler/target/release/kryos.exe"

TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
fail=0

# want_reject <name> <source> : unsound program MUST fail `kryos check`.
want_reject() {
  local name="$1" src="$2" f="$TMP/$1.kry"
  printf '%s' "$src" > "$f"
  if timeout 30 "$KRYOS" check "$f" >/dev/null 2>&1; then
    echo "  HOLE  $name -- unsound program passed kryos check"
    fail=$((fail+1))
  fi
}

# want_pass <name> <source> : correct program MUST be accepted AND run clean.
want_pass() {
  local name="$1" src="$2" f="$TMP/$1.kry"
  printf '%s' "$src" > "$f"
  if ! timeout 60 "$KRYOS" run "$f" >/dev/null 2>&1; then
    echo "  BREAK $name -- correct program rejected or crashed"
    fail=$((fail+1))
  fi
}

# want_output <name> <expected-stdout> <source> : correct program MUST be accepted
# and print exactly <expected-stdout> on JIT and on LLVM AOT (a raw pointer or
# an erased payload is a hole, a rejection is a break).
want_output() {
  local name="$1" want="$2" src="$3" f="$TMP/$1.kry" out
  printf '%s' "$src" > "$f"
  out="$(timeout 60 "$KRYOS" run "$f" 2>&1)"
  if [ "$out" != "$want" ]; then
    echo "  HOLE  $name -- JIT printed [$out], want [$want]"; fail=$((fail+1)); return
  fi
  if ! timeout 240 "$KRYOS" build --release "$f" -o "$TMP/$1.exe" >/dev/null 2>&1; then
    echo "  BREAK $name -- AOT build failed"; fail=$((fail+1)); return
  fi
  out="$(timeout 60 "$TMP/$1.exe" 2>&1)"
  if [ "$out" != "$want" ]; then
    echo "  HOLE  $name -- AOT printed [$out], want [$want]"; fail=$((fail+1))
  fi
}

# want_reject_e0110_clean <name> <source> : must reject with E0110 (dyn-in-
# container) and must NOT ALSO emit a confusing E0100 from the array
# literal's own element-unification fighting the (already-rejected)
# annotated element type. See the `[dyn Handler]` ledger item -- a
# heterogeneous `[dyn Trait]`-annotated array literal used to additionally
# report "type mismatch: expected A, found B", which reads as "make your
# elements the same type" when the real fix is an enum, not same-typing.
want_reject_e0110_clean() {
  local name="$1" src="$2" f="$TMP/$1.kry"
  printf '%s' "$src" > "$f"
  local out
  out="$(timeout 30 "$KRYOS" check "$f" 2>&1)"
  if ! grep -q '\[E0110\]' <<<"$out"; then
    echo "  HOLE  $name -- expected E0110 (dyn-in-container) not reported"
    fail=$((fail+1))
  fi
  if grep -q '\[E0100\]' <<<"$out"; then
    echo "  NOISE $name -- confusing E0100 (array-literal element mismatch) alongside E0110:"
    sed 's/^/         /' <<<"$out"
    fail=$((fail+1))
  fi
}

# want_reject_e0100 <name> <source> : must reject with a real E0100 (element
# type mismatch) -- the inverse check of want_reject_e0110_clean, used as a
# negative control to prove the E0110-noise suppression above is scoped to
# the exact rejected param, not a blanket "array literal argument" bypass.
want_reject_e0100() {
  local name="$1" src="$2" f="$TMP/$1.kry"
  printf '%s' "$src" > "$f"
  local out
  out="$(timeout 30 "$KRYOS" check "$f" 2>&1)"
  if ! grep -q '\[E0100\]' <<<"$out"; then
    echo "  HOLE  $name -- expected E0100 (array-literal element mismatch) to still be reported, got:"
    sed 's/^/         /' <<<"$out"
    fail=$((fail+1))
  fi
}

# want_reject_e0110 <name> <source> : must be rejected with a real E0110 (the
# diagnostic names the missing annotation), not merely fail to compile.
want_reject_e0110() {
  local name="$1" src="$2" f="$TMP/$1.kry"
  printf '%s' "$src" > "$f"
  local out
  out="$(timeout 30 "$KRYOS" check "$f" 2>&1)"
  if ! grep -q '\[E0110\]' <<<"$out"; then
    echo "  HOLE  $name -- expected E0110, got:"
    sed 's/^/         /' <<<"$out"
    fail=$((fail+1))
  fi
}

# want_reject_any <name> <source> : an `any`-slot flow (LEDGER item 6) must be rejected
# with E0110 by `check`, by `run` (the Cranelift JIT) AND by `build --release` (the LLVM
# AOT). The rule lives in the checker, which every path runs first, so the program one
# backend would have rendered as a raw pointer (and the other failed to build) never
# reaches either of them.
want_reject_any() {
  local name="$1" src="$2" f="$TMP/$1.kry" out how
  printf '%s' "$src" > "$f"
  for how in check run build; do
    case "$how" in
      build) out="$(timeout 240 "$KRYOS" build --release "$f" -o "$TMP/$1.exe" 2>&1)" ;;
      *) out="$(timeout 60 "$KRYOS" "$how" "$f" 2>&1)" ;;
    esac
    if ! grep -q '\[E0110\]' <<<"$out"; then
      echo "  HOLE  $name -- \`kryos $how\` did not reject with E0110:"
      sed 's/^/         /' <<<"$out" | head -5
      fail=$((fail+1)); return
    fi
  done
}

# want_reject_anychk <name> <source> : `check` alone must reject with the `any`-slot E0110 (a store into a
# slot that is, or contains, `any`; or a generic instantiated into one). Same rule as want_reject_any on the
# checker, without the JIT and AOT legs, for the families whose shapes are many.
want_reject_anychk() {
  local name="$1" src="$2" f="$TMP/$1.kry" out
  printf '%s' "$src" > "$f"
  out="$(NO_COLOR=1 timeout 60 "$KRYOS" check "$f" 2>&1)"
  if ! grep -q '\[E0110\]' <<<"$out" || ! grep -qE 'an `any` slot|cannot instantiate' <<<"$out"; then
    echo "  HOLE  $name -- \`kryos check\` did not reject with the any-slot E0110:"
    sed 's/^/         /' <<<"$out" | head -5
    fail=$((fail+1))
  fi
}

# want_jit_output <name> <expected-stdout> <source> : like want_output on the JIT alone
# (the AOT half is pinned by the want_output rows; this keeps the section fast).
want_jit_output() {
  local name="$1" want="$2" src="$3" f="$TMP/$1.kry" out
  printf '%s' "$src" > "$f"
  out="$(timeout 60 "$KRYOS" run "$f" 2>&1)"
  if [ "$out" != "$want" ]; then
    echo "  HOLE  $name -- JIT printed [$out], want [$want]"; fail=$((fail+1))
  fi
}

# --- #13/#19: Result/Option annotated payloads must be checked -------------

want_reject result_err_payload '
use std::result::{Result, Ok, Err}
fn get(fail: bool) -> Result<i64, str> {
    if fail { return Err(42) }
    return Ok(1)
}
fn main() {
    match get(true) {
        Ok(v) => println("ok " + to_string(v)),
        Err(e) => println("err " + e),
    }
}
'

want_reject result_ok_payload '
use std::result::{Result, Ok, Err}
fn get() -> Result<str, str> {
    return Ok(7)
}
fn main() {
    match get() {
        Ok(v) => println("ok " + v),
        Err(e) => println("err " + e),
    }
}
'

want_reject option_some_payload '
use std::option::{Option, Some, None}
fn get(x: bool) -> Option<str> {
    if x { return Some(999) }
    return None()
}
fn main() {
    match get(true) {
        Some(v) => println("got: " + v),
        None() => println("none"),
    }
}
'

want_pass result_correct '
use std::result::{Result, Ok, Err}
fn get(fail: bool) -> Result<i64, str> {
    if fail { return Err("bad input") }
    return Ok(1)
}
fn main() {
    match get(true) {
        Ok(v) => println("ok " + to_string(v)),
        Err(e) => println("err " + e),
    }
}
'

want_pass option_correct '
use std::option::{Option, Some, None}
fn get(x: bool) -> Option<str> {
    if x { return Some("hello") }
    return None()
}
fn main() {
    match get(true) {
        Some(v) => println("got: " + v),
        None() => println("none"),
    }
}
'

# --- #18/#34: dyn Trait coercion requires an impl ---------------------------

want_reject dyn_without_impl '
trait Speaker {
    fn speak(self) -> str
}
struct Rock { weight: i64 }
fn make_noise(s: dyn Speaker) -> str {
    return s.speak()
}
fn main() {
    let r = Rock { weight: 5 }
    println(make_noise(r))
}
'

# --- #89: generic trait bounds enforced at the call site --------------------

want_reject bound_without_impl '
trait Speaker {
    fn speak(self) -> str
}
struct Rock { weight: i64 }
fn noisy<T: Speaker>(x: T) -> str {
    return x.speak()
}
fn main() {
    let r = Rock { weight: 5 }
    println(noisy(r))
}
'

want_pass dyn_and_bound_with_impl '
trait Speaker {
    fn speak(self) -> str
}
struct Dog { name: str }
impl Speaker for Dog {
    fn speak(self) -> str { return "woof" }
}
fn make_noise(s: dyn Speaker) -> str {
    return s.speak()
}
fn noisy<T: Speaker>(x: T) -> str {
    return x.speak()
}
fn main() {
    let d = Dog { name: "rex" }
    println(make_noise(d))
    let d2 = Dog { name: "max" }
    println(noisy(d2))
}
'

# --- actor request-response: no synchronous reply channel exists in the ----
# runtime (each actor runs on its own OS thread, kryos_actor_send just
# enqueues into a mailbox), so a handler declaring a non-void return must be
# rejected at the CALL site rather than silently threading back 0 -- or
# crashing for f64 (Cranelift verifier "entered unreachable code" / LLVM
# `add double 0, 0`). The handler BODY still type-checks against its declared
# return (declaring the actor alone must NOT fail); only calling it does.

want_reject actor_nonvoid_handler_call_rejected '
actor Calc {
    memory: i64
    fn add(x: i64) -> i64 {
        memory = memory + x
        return memory
    }
}
fn main() {
    let c = Calc()
    let r = c.add(5)
    println(to_string(r))
}
'

want_reject actor_nonvoid_handler_bare_call_rejected '
actor Calc {
    memory: f64
    fn add(x: f64) -> f64 {
        memory = memory + x
        return memory
    }
}
fn main() {
    let c = Calc()
    c.add(5.0)
    println("done")
}
'

want_pass actor_nonvoid_handler_body_typechecks_undeclared '
actor Calc {
    memory: i64
    fn add(x: i64) -> i64 {
        memory = memory + x
        return memory
    }
}
fn main() {
    let c = Calc()
    println("actor with non-void handler declared but not called: ok")
}
'

want_pass actor_void_handler_still_works '
actor Calc {
    memory: i64
    fn add(x: i64) {
        memory = memory + x
    }
}
fn main() {
    let c = Calc()
    c.add(5)
    println("void actor handler: ok")
}
'


# --- Pass-36/37: dyn Trait in a CONTAINER position must be rejected --------
# ([dyn T] / Option<dyn T> / (i64, dyn T) / map<K, dyn T> type-checked clean
# and then SEGFAULTED or hung at runtime on both backends; single dyn
# positions stay supported).

want_reject dyn_in_array '
trait DShape { fn area(self) -> i64 }
struct DSq { s: i64 }
impl DShape for DSq { fn area(self: DSq) -> i64 { return self.s * self.s } }
fn main() {
    let arr: [dyn DShape] = []
    println(len(arr))
}
'

want_reject dyn_in_option '
use std::option::{Option, Some, None}
trait DShape2 { fn area(self) -> i64 }
struct DSq2 { s: i64 }
impl DShape2 for DSq2 { fn area(self: DSq2) -> i64 { return self.s * self.s } }
fn main() {
    let o: Option<dyn DShape2> = Some(DSq2 { s: 3 })
    match o {
        Some(x) => println(x.area()),
        None() => println(-1),
    }
}
'

want_reject dyn_in_tuple '
trait DShape3 { fn area(self) -> i64 }
struct DSq3 { s: i64 }
impl DShape3 for DSq3 { fn area(self: DSq3) -> i64 { return self.s * self.s } }
fn main() {
    let t: (i64, dyn DShape3) = (1, DSq3 { s: 3 })
    println(t.1.area())
}
'

want_reject dyn_in_map '
trait DShape4 { fn area(self) -> i64 }
fn main() {
    let m: map<str, dyn DShape4> = {}
    println(len(m))
}
'

want_pass dyn_single_positions '
trait DShape5 { fn area(self) -> i64 }
struct DSq5 { s: i64 }
impl DShape5 for DSq5 { fn area(self: DSq5) -> i64 { return self.s * self.s } }
fn describe(s: dyn DShape5) -> i64 { return s.area() }
fn main() {
    let boxed: dyn DShape5 = DSq5 { s: 4 }
    println(to_string(describe(boxed) + describe(DSq5 { s: 2 })))
}
'

# --- `[dyn Handler]` diagnostic quality: E0110 alone, not E0100+E0110 ------
# A heterogeneous `[dyn Trait]`-annotated array literal ignored its
# annotated element type during element-unification and additionally
# reported a confusing "expected A, found B" E0100 on top of the real
# E0110. Two different CONCRETE types is exactly the normal, expected shape
# for a `dyn Trait` array (that is the whole point of a trait object) -- the
# E0100 told the user to make them the same type, which is backwards.

want_reject_e0110_clean dyn_array_let_heterogeneous '
trait Handler { fn handle(self) -> str }
struct HA {}
impl Handler for HA { fn handle(self: HA) -> str { return "a" } }
struct HB {}
impl Handler for HB { fn handle(self: HB) -> str { return "b" } }
fn main() {
    let handlers: [dyn Handler] = [HA{}, HB{}]
    for h in handlers {
        println(h.handle())
    }
}
'

# Same symptom, but the heterogeneous array literal is passed directly as a
# CALL ARGUMENT instead of through a `let` -- the `let` fix keys off the raw
# pre-resolution TypeExpr at that ONE site and cannot see a call argument at
# all. LEDGER item 4.
want_reject_e0110_clean dyn_array_callsite_heterogeneous '
trait Handler { fn handle(self) -> str }
struct HA {}
impl Handler for HA { fn handle(self: HA) -> str { return "a" } }
struct HB {}
impl Handler for HB { fn handle(self: HB) -> str { return "b" } }
fn use_handlers(hs: [dyn Handler]) {
    for h in hs {
        println(h.handle())
    }
}
fn main() {
    use_handlers([HA{}, HB{}])
}
'

# Negative control: the call-site suppression must be scoped to the EXACT
# (function, param-index) pair rejected as dyn-in-container -- an unrelated,
# genuinely mismatched array literal passed to an ordinary (non-dyn) param
# must keep its real E0100, not have it silently swallowed.
want_reject_e0100 unrelated_array_mismatch_not_suppressed '
struct HA {}
struct HB {}
fn take_array(xs: [HA]) {
    println(to_string(len(xs)))
}
fn main() {
    take_array([HA{}, HB{}])
}
'


# --- Pass-37: duplicate top-level function names must be rejected ----------
# (kryos check passed them silently; codegen then died with a raw internal
# "Duplicate definition of identifier" dump.)

want_reject dup_local_fns '
fn helper(x: i64) -> i64 { return x }
fn helper(x: i64, y: i64) -> i64 { return x + y }
fn main() { println(to_string(helper(1))) }
'

want_reject dup_import_vs_local '
use std::math::{clamp}
fn clamp(x: f64, lo: f64, hi: f64) -> f64 { return x }
fn main() { println(to_string(clamp(15.0, 0.0, 10.0))) }
'


# --- Pass-38: global reverse/sort are array-only, in-place, void-returning ---
# (reverse(str) dereferenced a KryosString as a KryosArray -> SEGFAULT;
# capturing the void return crashed on a garbage slot.)

want_reject reverse_str '
fn main() {
    let s = "hello"
    let r = reverse(s)
    println(r)
}
'

want_reject capture_sort_void '
fn main() {
    let a: [i64] = [3, 1, 2]
    let s = sort(a)
    println(to_string(s[0]))
}
'

want_pass reverse_sort_inplace '
fn main() {
    let a: [i64] = [3, 1, 2]
    sort(a)
    reverse(a)
    println(to_string(a[0]))
}
'


# --- Pass-38: a user function shadowing a builtin must WIN (JIT + AOT-runtime) ---
# (Cranelift math fast-paths for sin/abs/sqrt/... fired before the
# user-shadow guard, so `fn sin` was silently unreachable -- the builtin
# ran instead. Now the user body wins; only an AOT constant-arg call to a
# libm-NAMED fn is still const-folded, gotcha #18.)

want_pass user_shadows_math_builtin '
fn sin(x: f64) -> f64 { return 999.0 }
fn abs(n: i64) -> i64 { return 42 }
fn main() {
    let a: f64 = parse_float("0.5")
    if sin(a) != 999.0 { println("FAIL sin")  exit(1) }
    if abs(0 - 7) != 42 { println("FAIL abs")  exit(1) }
    println("ok")
}
'


# --- Pass-39: a user `fn len` shadowing the builtin must WIN on both backends ---
# (Cranelift unconditionally declared kryos_builtin_len as an import ->
# "Invalid to define identifier declared as an import" codegen crash; LLVM
# ran the builtin instead of the user body -- a JIT/AOT divergence. The
# self-host compiler defines its own top-level `fn len`.)

want_pass user_shadows_len '
fn len(x: [i64]) -> i64 { return 999 }
fn main() {
    let a: [i64] = [1, 2, 3]
    if len(a) != 999 { println("FAIL len shadow")  exit(1) }
    println("ok")
}
'


# --- Pass-41: tuple-destructuring arity must be type-checked ---
# (over-binding passed `check` then panicked at runtime leaking the internal
# array-OOB message; under-binding silently dropped trailing elements.)

want_reject tuple_over_bind '
fn main() {
    let t: (i64, str) = (1, "a")
    let (a, b, c) = t
    println(to_string(a) + b + to_string(c))
}
'

want_reject tuple_under_bind '
fn main() {
    let t: (i64, i64, i64) = (1, 2, 3)
    let (a, b) = t
    println(to_string(a) + "," + to_string(b))
}
'

want_pass tuple_exact_bind '
fn main() {
    let t: (i64, str, bool) = (1, "a", true)
    let (a, b, c) = t
    if a != 1 { exit(1) }
    println(b)
}
'

# --- Pass 42: enum patterns against concrete non-enum scrutinees -----------
# `?` desugars to a Result match; applying it to a plain-i64-returning call
# previously produced only a stray warning, ran on the JIT, and emitted
# invalid LLVM IR on the AOT path (extractvalue on a scalar).

want_reject qmark_on_plain_i64 '
use std::result::{Result, Ok, Err}
fn parse_and_double(s: str) -> Result<i64, str> {
    let v: i64 = parse_int(s)?
    return Ok(v * 2)
}
fn main() {
    match parse_and_double("21") {
        Ok(v) => println(to_string(v)),
        Err(e) => println(e),
    }
}
'

want_reject enum_pattern_on_scalar '
enum Color { Red, Green }
fn main() {
    let x = 3
    match x {
        Color.Red => println("r"),
        _ => println("other"),
    }
}
'

want_pass qmark_on_real_result '
use std::result::{Result, Ok, Err}
fn half(n: i64) -> Result<i64, str> {
    if n % 2 != 0 { return Err("odd") }
    return Ok(n / 2)
}
fn double_half(n: i64) -> Result<i64, str> {
    let h = half(n)?
    return Ok(h * 2)
}
fn main() {
    match double_half(10) {
        Ok(v) => println(to_string(v)),
        Err(e) => println(e),
    }
}
'

# --- Pass 45: duplicate struct fields must be rejected ----------------------
# Fields are stored positionally with no uniqueness check, so which of two
# same-named fields a literal or access resolved to was implementation-defined
# (silent wrong data on the classic copy-paste typo).

want_reject dup_field_in_decl '
struct Point { x: f64, y: f64, x: f64 }
fn main() {
    let p = Point { x: 1.0, y: 2.0, x: 3.0 }
    println(to_string(p.x))
}
'

want_reject dup_field_in_literal '
struct Point { x: f64, y: f64 }
fn main() {
    let p = Point { x: 1.0, x: 2.0, y: 3.0 }
    println(to_string(p.x))
}
'

want_pass distinct_fields_still_accepted '
struct Point { x: f64, y: f64 }
fn main() {
    let p = Point { x: 1.0, y: 2.0 }
    if p.x + p.y != 3.0 { exit(1) }
    println("ok")
}
'

# The rest of the duplicate-name class, swept in one batch: enum variants
# (positional tags -> ambiguous dispatch), fn/closure/method params (last
# duplicate silently won), generic params, same-impl-block methods (died as
# an internal codegen DuplicateDefinition dump), trait methods (second
# silently shadowed the first), and pattern bindings (`let (a, a)`,
# `P(x, x)` -- last binding silently won).

want_reject dup_enum_variant '
enum E { A(i64), B, A(str) }
fn main() {
    let x = E.A(42)
    match x { A(n) => println(to_string(n)), _ => println("other") }
}
'

want_reject dup_fn_param '
fn f(a: i64, a: i64) -> i64 { return a }
fn main() { println(to_string(f(1, 2))) }
'

want_reject dup_closure_param '
fn main() {
    let f = |x: i64, x: i64| x
    println(to_string(f(1, 2)))
}
'

want_reject dup_generic_param '
fn pick<T, T>(a: T, b: T) -> T { return a }
fn main() { println(to_string(pick(1, 2))) }
'

want_reject dup_method_same_impl '
struct S { v: i64 }
impl S {
    fn get(self: S) -> i64 { return 1 }
    fn get(self: S) -> i64 { return 2 }
}
fn main() { let s = S { v: 0 }  println(to_string(s.get())) }
'

want_reject dup_trait_method '
struct S { v: i64 }
trait Sized2 {
    fn size(self: S) -> i64
    fn size(self: S) -> i64
}
impl Sized2 for S {
    fn size(self: S) -> i64 { return 1 }
}
fn main() { let s = S { v: 0 }  println(to_string(s.size())) }
'

want_reject dup_tuple_destructure_binding '
fn main() {
    let (a, a) = (1, 2)
    println(to_string(a))
}
'

want_reject dup_match_pattern_binding '
enum M { P(i64, i64), Q }
fn main() {
    let m = M.P(3, 9)
    match m {
        P(x, x) => println(to_string(x)),
        _ => println("other"),
    }
}
'

# `_` is the discard placeholder -- multiple `_` params are deliberate
# "ignore both", not duplicates (found as a false-reject in review).
want_pass underscore_params_not_duplicates '
fn f(_: i64, _: i64) -> i64 { return 7 }
fn g(_: i64, x: i64) -> i64 { return x }
fn main() {
    if f(1, 2) != 7 { exit(1) }
    if g(100, 42) != 42 { exit(1) }
    let h = |_: i64, _: i64| 9
    if h(1, 2) != 9 { exit(1) }
    println("ok")
}
'

# Bare enum variants in an OR-pattern are tag tests, not bindings -- the
# non-binding rule must resolve idents against the subject enum instead of
# rejecting the documented-legal `Red | Green` form (its own error message
# cites it). Genuine ident/payload bindings must still reject.
want_pass bare_variant_or_pattern_discriminates '
enum C { Red, Green, Blue }
fn classify(c: C) -> str {
    return match c { Red | Green => "warm", Blue => "cool" }
}
fn main() {
    if classify(C.Red) != "warm" { exit(1) }
    if classify(C.Green) != "warm" { exit(1) }
    if classify(C.Blue) != "cool" { exit(1) }
    println("ok")
}
'

want_reject or_pattern_ident_binding '
fn main() {
    let n = 3
    match n { x | y => println(to_string(x)), }
}
'

want_reject or_pattern_payload_binding '
enum V { Num(i64), Label(str) }
fn main() {
    let v = V.Num(3)
    match v { Num(x) | Label(x) => println("bad"), }
}
'

# Bare enum variants in a tuple pattern are tag TESTS, not bindings -- the
# duplicate-binding check must NOT fire on them (guards the variant-test
# exclusion; this is the Pass-35 discriminate-fix shape).
want_pass bare_variant_tuple_pattern_not_a_dup '
enum Light { Red, Yellow, Green }
fn decide(a: Light, b: Light) -> str {
    return match (a, b) {
        (Red, Red) => "both stop",
        (Green, Green) => "both go",
        _ => "mixed",
    }
}
fn main() {
    if decide(Green, Green) != "both go" { exit(1) }
    if decide(Red, Red) != "both stop" { exit(1) }
    if decide(Yellow, Red) != "mixed" { exit(1) }
    println("ok")
}
'

# --- Section-1 hardening (adversarial finders): memory-safety soundness holes
# in the type checker that passed `check` and then segfaulted / read garbage.

# Cast set is closed (docs 3.1). Casting to/from str or an aggregate
# bit-reinterpreted the handle: `x as str` SEGFAULTED, `struct as i64` leaked
# a heap pointer into output.
want_reject cast_bool_as_str '
fn main() { let b = true  let s = b as str  println(s) }
'
want_reject cast_i64_as_str '
fn main() { let n = 5  let s = n as str  println(s) }
'
want_reject cast_struct_as_i64 '
struct P { x: i64, y: i64 }
fn main() { let p = P { x: 1, y: 2 }  let n = p as i64  println(to_string(n)) }
'
want_reject cast_str_as_i64 '
fn main() { let s = "hi"  let n = s as i64  println(to_string(n)) }
'
want_pass legal_scalar_casts '
fn main() {
    let n: i64 = 65
    let f: f64 = (n as f64)
    let back: i64 = (f as i64)
    let bi: i64 = (true as i64)
    if back != 65 { exit(1) }
    if bi != 1 { exit(1) }
    println("ok")
}
'

# Enum-variant PATTERN arity: over-binding read uninitialized memory.
want_reject enum_pattern_over_arity '
enum Shape { Circle(i64) }
fn main() {
    let s = Shape.Circle(5)
    match s { Circle(x, y) => println(to_string(x) + to_string(y)), }
}
'
# Enum-variant CONSTRUCTION arity: extra args dropped / too few left garbage.
want_reject enum_construct_over_arity '
enum Shape { Circle(i64) }
fn main() {
    let s = Shape.Circle(1, 2)
    match s { Circle(r) => println(to_string(r)), }
}
'
want_reject enum_construct_under_arity '
enum Pair { Two(i64, i64) }
fn main() {
    let p = Pair.Two(1)
    match p { Two(a, b) => println(to_string(a) + "," + to_string(b)), }
}
'
want_pass enum_correct_arity '
enum Shape { Circle(i64), Rect(i64, i64), Empty }
fn main() {
    let s = Shape.Rect(3, 4)
    match s {
        Circle(r) => println(to_string(r)),
        Rect(w, h) => { if w * h != 12 { exit(1) }  println("ok") },
        Empty => println("empty"),
    }
}
'

# Struct-literal missing fields: silently zeroed; a nested-struct field
# SEGFAULTED on first access.
want_reject struct_missing_scalar_field '
struct Point { x: i64, y: i64 }
fn main() { let p = Point { x: 1 }  println(to_string(p.y)) }
'
want_reject struct_missing_nested_field '
struct Inner { v: i64 }
struct Outer { inner: Inner, tag: i64 }
fn main() { let o = Outer { tag: 1 }  println(to_string(o.inner.v)) }
'
want_pass struct_all_fields_set '
struct Point { x: i64, y: i64 }
fn main() { let p = Point { x: 1, y: 2 }  if p.x + p.y != 3 { exit(1) }  println("ok") }
'

# --- Section-1 hardening round 2: trait conformance, actors, match literals.

# Trait/impl signature mismatch dispatched at the trait ABI while the body
# used the impl ABI -> SEGFAULT through a generic bound or dyn vtable.
want_reject trait_impl_param_mismatch '
trait Adder { fn add(self: Self, n: i64) -> i64 }
struct Acc { v: i64 }
impl Adder for Acc { fn add(self: Acc, n: str) -> str { return "hi" + n } }
fn call_through<T: Adder>(x: T, n: i64) -> i64 { return x.add(n) }
fn main() { let a = Acc { v: 1 }  println(to_string(call_through(a, 5))) }
'
want_reject impl_unknown_trait '
struct Cat { name: str }
impl Meower for Cat { fn meow(self: Cat) -> str { return "meow" } }
fn main() { let c = Cat { name: "tom" }  println(c.meow()) }
'
want_pass valid_trait_impl_generic_and_default '
trait Container<T> {
    fn get(self: Self) -> T
    fn describe(self: Self) -> str { return "a container" }
}
struct Box2 { v: i64 }
impl Container<i64> for Box2 { fn get(self: Box2) -> i64 { return self.v } }
fn main() {
    let b = Box2 { v: 42 }
    if b.get() != 42 { exit(1) }
    println(b.describe())
}
'

# Duplicate actor handlers mangled to one symbol -> internal Cranelift ABI
# dump at codegen; duplicate state fields resolved ambiguously.
want_reject dup_actor_handler '
actor Counter {
    count: i64,
    fn inc(self) { self.count = self.count + 1 }
    fn inc(self, n: i64) { self.count = self.count + n }
}
fn main() { let c = Counter()  c.inc()  println("done") }
'
want_reject dup_actor_state_field '
actor Boxy {
    count: i64,
    count: i64,
    fn get(self) -> i64 { return self.count }
}
fn main() { let b = Boxy()  println(to_string(b.get())) }
'
# Actor name colliding with a struct/enum corrupted the actor field table
# (incoherent "no field" errors into the actor'\''s own valid body).
want_reject actor_struct_name_collision '
actor Worker {
    tasks: i64,
    fn add(self) { self.tasks = self.tasks + 1 }
}
struct Worker { id: i64 }
fn main() { let w = Worker()  w.add()  println("done") }
'
want_pass valid_actor '
actor Counter {
    count: i64,
    fn inc(self) { self.count = self.count + 1 }
    fn add(self, n: i64) { self.count = self.count + n }
}
fn main() { let c = Counter()  c.inc()  c.add(5)  println("done") }
'

# Out-of-range match-arm literal truncated to the scrutinee width and could
# fire the wrong arm (999 aliased 231 on a u8).
want_reject match_arm_literal_out_of_range '
fn main() {
    let x: u8 = 231
    match x { 999 => println("matched 999"), 231 => println("matched 231"), _ => println("no"), }
}
'
want_pass valid_narrow_match '
fn main() {
    let x: u8 = 200
    match x { 100 => { exit(1) }, 200 => println("ok"), _ => { exit(1) }, }
}
'

# Self-referential top-level const stack-overflowed at const-eval instead of
# a compile error; forward refs to OTHER consts stay legal.
want_reject self_referential_const '
let X: i64 = X + 1
fn main() { println(to_string(X)) }
'
want_pass forward_ref_const_chain '
let A: i64 = B + 1
let B: i64 = 10
fn main() { if A != 11 { exit(1) }  println("ok") }
'

# --- Section-1 convergence residuals: trait arity/self-type + const cycles.

# Trait impl with fewer/more params than the trait -> Cranelift "mismatched
# argument count" ICE through a generic bound.
want_reject trait_impl_fewer_params '
trait Adder { fn add(self: Self, n: i64) -> i64 }
struct Acc { v: i64 }
impl Adder for Acc { fn add(self: Acc) -> i64 { return self.v } }
fn call_through<T: Adder>(x: T, n: i64) -> i64 { return x.add(n) }
fn main() { let a = Acc { v: 1 }  println(to_string(call_through(a, 5))) }
'
want_reject trait_impl_more_params '
trait Speaker { fn speak(self: Self) -> str }
struct Dog { name: str }
impl Speaker for Dog { fn speak(self: Dog, extra: str) -> str { return "woof " + extra } }
fn call_through<T: Speaker>(x: T) -> str { return x.speak() }
fn main() { let d = Dog { name: "rex" }  println(call_through(d)) }
'
# Impl method self type naming a DIFFERENT struct reinterprets the receiver
# layout -> SEGFAULT.
want_reject impl_method_wrong_self_type '
trait Speaker { fn speak(self: Self) -> str }
struct Dog { name: str }
struct Cat { a: i64, b: i64, c: i64, name: str }
impl Speaker for Dog { fn speak(self: Cat) -> str { return "cat: " + self.name } }
fn call_through<T: Speaker>(x: T) -> str { return x.speak() }
fn main() { let d = Dog { name: "rex" }  println(call_through(d)) }
'

# Const dependency cycles of length >= 2 stack-overflowed at const-eval.
want_reject mutual_const_cycle '
let A: i64 = B + 1
let B: i64 = A + 1
fn main() { println(to_string(A)) }
'
want_reject three_way_const_cycle '
let A: i64 = B + 1
let B: i64 = C + 1
let C: i64 = A + 1
fn main() { println(to_string(A)) }
'
# Cycle routed THROUGH a function call (interprocedural): the const-cycle
# detector must follow calls to the consts they transitively read.
want_reject const_cycle_via_function '
let A: i64 = helper()
fn helper() -> i64 { return A + 1 }
fn main() { println(to_string(A)) }
'
# A const initialized by a function that reads a DIFFERENT const (no cycle)
# must stay legal -- guards the interprocedural graph against false positives.
want_pass const_via_function_no_cycle '
let A: i64 = compute()
let B: i64 = 10
fn compute() -> i64 { return B * 2 }
fn main() { if A != 20 { exit(1) }  println("ok") }
'
# A long ACYCLIC forward chain must stay legal (guards the cycle detector
# against false positives).
want_pass acyclic_const_chain_3hop '
let A: i64 = B + 1
let B: i64 = C + 1
let C: i64 = 10
fn main() { if A != 12 { exit(1) }  println("ok") }
'

# --- Ownership analysis: reuse-after-share is safe (ARC), must NOT be blocked.
# These were false E0300/E0303 rejections of valid code.

# Extracting a struct/enum-typed field into a `let`, then reading the source
# field again, is an ARC share -- not a partial move.
want_pass reuse_aggregate_field_after_let '
enum Status { Active(i64), Inactive }
struct Account { status: Status, id: i64 }
fn main() {
    let acc = Account { status: Status.Active(42), id: 7 }
    let s = acc.status
    match acc.status {
        Active(n) => { if n != 42 { exit(1) }  println("ok") },
        Inactive => { exit(1) },
    }
}
'
# Same for a tuple positional element.
want_pass reuse_tuple_element_after_let '
fn main() {
    let t = ("hello", "label")
    let x = t.0
    if x != "hello" { exit(1) }
    if t.0 != "hello" { exit(1) }
    println("ok")
}
'
# Pushing a map into an array of maps, then reusing the map, is a share.
want_pass reuse_map_after_push '
fn main() {
    let mut inner: map<str, str> = {}
    inner["k"] = "deep"
    let mut am: [map<str, str>] = []
    am = push(am, inner)
    if inner["k"] != "deep" { exit(1) }
    if len(am) != 1 { exit(1) }
    println("ok")
}
'
# Placing a struct/enum/map var into a STRUCT LITERAL field shares it -- the
# source stays usable (same ARC-share class at the construction site).
want_pass reuse_var_after_struct_literal '
struct Wrapper { m: map<str, i64> }
fn main() {
    let mut m: map<str, i64> = {}
    m["x"] = 1
    let w = Wrapper { m: m }
    if len(m) != 1 { exit(1) }
    if w.m["x"] != 1 { exit(1) }
    println("ok")
}
'

# --- for-over-non-iterable: must be a compile error, NOT a runtime segfault ---
# `for c in <str>` (and map/set/scalar) read the value as an array header and
# segfaulted (exit 139). The type checker must reject them; array/range iterate.
want_reject for_over_str '
fn main() { let s = "hi"  for c in s { println("x") } }
'
want_reject for_over_map '
fn main() { let mut m: map<str,i64> = {}  m["a"] = 1  for x in m { println("y") } }
'
want_pass for_over_array_and_ranges '
fn main() {
    for x in [1, 2, 3] { println(to_string(x)) }
    for i in range(0, 2) { println(to_string(i)) }
    for i in 0..2 { println(to_string(i)) }
    let mut m: map<str, i64> = {}
    m["a"] = 1
    for k in keys(m) { println(k) }
}
'

# A mistyped enum variant in a match arm (capitalized, not a real variant)
# was silently accepted as a catch-all binding -- masking the intended arm and
# making the match spuriously exhaustive. It must be a typo error now.
want_reject match_variant_typo '
enum Color { Red, Green, Blue }
fn f(c: Color) -> i64 { match c { Red => 1, Green => 2, Bluee => 3 } }
fn main() { println(to_string(f(Blue))) }
'
want_reject match_option_variant_typo '
use std::option::{Option, Some, None}
fn main() { let o: Option<i64> = Some(5)  match o { Somee => println("x"), None() => println("n") } }
'
# ...but valid bare variants, a lowercase catch-all binding, and Some/None
# must still be accepted.
want_pass match_bare_variants_ok '
enum Color { Red, Green, Blue }
fn f(c: Color) -> i64 { match c { Red => 1, Green => 2, Blue => 3 } }
fn main() { println(to_string(f(Green))) }
'
want_pass match_lowercase_catchall_ok '
enum Color { Red, Green, Blue }
fn f(c: Color) -> i64 { match c { Red => 1, other => 99 } }
fn main() { println(to_string(f(Blue))) }
'
# A CAPITALIZED catch-all binding that is NOT close to any variant (and may
# name a real struct) is intentional, not a typo -- must be accepted (only a
# near-miss to an actual variant is flagged).
want_pass match_capitalized_catchall_ok '
struct Rect { w: i64 }
enum Shape { Circle(i64), Rectangle(i64, i64) }
fn tag(s: Shape) -> str { match s { Circle => "c", Rect => "other" } }
fn main() { println(tag(Shape.Circle(5))) }
'
# A GENERIC type alias parses but is not fully lowered (it leaks an unsized
# type into the AOT backend inside a generic function); it must be rejected
# with a clear diagnostic, not silently accepted then miscompiled.
want_reject generic_type_alias '
use std::result::{Result, Ok, Err}
type Pair<T> = Result<T, str>
fn wrap<T>(x: T) -> Pair<T> { return Ok(x) }
fn main() { match wrap("hi") { Ok(v) => println(v), Err(e) => println(e) } }
'
# ...but a NON-generic alias (the common case) is fully supported.
want_pass nongeneric_type_alias '
type IntRes = i64
type Pairi = (i64, str)
fn main() {
    let a: IntRes = 5
    let p: Pairi = (1, "x")
    println(to_string(a) + p.1)
}
'
# An actor stored in an array/map/tuple loses its type through the handle
# erasure, so a method call on it fails to LINK -- reject at check time with a
# clear diagnostic instead of silently accepting it and failing at the linker.
want_reject actor_in_array '
actor Worker { n: i64,  fn bump(self) { self.n = self.n + 1 } }
fn main() { let ws: [Worker] = [Worker()]  ws[0].bump() }
'
want_reject actor_in_map '
actor Worker { n: i64,  fn bump(self) { self.n = self.n + 1 } }
fn main() { let m: map<str, Worker> = {}  m["a"] = Worker()  m["a"].bump() }
'
# ...but an actor in a STRUCT FIELD or a plain local still works (the compiler
# recovers the actor type through a field / return).
want_pass actor_in_struct_field '
actor Worker { n: i64,  fn bump(self) { self.n = self.n + 1  println("ok") } }
struct Holder { w: Worker }
fn main() { let h = Holder { w: Worker() }  h.w.bump() }
'
# A @pure function calling an IMPURE function through a fn-typed value (a param
# or a returned/inline closure) bypassed the purity check -- the side effect ran
# and the fn was still marked pure. Reject the indirect call (unverifiable
# callee); direct calls to pure functions still work.
want_reject pure_indirect_impure '
@pure
fn apply(f: fn() -> i64) -> i64 { return f() }
fn do_impure() -> i64 { println("SIDE EFFECT")  return 1 }
fn main() { println(to_string(apply(do_impure))) }
'
want_pass pure_direct_pure '
@pure
fn helper(x: i64) -> i64 { return x + 1 }
@pure
fn use_it(x: i64) -> i64 { return helper(x) * 2 }
fn main() { println(to_string(use_it(5))) }
'

# --- recursive struct layout (wave-28) ---------------------------------------
# A struct stores its fields INLINE, so a cycle of plain struct fields is a
# value of infinite size. These type-checked clean and then made the COMPILER
# recurse forever computing the layout ("stack overflow (unbounded
# recursion?)"), with no diagnostic. A cycle through a HANDLE (array/map/
# Option) is finite and must keep working -- that is how trees and lists are
# written.
want_reject recursive_struct_self 'struct S { s: S }
fn main() { }'

want_reject recursive_struct_mutual 'struct A { b: B }
struct B { a: A }
fn main() { }'

want_reject recursive_struct_three_cycle 'struct A { b: B }
struct B { c: C }
struct C { a: A }
fn main() { }'

want_pass recursive_struct_via_array 'struct Tree { label: str, kids: [Tree] }
fn main() {
    let t = Tree { label: "root", kids: [] }
    println(t.label)
}'

want_pass recursive_struct_via_map 'struct Index { by_name: map<str, Index>, depth: i64 }
fn main() {
    let i = Index { by_name: {}, depth: 0 }
    println(to_string(i.depth))
}'

# A polymorphic builtin (`to_string`/`abs`/`min`/`max`/`len`/...) declares its
# param as the opaque `Type::Error` sentinel so it accepts any real value
# type. `unify`'s "Error unifies with anything" error-recovery escape hatch
# was never taught to exclude `Void` (a call with no return value is not a
# real value at all) -- `to_string(side_effect())` and `abs(side_effect())`
# used to type-check clean and silently print "0" at runtime on BOTH
# backends (the erased void slot read back as zero), with zero diagnostic,
# while the concretely-typed sibling case (`take_i64(side_effect())`)
# already correctly rejected the same shape. Found probing the CLI/REPL
# surface (the REPL's auto-print `to_string(<expr>)` wrapper hit this on
# every bare `println(..)` line, printing a spurious extra "0").
want_reject void_arg_to_string '
fn side_effect() { println("ran") }
fn main() { println(to_string(side_effect())) }'

want_reject void_arg_abs '
fn side_effect() { println("ran") }
fn main() { println(to_string(abs(side_effect()))) }'

want_pass polymorphic_builtins_still_work '
fn main() {
    println(to_string(42))
    println(to_string(abs(-5)))
    println(to_string(len("hello")))
    println(to_string(len([1, 2, 3])))
}'

# `coop_spawn(taskExpr)` shares to_string/abs/len's opaque Type::Error param
# shape but is NOT a value-argument position -- the argument is a deferred
# task expression handled specially at MIR lowering, so a void-returning
# task function is the normal, correct case (regressed `examples/async_io.kry`
# the first time the void-arg check above was added; must stay excluded).
want_pass coop_spawn_void_task_ok '
fn task() { println("ran") }
fn main() {
    coop_spawn(task())
    coop_run()
}'

# LEDGER item 40: a bool/f64 routed through an `[any]` CONTAINER was
# reinterpreted, not converted -- `any` erases to a bare i64 with no runtime
# type tag (item 6, ABI-blocked). Measured pre-fix: the SAME program printed
# three different values for `true` -- correct `true`, JIT `1`, AOT `-1` -- and
# the AOT path built clean, ran clean, exited 0. A silent wrong answer, which
# outranks a crash in this repo's ranking doctrine. Item 24 closed the direct
# `let x: any = <bool>` shape; this is its container sibling, checked at the
# call site because that is the last point a concrete type still exists.
want_reject bool_through_any_array '
fn log_event(args: [any]) {
    let b: any = args[0]
    println("logged: " + to_string(b))
}
fn main() { log_event([true]) }'

want_reject f64_through_any_array '
fn log_event(args: [any]) { println(to_string(args[0])) }
fn main() { log_event([3.5]) }'

want_reject bool_through_any_map_value '
fn sink(m: map<str, any>) { println(to_string(m["k"])) }
fn main() { sink({"k": true}) }'

# LEDGER item 40b, CLOSED 2026-08-15: `str` routed through an `[any]`
# CONTAINER is a different mechanism from bool/f64 (a `str` handle is already
# i64-shaped, so it survives the erasure intact and only RENDERS wrong on
# read-back -- measured pre-fix: `log_event(["hello"])` printed a raw POINTER
# `140698792906752`, not the string). Blocking it was deliberately deferred
# because `[any]` still appeared in two live stdlib signatures
# (`std::iter::count`, `std::result::to_array`); both were migrated to a real
# generic `<T>` first (see the no-cascade complements below), clearing the
# blocker, so this can now reject like bool/f64/f32 above.
want_reject str_through_any_array '
fn log_event(args: [any]) { println(to_string(args[0])) }
fn main() { log_event(["hello"]) }'

# NO-CASCADE complements for the four above. `[any]` exists to carry i64
# values, which ARE already i64-shaped and unaffected by the erasure --
# rejecting that would break the feature instead of fixing it. And the check
# must NOT fire at the TOP level, where a bare `Type::Error` param is also
# how the polymorphic builtins are typed.
want_pass i64_through_any_array_still_works '
fn log_event(args: [any]) { println(to_string(args[0])) }
fn main() { log_event([42]) }'

want_pass polymorphic_builtins_with_bool_still_work '
fn main() {
    println(to_string(true))
    println(to_string(1.5))
}'

# The two former `[any]` stdlib signatures, migrated to `<T>` to clear the
# item-40b blocker, must still work with a concrete `str` element -- proof
# the migration did not just move the erasure elsewhere.
want_pass iter_count_generic_still_works '
use std::iter::{count}
fn main() {
    let xs: [str] = ["a", "b", "c"]
    println(to_string(count(xs)))
}'

want_pass result_to_array_generic_still_works '
use std::result::{Result, Ok, to_array}
fn get() -> Result<str, str> {
    return Ok("hi-there")
}
fn main() {
    let arr: [str] = to_array(get())
    println(arr[0])
}'

# --- G4 round 11 (v1.4): `to_array` is now `fn to_array<T, E>(r: Result<T, E>) -> [T]`,
# so `T` binds from the argument. Every probe below used to be rejected because
# `T` was unbindable (a raw pointer, or a forged handle, came out); now each one
# is SOUND and must print the real payload on JIT and on LLVM AOT. The Err
# cases observe the empty array's length. The history below is kept as record.
# --- LEDGER item 40c, CLOSED: unannotated `std::result::to_array<T>` used to
# silently render a raw pointer (item 40b's own CLOSED entry falsely claimed
# it printed the real string). `to_array<T>(r: Result) -> [T]`'s param is the
# hand-rolled `std::result::Result` enum (payload `any`), not the compiler's
# real generic `Type::Result` -- so `T` has nothing to unify against on the
# ARGUMENT side. Fix: the checker now tracks every unannotated
# `let x = generic_fn(..)` binding whose callee has its own generic params,
# and rejects it at END-OF-MODULE (E0110) if `T` is STILL unresolved once
# every unification in the whole program has had a chance to run -- a clean
# compile error instead of shipping the erasure sentinel through codegen.
# When something ELSE in the same function genuinely pins `T` down later
# (not just a polymorphic `println`-style opaque-any sink, which unifies
# with anything and binds nothing), the checker now also propagates that
# resolved type to MIR, so the binding is inferred correctly with NO
# annotation needed -- proven by the second probe below.
want_output to_array_unannotated_binding_silent_wrong_answer 'hi-there' '
use std::result::{to_array}
fn main() { let a = to_array(Ok("hi-there"))  println(a[0]) }'

want_output to_array_unannotated_binding_err_case '0' '
use std::result::{to_array}
fn main() { let a = to_array(Err("boom"))  println(len(a)) }'

# The rejection is a pure SIGNATURE-SHAPE check (does `to_array`'s own
# declared generic param appear in its own declared param list -- it does
# not), independent of the call site or surrounding context. So it still
# fires even when something else in the same function would otherwise let
# `T` unify against a concrete type later -- deliberately: a per-call-site
# deferred "did it end up concrete by end of module" version of this check
# was tried first and reverted (see the item 40c LEDGER entry) because it
# false-positived inside ANY generic function/struct whose own body is
# checked once with an abstract placeholder for its OWN type param (e.g.
# `push<T>(arr: [T], val: T) -> [T]` called from inside a generic struct
# method), where that placeholder never looks "resolved to concrete" during
# the single template-checking pass even though it is perfectly sound.
want_output to_array_unannotated_binding_not_rescued_by_later_use 'hi-there
hi-there' '
use std::result::{to_array}
fn show(s: str) { println(s) }
fn main() {
    let a = to_array(Ok("hi-there"))
    show(a[0])
    println(a[0])
}'

# NO-CASCADE complement: a generic whose param DOES mention its own type
# param (the normal, common shape) must NOT be affected by this check, even
# when called from inside an unrelated generic context. `push<T>` is the
# sharpest version of this -- it is what item 40c's fix regressed on the
# FIRST attempt (a deferred "did T end up concrete" check flagged `push`
# calls inside `conf_generics.kry`'s generic struct methods with wrong
# spans, because the struct's OWN `V` type param never resolves to
# concrete during that single check pass).
want_pass push_generic_unannotated_binding_still_works '
fn main() {
    let mut a: [i64] = []
    let b = push(a, 5)
    println(to_string(b[0]))
}'

# --- LEDGER item 48 (reopened from 40c): the unbindable-generic check above
# only ever matched `value` when it was DIRECTLY a bare `let x =
# generic_fn(..)` FnCall -- it never walked a DESTRUCTURING pattern, so
# `let (a, n) = (to_array(Ok("hi-there")), 5)` passed `kryos check` clean
# (rc=0, no diagnostic) and printed a raw pointer at `a[0]` on both backends
# (live repro, measured pre-fix). Fix: `check_unbindable_generic_binding`
# walks the pattern/value pair recursively for Tuple and Struct destructuring
# (any nesting depth) and additionally recurses into Array/Tuple LITERAL
# elements for a non-destructured single-name binding, since neither has a
# per-slot DECLARED type to constrain a generic return against (unlike a
# struct literal field, which is externally constrained by the struct's own
# declared field type -- see the no-cascade complements below).

want_output to_array_unannotated_tuple_destructure_first_element 'hi-there' '
use std::result::{to_array}
fn main() { let (a, n) = (to_array(Ok("hi-there")), 5)  println(a[0]) }'

want_output to_array_unannotated_tuple_destructure_nonfirst_element 'hi-there' '
use std::result::{to_array}
fn main() { let (n, a) = (5, to_array(Ok("hi-there")))  println(a[0]) }'

want_output to_array_unannotated_tuple_destructure_err_case '0' '
use std::result::{to_array}
fn main() { let (a, n) = (to_array(Err("boom")), 5)  println(len(a)) }'

want_output to_array_unannotated_nested_tuple_destructure 'hi-there' '
use std::result::{to_array}
fn main() { let ((a, b), c) = ((to_array(Ok("hi-there")), 1), 2)  println(a[0]) }'

# A struct pattern is unreachable as the TOP-LEVEL pattern of a `let`
# (`parse_let` only recognizes a leading `(` for destructuring) but IS
# reachable nested inside a tuple pattern. `bind_pattern_with_mut`'s own
# `Pattern::Struct` arm binds each field through a brand-new `fresh_var()`,
# never linked back to the struct's actual declared field type -- so unlike
# a plain `let h = Holder { a: to_array(..), .. }` (sound, see the no-cascade
# complement below), this shape is NOT externally constrained. Ground truth
# probed with this arm of the fix temporarily disabled: this exact program
# passed `check` clean and then PANICKED at runtime ("array is null") -- a
# real, reachable crash from the same root cause, not a hypothetical.
want_output to_array_unannotated_struct_pattern_nested_in_tuple 'hi-there' '
use std::result::{to_array}
struct Holder { a: [str], n: i64 }
fn main() {
    let (Holder { a, n }, x) = (Holder { a: to_array(Ok("hi-there")), n: 5 }, 9)
    println(a[0])
}'

# Array-literal wrapping: no destructuring pattern at all (single name `arr`
# binds the whole array), but the call's result still lands in an
# unconstrained slot. Measured pre-fix: passed `check` clean, printed a raw
# pointer at `arr[0][0]`.
want_output to_array_unannotated_inside_array_literal 'hi-there' '
use std::result::{to_array}
fn main() { let arr = [to_array(Ok("hi-there"))]  println(arr[0][0]) }'

# Bare tuple bound to a single name (no pattern) -- the same unconstrained-
# literal-container argument as the array case, one level up.
want_output to_array_unannotated_bare_tuple_no_pattern 'hi-there' '
use std::result::{to_array}
fn main() { let t = (to_array(Ok("hi-there")), 5)  println(t.0[0]) }'

# LEDGER item 50: the MODULE-QUALIFIED spelling of the same call. Until item
# 50 taught MIR to monomorphize `result::to_array(..)`, this shape died as a
# LINK failure (`use of undefined value '@to_array'`), so item 48's check
# never had to cover it. Once it links it is exactly item 48's silent-wrong-
# answer class again: measured live, `check` rc=0 clean and a raw pointer
# (`140699791077376`) printed on both backends. `report_unbindable_generic_call`
# resolves both spellings now. Each probe below has an unqualified twin above,
# and the two spellings must agree.
want_output to_array_unannotated_qualified_call 'hi-there' '
use std::result::{to_array}
fn main() { let a = result::to_array(Ok("hi-there"))  println(a[0]) }'

want_output to_array_unannotated_qualified_tuple_destructure 'hi-there' '
use std::result::{to_array}
fn main() { let (a, n) = (result::to_array(Ok("hi-there")), 5)  println(a[0]) }'

# The qualified spelling must also agree on the ARGUMENT-TYPED shape: `T` is
# structurally unbindable from any argument (it appears in no param type), so
# annotating the ARGUMENT does not help and this is rejected unqualified too.
# Pins the two spellings to the same verdict rather than only to "rejected".
want_output to_array_unannotated_qualified_typed_arg '42' '
use std::result::{Result, Ok, to_array}
fn main() { let r: Result<i64, str> = Ok(42)  let a = result::to_array(r)  println(a[0]) }'

# NO-CASCADE complements: shapes that must NOT be flagged, because the call
# result lands in a position with a real DECLARED type constraining it, or
# the callee is not an unbindable generic at all.

# A StructLiteral field value IS externally constrained by the struct's own
# declared field type -- `T` is bound via ordinary field unification when the
# whole struct literal is bound to a single (non-destructured) name. Proven
# correct at RUNTIME, not just "not rejected": prints the real string.
want_pass to_array_in_struct_literal_field_still_works '
use std::result::{to_array}
struct Holder { a: [str], n: i64 }
fn main() { let h = Holder { a: to_array(Ok("hi-there")), n: 5 }  println(h.a[0]) }'

# A generic call result passed DIRECTLY as a call argument is constrained by
# the callee's own declared (concrete) parameter type -- also proven correct
# at runtime.
want_pass to_array_as_call_argument_still_works '
use std::result::{to_array}
fn show(a: [str]) { println(a[0]) }
fn main() { show(to_array(Ok("hi-there"))) }'

# A normal generic (`push<T>`, `T` DOES appear in its own param list) inside
# a tuple destructure must not be falsely flagged -- guards the Tuple-walk
# against the same false-positive class item 40c's first (reverted) attempt
# hit for `push` inside a generic struct method.
want_pass push_generic_still_works_inside_tuple_destructure '
fn main() {
    let mut a: [i64] = []
    let (b, c) = (push(a, 5), 9)
    println(to_string(b[0]) + "," + to_string(c))
}'

# A non-generic call inside an array literal must not be falsely flagged --
# guards the new Array-literal walk against over-triggering on ordinary code.
want_pass normal_call_still_works_inside_array_literal '
fn make() -> str { return "ok" }
fn main() { let arr = [make(), make()]  println(arr[0]) }'

# LEDGER item 50 no-cascade complements. The qualified arm of
# `report_unbindable_generic_call` resolves `type_name::method` by NAME
# against the module namespace, so it has more ways to over-trigger than the
# unqualified arm. Each of these must still run clean.

# An ANNOTATED qualified call: the annotation supplies `T`, so the whole
# check is gated off (`if ty.is_none()`). Runtime-verified, not merely
# accepted -- prints the string, not a pointer.
want_pass qualified_unbindable_with_annotation_still_works '
use std::result::{Result, Ok, to_array}
fn main() { let a: [str] = result::to_array(Ok("hi-there"))  println(a[0]) }'

# A qualified call to a BINDABLE generic (`count<T>(arr: [T]) -> i64`: `T` DOES
# appear in a param) unannotated -- the signature-shape predicate must not fire.
want_pass qualified_bindable_generic_still_works '
use std::iter::{count}
fn main() { let nums: [i64] = [1, 2, 3]  println(to_string(iter::count(nums))) }'

# A qualified TWO-param generic whose return type is inferred from the args --
# the second half of item 50 (`infer_generic_fn_call_ret`). Pre-fix this
# inferred Void and failed codegen on `.0` with a struct-propagation error.
want_pass qualified_two_param_generic_return_infers '
use std::iter::{zip}
fn main() {
    let nums: [i64] = [1, 2, 3]
    let tags: [str] = ["a", "b", "c"]
    let pairs = iter::zip(nums, tags)
    println(to_string(pairs[1].0) + pairs[1].1)
}'

# A qualified unbindable call in a position with a real DECLARED type (a
# struct-literal field, a concrete-typed call param) is soundly constrained,
# exactly as the unqualified twins above are -- must not be flagged.
want_pass qualified_in_struct_literal_field_still_works '
use std::result::{Result, Ok, to_array}
struct Holder { xs: [i64] }
fn main() { let r: Result<i64, str> = Ok(9)  let h = Holder { xs: result::to_array(r) }  println(to_string(h.xs[0])) }'

want_pass qualified_as_call_argument_still_works '
use std::result::{Result, Ok, to_array}
fn show(v: [i64]) { println(to_string(v[0])) }
fn main() { let r: Result<i64, str> = Ok(7)  show(result::to_array(r)) }'

# --- builtin `contains` shape (2026-10-30) ----------------------------------
# Its params are lenient, so an array / number first argument compiled and then
# read the handle as a string (segfault). Arrays of int/f64/bool/char/str are
# supported; every other shape is a clean E0100.
want_pass contains_array_supported_elems '
fn main() {
  let a = [5, 2, 9]
  let s = ["x", "y"]
  let f = [1.5, 2.5]
  if not (contains(a, 2) and contains(s, "y") and contains(f, 2.5) and contains("ab", "b")) { exit(1) }
}'
want_reject_e0100 contains_number_first_arg '
fn main() { let a = 5
  println("{contains(a, 5)}") }'
want_reject_e0100 contains_array_of_structs '
struct P { n: i64 }
fn main() { let a = [P { n: 1 }]
  println("{contains(a, P { n: 1 })}") }'
want_reject_e0100 contains_nested_array '
fn main() { let a = [[1], [2]]
  println("{contains(a, [1])}") }'
want_reject_e0100 contains_array_needle_type '
fn main() { let a = [1, 2]
  println("{contains(a, "x")}") }'
want_reject_e0100 contains_str_with_int_needle '
fn main() { println("{contains("abc", 1)}") }'
# A reference-typed first argument used to pass the gate (it peeled the `&`),
# miss the MIR array/map arms and read the handle as a string: rc=139 / rc=98.
want_reject_e0100 contains_ref_array_param '
fn by_ref(a: &[i64], v: i64) -> bool { return contains(a, v) }
fn main() { let a = [5, 2, 9]
  println("{by_ref(&a, 2)}") }'
want_reject_e0100 contains_mut_ref_array_param '
fn mut_has(a: &mut [i64], v: i64) -> bool { return contains(a, v) }
fn main() { let mut a = [5, 2, 9]
  println("{mut_has(&mut a, 2)}") }'
want_reject_e0100 contains_ref_str_array_local '
fn main() { let a = ["x", "y"]
  let r = &a
  println("{contains(r, "y")}") }'
want_reject_e0100 contains_ref_str_param '
fn has(s: &str, n: str) -> bool { return contains(s, n) }
fn main() { let s = "hello"
  println("{has(&s, "ell")}") }'
want_reject_e0100 contains_ref_map_param '
fn has(m: &map<str, i64>, k: str) -> bool { return contains(m, k) }
fn main() { let mut m: map<str, i64> = {}
  m["a"] = 1
  println("{has(&m, "a")}") }'
# An `any` parameter and an un-annotated closure parameter carry no usable type
# at the call, so MIR took the STRING path for an array / map (rc=139 on every
# leg). A non-str needle cannot belong to a str: clean E0100. A str needle keeps
# the string reading (an un-annotated closure param is inferred str).
want_reject_e0100 contains_any_param_int_needle '
fn has(a: any, v: i64) -> bool { return contains(a, v) }
fn main() { println("{has([1, 3], 3)}") }'
want_reject_e0100 contains_untyped_closure_param_int_needle '
fn main() { let f = |a| contains(a, 3)
  println("{f([1, 3])}") }'
want_reject_e0100 contains_untyped_closure_param_array_arg '
fn main() { let f = |s| contains(s, "x")
  println("{f(["x"])}") }'
want_pass contains_untyped_closure_param_str '
fn main() { let f = |s| contains(s, "x")
  if not (f("axb") and not f("abc")) { exit(1) } }'
# v1.4 (A7): an `any` has no runtime tag, so `contains` on one is rejected even
# with a str needle -- the str path read a [i64]'s elements or a map header as
# strings (segfault).
want_reject_e0100 contains_any_param_str '
fn has(a: any, v: str) -> bool { return contains(a, v) }
fn main() { if not has("axb", "x") { exit(1) } }'
want_reject_e0100 contains_any_param_str_array '
fn has(a: any, v: str) -> bool { return contains(a, v) }
fn main() {
  let a = ["x", "y"]
  let e: [str] = []
  if not (has(a, "y") and not has(a, "z") and not has(e, "x") and has("axb", "x") and not has("abc", "x")) { exit(1) } }'
want_reject_e0100 contains_map_wrong_needle '
fn main() { let m: map<str, i64> = {"a": 1}
  println("{contains(m, 1)}") }'
want_reject_e0100 contains_int_map_str_needle '
fn main() { let m: map<i64, i64> = {1: 2}
  println("{contains(m, "a")}") }'

# --- undeclared payload type (wave: undeclared-payload-type) -----------------
# M1 (item 40c/48 residual): an UNBOUND return-only generic reaching an index,
# a `for`, or an interpolation (no `let`) printed a raw pointer on both
# backends. Every position where nothing binds it is E0110 now; the forms
# something DOES bind (an annotation, a typed parameter) and `len` (which never
# observes the element) stay accepted.
want_output to_array_index_in_println 'hi' '
use std::result::{Result, Ok, to_array}
fn main() {
    let r: Result<str, str> = Ok("hi")
    println(to_array(r)[0])
}'
want_output to_array_for_loop 'hi' '
use std::result::{Result, Ok, to_array}
fn main() {
    let r: Result<str, str> = Ok("hi")
    for x in to_array(r) { println(x) }
}'
want_output to_array_interpolated_index 'hi' '
use std::result::{Result, Ok, to_array}
fn main() {
    let r: Result<str, str> = Ok("hi")
    println("{to_array(r)[0]}")
}'
want_output to_array_qualified_index 'hi' '
use std::result::{Result, Ok, to_array}
fn main() {
    let r: Result<str, str> = Ok("hi")
    println(result::to_array(r)[0])
}'
want_pass to_array_typed_param_still_binds '
use std::result::{Result, Ok, to_array}
fn show(a: [str]) { println(a[0]) }
fn main() {
    let r: Result<str, str> = Ok("hi")
    show(to_array(r))
}'
want_pass to_array_len_never_observes_element '
use std::result::{Result, Ok, to_array}
fn main() {
    let r: Result<str, str> = Ok("hi")
    if len(to_array(r)) != 1 { exit(1) }
}'

# A2 / bare-result-option: the payload of a BARE `Result` / `Option` (no type
# arguments) is erased to i64, so binding it printed a raw pointer on both
# backends. Binding a payload out of one is E0110 (annotate `Result<T, E>` /
# `Option<T>`); matching it without binding, and the annotated twins, are fine.
want_reject_e0110 bare_result_return_bind '
use std::result::{Result, Ok, Err}
fn get(s: str) -> Result { return Ok(s) }
fn main() {
    match get("hello") {
        Ok(v) => println(v),
        Err(e) => println("err"),
    }
}'
want_reject_e0110 bare_result_return_bind_via_let '
use std::result::{Result, Ok, Err}
fn get(s: str) -> Result { return Ok(s) }
fn main() {
    let r = get("hello")
    match r {
        Ok(v) => println(v),
        Err(e) => println("err"),
    }
}'
want_reject_e0110 bare_option_return_bind '
use std::option::{Option}
fn get(s: str) -> Option { return Some(s) }
fn main() {
    match get("hello") {
        Some(v) => println(v),
        None => println("none"),
    }
}'
want_reject_e0110 bare_result_param_bind '
use std::result::{Result, Ok, Err}
fn show(r: Result) {
    match r {
        Ok(v) => println(v),
        Err(e) => println(e),
    }
}
fn main() { show(Ok("x")) }'
want_pass bare_result_param_no_payload_bind '
use std::result::{Result, Ok, Err}
fn is_good(r: Result) -> bool {
    match r {
        Ok(_) => return true,
        Err(_) => return false,
    }
}
fn main() { if not is_good(Ok("x")) { exit(1) } }'
want_pass annotated_result_return_bind '
use std::result::{Result, Ok, Err}
fn get(s: str) -> Result<str, str> { return Ok(s) }
fn main() {
    match get("hello") {
        Ok(v) => println(v),
        Err(e) => println(e),
    }
}'

# --- LEDGER item 6: no `str`/`bool`/`f64`/`f32` enters a slot that is, or contains, `any` ----------------
# `any` is erased to a bare i64 with NO runtime tag (a tagged `any` is not on the table): a `str` handle is
# i64-shaped, so it survives the erasure but prints as a raw pointer when read back; bool/f64/f32 are
# reinterpreted. Items 24/40/40b closed three shapes at the one point a concrete type still existed;
# item 6 is the rest. ONE rule: every store into a declared slot (call argument, return value and
# implicit tail, `let`, assignment, struct field, variant payload, closure return, array concatenation)
# is recorded and judged by one structural walk at the end of the check; a store whose value type is a
# GENERIC parameter of the enclosing declaration stays pending and is judged again under each
# instantiation (the post-monomorphization check: every call, method call on a generic receiver, static
# method and trait method reached through a bound), reported at the instantiating call with the store's
# own span attached. The earlier passes enumerated slot shapes one by one and each left new ones
# uncovered (a generic `T` into an array literal in an `[any]` slot, a tuple element, a container
# return, a method of a generic impl, static/trait method sinks, fn-typed positions); every one of
# those shapes is a row below. An immutable `let x: any = <str>` keeps its `str` type (its only value
# is statically known), which is the working shape the oracle row `6` pins; i64 and handle values stay
# legal in every `any` slot.
# --- a generic body storing its type parameter in an `any` slot (rejected at the instantiating call, E0110) ---
want_reject_any any6_g_let_mut '
fn show<T>(s: T) {
    let mut x: any = s
    println(to_string(x))
}
fn main() { show("hi") }
'
want_reject_e0110 any6_g_let_imm '
fn show<T>(s: T) {
    let x: any = s
    println(to_string(x))
}
fn main() { show("hi") }
'
want_reject_any any6_g_arr_literal '
fn arr<T>(s: T) {
    let a: [any] = [s]
    println(to_string(a[0]))
}
fn main() { arr("hi") }
'
want_reject_any any6_g_tuple_elem '
fn tup<T>(s: T) {
    let t: (any, i64) = (s, 1)
    println(to_string(t.0))
}
fn main() { tup("hi") }
'
want_reject_any any6_g_container_return '
fn first<T>(s: T) -> [any] { return [s] }
fn main() {
    let a = first("hi")
    println(to_string(a[0]))
}
'
want_reject_any any6_g_container_return_tail '
fn first<T>(s: T) -> [any] { [s] }
fn main() {
    let a = first("hi")
    println(to_string(a[0]))
}
'
want_reject_any any6_g_impl_method '
struct Wrap<T> { v: T }
impl<T> Wrap<T> {
    fn show(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}
fn main() {
    let w = Wrap { v: "hi" }
    w.show()
}
'
want_reject_any any6_g_impl_method_annot_self '
struct Wrap<T> { v: T }
impl<T> Wrap<T> {
    fn show(self: Wrap<T>) {
        let mut x: any = self.v
        println(to_string(x))
    }
}
fn main() {
    let w = Wrap { v: "hi" }
    w.show()
}
'
want_reject_any any6_g_static_method '
struct Wrap<T> { v: T }
impl<T> Wrap<T> {
    fn make(v: T) -> Wrap<T> {
        let mut x: any = v
        println(to_string(x))
        return Wrap { v: v }
    }
}
fn main() {
    let w = Wrap::make("hi")
}
'
want_reject_any any6_g_trait_impl_method '
trait Show { fn show(self) }
struct Wrap<T> { v: T }
impl<T> Show for Wrap<T> {
    fn show(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}
fn main() {
    let w = Wrap { v: "hi" }
    w.show()
}
'
want_reject_any any6_g_chain '
fn inner<U>(y: U) {
    let mut z: any = y
    println(to_string(z))
}
fn outer<T>(x: T) { inner(x) }
fn main() { outer("hi") }
'
want_reject_e0110 any6_g_chain_wrapped '
fn inner<U>(y: [U]) {
    let mut z: any = y[0]
    println(to_string(z))
}
fn outer<T>(x: T) { inner([x]) }
fn main() { outer("hi") }
'
want_reject_e0110 any6_g_field_into_any_param '
struct Wrap<T> { v: T }
fn takes(a: any) { println(to_string(a)) }
fn f<T>(w: Wrap<T>) { takes(w.v) }
fn main() { f(Wrap { v: "hi" }) }
'
want_reject_any any6_g_closure_capture '
fn f<T>(s: T) {
    let g = fn() {
        let mut x: any = s
        println(to_string(x))
    }
    g()
}
fn main() { f("hi") }
'
want_reject_e0110 any6_g_elem_of_arr '
fn f<T>(xs: [T]) {
    let mut x: any = xs[0]
    println(to_string(x))
}
fn main() { f(["hi"]) }
'
want_reject_any any6_g_variant_payload '
enum E { A(any) }
fn mk<T>(s: T) -> E { return E.A(s) }
fn main() { let e = mk("hi") }
'
want_reject_any any6_g_struct_field '
struct H { v: any }
fn mk<T>(s: T) -> H { return H { v: s } }
fn main() { let h = mk("hi") }
'
want_reject_any any6_g_any_param '
fn takes(a: any) { println(to_string(a)) }
fn f<T>(s: T) { takes(s) }
fn main() { f("hi") }
'
want_reject_any any6_g_generic_container_any '
struct W<T> { v: T }
fn f<T>(s: T) {
    let w: W<any> = W { v: s }
}
fn main() { f("hi") }
'
want_reject_any any6_g_option_any '
use std::option::{Option, Some}
fn f<T>(s: T) {
    let o: Option<any> = Some(s)
}
fn main() { f("hi") }
'
want_reject_any any6_g_assign '
fn f<T>(s: T) {
    let mut x: any = 0
    x = s
    println(to_string(x))
}
fn main() { f("hi") }
'
want_reject_any any6_g_map_value '
fn f<T>(s: T) {
    let m: map<str, any> = {"k": s}
}
fn main() { f("hi") }
'
want_reject_e0110 any6_g_f64_let_mut '
fn show<T>(s: T) {
    let mut x: any = s
    println(to_string(x))
}
fn main() { show(1.5) }
'
want_reject_e0110 any6_g_bool_param '
fn takes(a: any) { println(to_string(a)) }
fn f<T>(s: T) { takes(s) }
fn main() { f(true) }
'
want_reject_any any6_g_fn_param_call '
fn run<T>(f: fn(any), s: T) { f(s) }
fn pr(a: any) { println(to_string(a)) }
fn main() { run(pr, "hi") }
'
want_reject_any any6_g_closure_ret_any '
fn mk<T>(s: T) -> fn() -> any { return fn() { s } }
fn main() { let f = mk("hi") }
'
want_reject_e0110 any6_g_fn_value '
fn show<T>(s: T) {
    let mut x: any = s
    println(to_string(x))
}
fn main() {
    let f = show
    f("hi")
}
'
want_reject_e0110 any6_g_bound '
trait Name { fn name(self) -> str }
struct P {}
impl Name for P { fn name(self) -> str { return "p" } }
fn f<T: Name>(x: T, s: str) {
    let mut y: any = s
}
fn main() { f(P {}, "hi") }
'
want_pass any6_g_recursive_ok '
fn rec<T>(x: T, n: i64) {
    if n > 0 { rec(x, n - 1) }
}
fn main() { rec("hi", 3) }
'
want_reject_e0110 any6_g_recursive_sink '
fn rec<T>(x: T, n: i64) {
    let mut y: any = x
    if n > 0 { rec(x, n - 1) }
}
fn main() { rec("hi", 3) }
'
want_reject_e0110 any6_g_mutual_recursion_sink '
fn a<T>(x: T, n: i64) {
    if n > 0 { b(x, n - 1) }
}
fn b<U>(y: U, n: i64) {
    let mut z: any = y
    if n > 0 { a(y, n - 1) }
}
fn main() { a("hi", 3) }
'
want_reject_e0110 any6_g_two_params '
fn pick<A, B>(a: A, b: B) {
    let mut x: any = b
}
fn main() { pick(1, "hi") }
'
want_pass any6_g_two_params_ok '
fn pick<A, B>(a: A, b: B) {
    let mut x: any = a
}
fn main() { pick(1, "hi") }
'
want_reject_e0110 any6_g_enum_method '
enum Maybe<T> { Has(T), Nope }
impl<T> Maybe<T> {
    fn sink(self: Maybe<T>, v: T) {
        let mut x: any = v
    }
}
fn main() {
    let m: Maybe<str> = Maybe.Nope
    m.sink("hi")
}
'
want_reject_e0110 any6_g_struct_method_two_sites '
struct Wrap<T> { v: T }
impl<T> Wrap<T> {
    fn sink(self: Wrap<T>) { let mut x: any = self.v }
}
fn main() {
    let a = Wrap { v: 1 }
    a.sink()
    let b = Wrap { v: "s" }
    b.sink()
}
'
want_pass any6_g_struct_method_i64_only '
struct Wrap<T> { v: T }
impl<T> Wrap<T> {
    fn sink(self: Wrap<T>) { let mut x: any = self.v }
}
fn main() {
    let a = Wrap { v: 1 }
    a.sink()
}
'
want_reject_e0110 any6_g_method_calls_sibling '
struct Wrap<T> { v: T }
impl<T> Wrap<T> {
    fn inner(self: Wrap<T>) { let mut x: any = self.v }
    fn outer(self: Wrap<T>) { self.inner() }
}
fn main() {
    let b = Wrap { v: "s" }
    b.outer()
}
'
want_reject_e0110 any6_g_unannotated_self_sibling '
struct Wrap<T> { v: T }
impl<T> Wrap<T> {
    fn inner(self) { let mut x: any = self.v }
    fn outer(self) { self.inner() }
}
fn main() {
    let b = Wrap { v: "s" }
    b.outer()
}
'

# --- generic declarations that must keep working (an i64 sink, no sink, another instantiation) ---
want_output any6_c_g_i64_let_mut '5' '
fn show<T>(s: T) {
    let mut x: any = s
    println(to_string(x))
}
fn main() { show(5) }
'
want_jit_output any6_c_g_i64_arr '7' '
fn arr<T>(s: T) {
    let a: [any] = [s]
    println(to_string(a[0]))
}
fn main() { arr(7) }
'
want_output any6_c_g_i64_impl '9' '
struct Wrap<T> { v: T }
impl<T> Wrap<T> {
    fn show(self: Wrap<T>) {
        let mut x: any = self.v
        println(to_string(x))
    }
}
fn main() {
    let w = Wrap { v: 9 }
    w.show()
}
'
want_reject_e0110 any6_c_g_two_inst_one_ok '
fn show<T>(s: T) {
    let mut x: any = s
    println(to_string(x))
}
fn main() {
    show(5)
    show("hi")
}
'
want_jit_output any6_c_g_no_sink 'hi' '
fn show<T>(s: T) { println(to_string(s)) }
fn main() { show("hi") }
'
want_jit_output any6_c_g_to_string_f64 '1.5' '
fn show<T>(s: T) { println(to_string(s)) }
fn main() { show(1.5) }
'
want_jit_output any6_c_g_array_param 'hi' '
fn first<T>(xs: [T]) -> T { return xs[0] }
fn main() { println(first(["hi"])) }
'
want_jit_output any6_c_g_struct_arr '2' '
struct P { n: i64 }
fn f<T>(xs: [T]) {
    let mut x: any = xs
    println(to_string(len(xs)))
}
fn main() { f([P { n: 1 }, P { n: 2 }]) }
'
want_jit_output any6_c_g_wrap_no_any 'hi' '
struct Wrap<T> { v: T }
impl<T> Wrap<T> {
    fn get(self: Wrap<T>) -> T { return self.v }
}
fn main() {
    let w = Wrap { v: "hi" }
    println(w.get())
}
'
want_jit_output any6_c_g_other_method_ok 'hi' '
struct Wrap<T> { v: T }
impl<T> Wrap<T> {
    fn get(self: Wrap<T>) -> T { return self.v }
    fn sink(self: Wrap<T>) { let mut x: any = self.v }
}
fn main() {
    let w = Wrap { v: "hi" }
    println(w.get())
}
'

# --- non-generic slots: parameters, returns, lets, assignments, fields, variants, containers, fn-typed positions ---
want_reject_any any6_s_param_str '
fn show(a: any) { println(to_string(a)) }
fn main() { show("hi") }
'
want_reject_e0110 any6_s_param_f64 '
fn show(a: any) { println(to_string(a)) }
fn main() { show(1.5) }
'
want_reject_e0110 any6_s_param_bool '
fn show(a: any) { println(to_string(a)) }
fn main() { show(true) }
'
want_output any6_s_param_i64 '42' '
fn show(a: any) { println(to_string(a)) }
fn main() { show(42) }
'
want_reject_any any6_s_ret_explicit '
fn pick() -> any { return "hi" }
fn main() { println(to_string(pick())) }
'
want_reject_any any6_s_ret_tail '
fn pick() -> any { "hi" }
fn main() { println(to_string(pick())) }
'
want_reject_e0110 any6_s_ret_tail_if '
fn pick(b: bool) -> any {
    if b { "hi" } else { "yo" }
}
fn main() { println(to_string(pick(true))) }
'
want_reject_e0110 any6_s_ret_bool '
fn pick(b: bool) -> any { return b }
fn main() { println(to_string(pick(true))) }
'
want_jit_output any6_s_ret_i64 '3' '
fn pick() -> any { return 3 }
fn main() { println(to_string(pick())) }
'
want_reject_any any6_s_let_mut_str '
fn main() {
    let mut m: any = "s"
    println(to_string(m))
}
'
want_reject_e0110 any6_s_assign_str '
fn main() {
    let mut m: any = 1
    m = "s"
    println(to_string(m))
}
'
want_jit_output any6_s_assign_i64 '2' '
fn main() {
    let mut m: any = 1
    m = 2
    println(to_string(m))
}
'
want_reject_e0110 any6_s_field_str '
struct H { v: any }
fn main() {
    let h = H { v: "s" }
}
'
want_reject_e0110 any6_s_field_assign_str '
struct H { v: any }
fn main() {
    let mut h = H { v: 1 }
    h.v = "s"
}
'
want_jit_output any6_s_field_i64 '4' '
struct H { v: any }
fn main() {
    let h = H { v: 4 }
    println(to_string(h.v))
}
'
want_reject_e0110 any6_s_variant_str '
enum E { A(any) }
fn main() { let e = E.A("s") }
'
want_reject_e0110 any6_s_variant_static_str '
enum E { A(any) }
fn main() { let e = E::A("s") }
'
want_reject_e0110 any6_s_variant_bare_str '
enum E { A(any) }
fn main() { let e = A("s") }
'
want_pass any6_s_variant_i64 '
enum E { A(any) }
fn main() { let e = E.A(3) }
'
want_reject_e0110 any6_s_let_arr_str '
fn main() {
    let a: [any] = ["hi"]
    println(to_string(a[0]))
}
'
want_pass any6_s_let_arr_f64_legacy '
fn main() {
    let anyf: [any] = [1.5, 2.5]
    let fx: f64 = anyf[1]
    println(to_string(fx))
}
'
want_reject_e0110 any6_s_let_tuple_str '
fn main() {
    let t: (any, i64) = ("hi", 1)
}
'
want_reject_e0110 any6_s_let_map_str '
fn main() {
    let m: map<str, any> = {"k": "hi"}
}
'
want_reject_e0110 any6_s_let_option_str '
use std::option::{Option, Some}
fn main() {
    let o: Option<any> = Some("hi")
}
'
want_reject_e0110 any6_s_let_wrap_str '
struct W<T> { v: T }
fn main() {
    let w: W<any> = W { v: "hi" }
}
'
want_reject_any any6_s_let_fn_ret_any '
fn main() {
    let f: fn() -> any = fn() { "hi" }
    let x: any = f()
}
'
want_reject_any any6_s_fn_param_ret_any '
fn run(f: fn() -> any) { let x: any = f() }
fn main() { run(fn() { "hi" }) }
'
want_reject_any any6_s_fn_param_any '
fn run(f: fn(any)) { f("hi") }
fn pr(a: any) { println(to_string(a)) }
fn main() { run(pr) }
'
want_reject_any any6_s_fn_field_any '
struct H { f: fn(any) }
fn pr(a: any) { println(to_string(a)) }
fn main() {
    let h = H { f: pr }
    h.f("yo")
}
'
want_reject_any any6_s_fn_returned '
fn mk() -> fn(any) {
    return fn(a: any) { println(to_string(a)) }
}
fn main() { mk()("yo") }
'
want_reject_any any6_s_closure_local '
fn main() {
    let f = fn(a: any) { println(to_string(a)) }
    f("yo")
}
'
want_jit_output any6_s_closure_local_i64 '3' '
fn main() {
    let f = fn(a: any) { println(to_string(a)) }
    f(3)
}
'
want_reject_any any6_s_static_param_str '
struct L {}
impl L {
    fn log(v: any) { println(to_string(v)) }
}
fn main() { L::log("hi") }
'
want_reject_e0110 any6_s_static_param_dot_str '
struct L {}
impl L {
    fn log(v: any) { println(to_string(v)) }
}
fn main() { L.log("hi") }
'
want_reject_any any6_s_method_param_str '
struct L {}
impl L {
    fn log(self, v: any) { println(to_string(v)) }
}
fn main() {
    let l = L {}
    l.log("hi")
}
'
want_reject_any any6_s_trait_param_str '
trait Sink { fn put(self, v: any) }
struct S {}
impl Sink for S { fn put(self, v: any) { println(to_string(v)) } }
fn main() {
    let s = S {}
    s.put("hi")
}
'
want_reject_any any6_s_trait_dyn_param_str '
trait Sink { fn put(self, v: any) }
struct S {}
impl Sink for S { fn put(self, v: any) { println(to_string(v)) } }
fn feed(s: dyn Sink) { s.put("hi") }
fn main() { feed(S {}) }
'
want_reject_any any6_s_trait_bound_param_str '
trait Sink { fn put(self, v: any) }
struct S {}
impl Sink for S { fn put(self, v: any) { println(to_string(v)) } }
fn feed<X: Sink>(s: X) { s.put("hi") }
fn main() { feed(S {}) }
'
want_reject_e0110 any6_s_param_nested_arr_str '
fn log_event(args: [any]) { println(to_string(args[0])) }
fn main() { log_event(["hello"]) }
'
want_jit_output any6_s_param_nested_arr_i64 '42' '
fn log_event(args: [any]) { println(to_string(args[0])) }
fn main() { log_event([42]) }
'

# --- a type variable bound to `any` through a container argument (`put(any_array, "hi")`) ---
want_reject_any any6_w_push_stmt '
fn main() {
    let mut a: [any] = [1]
    push(a, "hi")
    println(to_string(a[1]))
}
'
want_reject_e0110 any6_w_push_assign '
fn main() {
    let mut a: [any] = [1]
    a = push(a, "hi")
}
'
want_output any6_w_push_i64 '2' '
fn main() {
    let mut a: [any] = [1]
    a = push(a, 2)
    println(to_string(a[1]))
}
'
want_pass any6_w_push_str_array_any_value '
use std::result::{Result, Ok, unwrap}
fn main() {
    let mut names: [str] = []
    let r: Result<str, str> = Ok("x")
    names = push(names, unwrap(r))
}
'
want_reject_any any6_w_user_generic_put '
fn put<T>(xs: [T], v: T) { println("put") }
fn main() {
    let a: [any] = [1]
    put(a, "hi")
}
'
want_pass any6_w_user_generic_put_i64 '
fn put<T>(xs: [T], v: T) { println("put") }
fn main() {
    let a: [any] = [1]
    put(a, 2)
}
'
want_pass any6_w_user_generic_put_str_arr '
fn put<T>(xs: [T], v: T) { println("put") }
fn main() {
    let a: [str] = ["a"]
    put(a, "hi")
}
'
want_reject_e0110 any6_w_wrap_any_put '
struct W<T> { v: T }
fn put<T>(w: W<T>, x: T) { println("put") }
fn main() {
    let w: W<any> = W { v: 1 }
    put(w, "hi")
}
'
want_reject_e0110 any6_w_generic_chain '
fn put<T>(xs: [T], v: T) { println("put") }
fn outer<U>(a: [any], u: U) { put(a, u) }
fn main() {
    let a: [any] = [1]
    outer(a, "hi")
}
'

# --- a method call on a bounded generic parameter reaches the trait's impl for the instantiation ---
want_reject_any any6_d_bound_generic_impl '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self: W<T>) {
        let mut x: any = self.v
        println(to_string(x))
    }
}
fn go<S: Sink>(s: S) { s.put() }
fn main() { go(W { v: "hi" }) }
'
want_reject_e0110 any6_d_bound_generic_impl_unannotated_self '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}
fn go<S: Sink>(s: S) { s.put() }
fn main() { go(W { v: "hi" }) }
'
want_output any6_d_bound_generic_impl_i64 '5' '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self: W<T>) {
        let mut x: any = self.v
        println(to_string(x))
    }
}
fn go<S: Sink>(s: S) { s.put() }
fn main() { go(W { v: 5 }) }
'
want_reject_any any6_d_bound_two_level '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self: W<T>) {
        let mut x: any = self.v
        println(to_string(x))
    }
}
fn go<S: Sink>(s: S) { s.put() }
fn outer<U>(u: U) { go(W { v: u }) }
fn main() { outer("hi") }
'
want_jit_output any6_d_bound_two_level_i64 '6' '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self: W<T>) {
        let mut x: any = self.v
        println(to_string(x))
    }
}
fn go<S: Sink>(s: S) { s.put() }
fn outer<U>(u: U) { go(W { v: u }) }
fn main() { outer(6) }
'
want_jit_output any6_d_bound_no_sink_impl 'hi' '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self: W<T>) { println(to_string(self.v)) }
}
fn go<S: Sink>(s: S) { s.put() }
fn main() { go(W { v: "hi" }) }
'
want_reject_e0110 any6_d_bound_concrete_impl_sink '
trait Sink { fn put(self) }
struct P { name: str }
impl Sink for P {
    fn put(self) {
        let mut x: any = self.name
        println(to_string(x))
    }
}
fn go<S: Sink>(s: S) { s.put() }
fn main() { go(P { name: "hi" }) }
'

# --- stores the first passes did not see: receivers, array concatenation, compound assignment ---
want_reject_any any6_x_receiver_bound_to_any '
struct W<T> { v: T }
impl<T> W<T> {
    fn set(self: W<T>, x: T) { println("set") }
}
fn main() {
    let w: W<any> = W { v: 1 }
    w.set("hi")
}
'
want_jit_output any6_x_receiver_bound_to_any_i64 'set' '
struct W<T> { v: T }
impl<T> W<T> {
    fn set(self: W<T>, x: T) { println("set") }
}
fn main() {
    let w: W<any> = W { v: 1 }
    w.set(2)
}
'
want_reject_any any6_x_array_concat '
fn main() {
    let mut a: [any] = [1]
    a = a + ["hi"]
}
'
want_pass any6_x_array_concat_i64 '
fn main() {
    let mut a: [any] = [1]
    a = a + [2]
}
'
want_pass any6_x_array_concat_into_str '
fn main() {
    let a: [any] = [1]
    let mut b: [str] = ["x"]
    b = b + ["y"]
}
'
want_reject_e0110 any6_x_array_compound '
fn main() {
    let mut a: [any] = [1]
    a += ["hi"]
}
'
want_reject_e0110 any6_x_generic_concat '
fn f<T>(s: T) {
    let mut a: [any] = [1]
    a = a + [s]
}
fn main() { f("hi") }
'
want_reject_e0110 any6_x_enum_generic_any '
enum Maybe<T> { Has(T), Nope }
fn main() {
    let m: Maybe<any> = Maybe.Has("hi")
}
'
want_reject_e0110 any6_x_destructure_any '
fn main() {
    let (a, b): (any, any) = ("x", 1)
}
'

# --- classification edge cases: aliases, module-qualified bridge calls, name collisions, module-level lets ---
want_pass any6_e_modqual_bridge '
use std::result::{Result, Ok, Err}
use std::result
fn main() {
    let r: Result<str, str> = Err("bad")
    let s: str = result::unwrap_or(r, "default")
    println(s)
}
'
want_reject_e0110 any6_e_alias_any_f64 '
type Anything = any
fn main() {
    let x: Anything = 1.5
}
'
want_reject_e0110 any6_e_alias_any_str '
type Anything = any
fn main() {
    let x: Anything = "hi"
}
'
want_pass any6_e_alias_any_i64 '
type Anything = any
fn main() {
    let x: Anything = 3
}
'
want_reject_e0110 any6_e_user_method_named_like_stdlib '
use std::iter::{map}
struct H {}
impl H {
    fn map(self) { let mut x: any = "s" }
}
fn main() {
    let h = H {}
    h.map()
}
'
want_reject_e0110 any6_e_global_let_any_str '
let G: any = "hi"
fn main() { println("x") }
'
want_pass any6_e_global_let_any_i64 '
let G: any = 4
fn main() { println(to_string(G)) }
'
want_reject_e0110 any6_e_return_tuple '
fn f<T>(s: T) -> (any, i64) { return (s, 1) }
fn main() { let t = f("hi") }
'
want_reject_e0110 any6_e_return_option '
use std::option::{Option, Some}
fn f<T>(s: T) -> Option<any> { return Some(s) }
fn main() { let t = f("hi") }
'
want_reject_e0110 any6_e_nested_closure_generic '
fn f<T>(s: T) {
    let g = fn() {
        let h = fn() { let mut x: any = s }
        h()
    }
    g()
}
fn main() { f("hi") }
'
want_reject_e0110 any6_e_generic_two_sites_second_bad '
fn show<T>(s: T) {
    let mut x: any = s
    println(to_string(x))
}
fn main() {
    show(1)
    show(2)
    show(true)
}
'
want_output any6_e_immutable_str_in_closure 'hi' '
fn main() {
    let x: any = "hi"
    let f = fn() { println(to_string(x)) }
    f()
}
'
want_jit_output any6_e_immutable_str_in_generic_ok 'hi' '
fn show<T>(n: T) {
    let x: any = "hi"
    println(to_string(x))
}
fn main() { show(1) }
'
want_jit_output any6_e_immutable_computed 'abc' '
fn main() {
    let d: any = "a" + "bc"
    println(to_string(d))
}
'
want_jit_output any6_e_immutable_from_call 'hi' '
fn id<T>(x: T) -> T { return x }
fn main() {
    let d: any = id("hi")
    println(to_string(d))
}
'

# --- the shapes an earlier verifier round found covered or uncovered, kept as rows ---
want_reject_e0110 any6_v_option_field '
use std::option::{Option, Some}
struct S { o: Option<any> }
fn main() {
    let s = S { o: Some("hi") }
}
'
want_pass any6_v_option_field_i64 '
use std::option::{Option, Some}
struct S { o: Option<any> }
fn main() {
    let s = S { o: Some(3) }
}
'
want_reject_e0110 any6_v_arr_tail_nongeneric '
fn pick() -> [any] { ["hi"] }
fn main() { println(to_string(pick()[0])) }
'
want_reject_e0110 any6_v_arr_return_nongeneric '
fn pick() -> [any] { return ["hi"] }
fn main() { println(to_string(pick()[0])) }
'
want_reject_e0110 any6_v_lambda_expected_any '
fn main() {
    let f: fn() -> any = fn() { "hi" }
    let x: any = f()
    println(to_string(x))
}
'
want_reject_e0110 any6_v_wrap_field_into_any_param '
struct Wrap<T> { v: T }
fn takes(a: any) { println(to_string(a)) }
fn f<T>(w: Wrap<T>) { takes(w.v) }
fn main() { f(Wrap { v: "hi" }) }
'

# --- LEDGER item 6, round 3 (the verifier's refutation of the first round-3 fix): fn-typed positions ---------
# The first round-3 fix exempted the opaque callable `fn(any) -> any` (the bare `fn`, and any function declared
# with ONE `any` parameter and an `any` result, which has the same type) from every rule: a call through one
# never judged its arguments, a closure typed from one never judged its return, a function value stored into
# one never judged what it returns. A `str`/`f64`/`bool` through `fn app(f: fn(any) -> any) { f("hi") }`, a
# direct `id("hi")` with `fn id(a: any) -> any`, a closure `|x| "s"` handed to a `fn` parameter all printed a
# raw pointer or a bit pattern on both backends with a clean check and a clean build. The same rule now holds
# there as everywhere: `fn(any) -> any` is a function whose parameter and result are `any` slots. What stays
# exempt is only the `any` bridge: a polymorphic builtin's and a stdlib function's own parameters
# (`unwrap_or_else(r, || "d")`). The rows below also pin the flow the rule had never looked at because the SLOT
# held no `any`: a function WITH an `any` parameter reaching a typed fn slot (`for_each(["hi"], pr)` with
# `fn pr(a: any)`: the caller's `str` lands in `pr`'s `any`), and a generic impl reached through `dyn Trait`
# or through a bound, whose impl bodies (and the generic calls they make) are instantiated by the vtable.
# --- calls through a function value or an `any`-typed callee ---
want_reject_any any6_c_param_str '
fn id(a: any) -> any { return a }

fn app(f: fn(any) -> any) {
    let r = f("hi")
    println(to_string(r))
}
fn main() { app(id) }
'
want_jit_output any6_c_param_i64 '42' '
fn id(a: any) -> any { return a }

fn app(f: fn(any) -> any) {
    let r = f(42)
    println(to_string(r))
}
fn main() { app(id) }
'
want_reject_any any6_c_param_f64 '
fn id(a: any) -> any { return a }

fn app(f: fn(any) -> any, x: f64) -> any { return f(x) }
fn main() { println(to_string(app(id, 2.5))) }
'
want_reject_any any6_c_param_bool '
fn id(a: any) -> any { return a }

fn app(f: fn(any) -> any, x: bool) -> any { return f(x) }
fn main() { println(to_string(app(id, true))) }
'
want_reject_any any6_c_param_generic_str '
fn id(a: any) -> any { return a }

fn app<T>(f: fn(any) -> any, x: T) -> any { return f(x) }
fn main() { println(to_string(app(id, "hi"))) }
'
want_jit_output any6_c_param_generic_i64 '7' '
fn id(a: any) -> any { return a }

fn app<T>(f: fn(any) -> any, x: T) -> any { return f(x) }
fn main() { println(to_string(app(id, 7))) }
'
want_reject_anychk any6_c_param_generic_f64 '
fn id(a: any) -> any { return a }

fn app<T>(f: fn(any) -> any, x: T) -> any { return f(x) }
fn main() { println(to_string(app(id, 2.5))) }
'
want_reject_anychk any6_c_param_generic_tail '
fn id(a: any) -> any { return a }

fn app<T>(f: fn(any) -> any, x: T) -> any { f(x) }
fn main() { println(to_string(app(id, "hi"))) }
'
want_reject_any any6_c_bare_param_str '
fn id(a: any) -> any { return a }

fn app(f: fn) {
    let r = f("hi")
    println(to_string(r))
}
fn main() { app(id) }
'
want_jit_output any6_c_bare_param_i64 '5' '
fn id(a: any) -> any { return a }

fn app(f: fn) {
    let r = f(5)
    println(to_string(r))
}
fn main() { app(id) }
'
want_reject_any any6_c_local_closure_str '
fn main() {
    let f = fn(a: any) -> any { a }
    let r = f("hi")
    println(to_string(r))
}
'
want_jit_output any6_c_local_closure_i64 '3' '
fn main() {
    let f = fn(a: any) -> any { a }
    println(to_string(f(3)))
}
'
want_reject_any any6_c_returned_fn_str '
fn mk() -> fn(any) -> any {
    return fn(a: any) -> any { a }
}
fn main() { println(to_string(mk()("hi"))) }
'
want_reject_any any6_c_field_str '
fn id(a: any) -> any { return a }

struct H { f: fn(any) -> any }
fn main() {
    let h = H { f: id }
    println(to_string(h.f("hi")))
}
'
want_jit_output any6_c_field_i64 '9' '
fn id(a: any) -> any { return a }

struct H { f: fn(any) -> any }
fn main() {
    let h = H { f: id }
    println(to_string(h.f(9)))
}
'
want_reject_any any6_c_array_elem_str '
fn id(a: any) -> any { return a }

fn main() {
    let fs = [id]
    println(to_string(fs[0]("hi")))
}
'
want_reject_anychk any6_c_map_value_str '
fn id(a: any) -> any { return a }

fn main() {
    let mut m: map<str, fn(any) -> any> = {}
    m["k"] = id
    println(to_string(m["k"]("hi")))
}
'
want_reject_anychk any6_c_tuple_elem_str '
fn id(a: any) -> any { return a }

fn main() {
    let t = (id, 1)
    println(to_string(t.0("hi")))
}
'
want_reject_anychk any6_c_iife_str '
fn main() {
    let r = (fn(a: any) -> any { a })("hi")
    println(to_string(r))
}
'
want_reject_any any6_c_direct_user_str '
fn id(a: any) -> any { return a }

fn main() { println(to_string(id("hi"))) }
'
want_reject_anychk any6_c_direct_user_f64 '
fn id(a: any) -> any { return a }

fn main() { println(to_string(id(1.5))) }
'
want_reject_anychk any6_c_direct_user_bool '
fn id(a: any) -> any { return a }

fn main() { println(to_string(id(true))) }
'
want_jit_output any6_c_direct_user_i64 '11' '
fn id(a: any) -> any { return a }

fn main() { println(to_string(id(11))) }
'
want_reject_anychk any6_c_generic_struct_field '
fn id(a: any) -> any { return a }

struct Wrap<T> { f: fn(any) -> any, v: T }
fn go<T>(w: Wrap<T>) -> any { return w.f(w.v) }
fn main() { println(to_string(go(Wrap { f: id, v: "hi" }))) }
'
want_reject_any any6_c_generic_impl_method '
fn id(a: any) -> any { return a }

struct Wrap<T> { f: fn(any) -> any, v: T }
impl<T> Wrap<T> {
    fn run(self) -> any { return self.f(self.v) }
}
fn main() {
    let w = Wrap { f: id, v: "hi" }
    println(to_string(w.run()))
}
'
want_jit_output any6_c_generic_impl_method_i64 '6' '
fn id(a: any) -> any { return a }

struct Wrap<T> { f: fn(any) -> any, v: T }
impl<T> Wrap<T> {
    fn run(self) -> any { return self.f(self.v) }
}
fn main() {
    let w = Wrap { f: id, v: 6 }
    println(to_string(w.run()))
}
'
want_reject_anychk any6_c_capture_str '
fn id(a: any) -> any { return a }

fn app(f: fn(any) -> any) {
    let s = "hi"
    let g = fn() -> any { return f(s) }
    println(to_string(g()))
}
fn main() { app(id) }
'
want_reject_any any6_c_any_callee_str '
fn id(a: any) -> any { return a }

fn app(f: any) {
    let r = f("hi")
    println(to_string(r))
}
@capabilities(all)
fn main() { app(id) }
'
want_jit_output any6_c_any_callee_i64 '4' '
fn id(a: any) -> any { return a }

fn app(f: any) {
    let r = f(4)
    println(to_string(r))
}
@capabilities(all)
fn main() { app(id) }
'
want_reject_anychk any6_c_any_returned_callee '
fn id(a: any) -> any { return a }

fn get() -> any { return id }
@capabilities(all)
fn main() { println(to_string(get()("hi"))) }
'
want_reject_anychk any6_c_any_array_callee '
fn id(a: any) -> any { return a }

@capabilities(all)
fn main() {
    let hs: [any] = [id]
    println(to_string(hs[0]("hi")))
}
'
want_reject_anychk any6_c_static_method '
fn id(a: any) -> any { return a }

struct W { n: i64 }
impl W {
    fn run(f: fn(any) -> any, x: str) -> any { return f(x) }
}
fn main() { println(to_string(W::run(id, "hi"))) }
'
want_reject_anychk any6_c_method_self '
fn id(a: any) -> any { return a }

struct W { n: i64 }
impl W {
    fn run(self, f: fn(any) -> any, x: str) -> any { return f(x) }
}
fn main() {
    let w = W { n: 1 }
    println(to_string(w.run(id, "hi")))
}
'
want_reject_any any6_c_trait_method '
fn id(a: any) -> any { return a }

trait Runner { fn go(self, f: fn(any) -> any) -> any }
struct R { n: i64 }
impl Runner for R {
    fn go(self, f: fn(any) -> any) -> any { return f("hi") }
}
fn main() {
    let r = R { n: 1 }
    println(to_string(r.go(id)))
}
'
want_reject_anychk any6_c_chain_generic '
fn id(a: any) -> any { return a }

fn app<T>(f: fn(any) -> any, x: T) -> any { return f(x) }
fn outer<U>(y: U) -> any { return app(id, y) }
fn main() { println(to_string(outer("hi"))) }
'
want_reject_anychk any6_c_option_payload '
fn id(a: any) -> any { return a }

use std::option::{Option, Some, None}
fn run(o: Option<fn(any) -> any>) {
    match o {
        Some(f) => println(to_string(f("hi"))),
        None() => println("none"),
    }
}
fn main() { run(Some(id)) }
'
want_reject_anychk any6_c_two_params_str '
fn pair(a: any, b: any) -> any { return a }
fn app(f: fn(any, any) -> any) { println(to_string(f("hi", 1))) }
fn main() { app(pair) }
'
want_pass any6_c_array_arg_ok '
fn id(a: any) -> any { return a }

fn app(f: fn(any) -> any) {
    let r = f([1, 2, 3])
}
fn main() { app(id) }
'
want_pass any6_c_struct_arg_ok '
fn id(a: any) -> any { return a }

struct P { x: i64 }
fn app(f: fn(any) -> any) {
    let r = f(P { x: 1 })
}
fn main() { app(id) }
'
want_reject_anychk any6_c_global_let '
fn id(a: any) -> any { return a }

let F = id
fn main() { println(to_string(F("hi"))) }
'
want_reject_anychk any6_c_type_alias '
fn id(a: any) -> any { return a }

type Cb = fn(any) -> any
fn app(f: Cb) { println(to_string(f("hi"))) }
fn main() { app(id) }
'
want_reject_anychk any6_c_for_loop_var '
fn id(a: any) -> any { return a }

fn main() {
    let fs = [id, id]
    for f in fs {
        println(to_string(f("hi")))
    }
}
'
want_reject_anychk any6_c_tuple_destructure '
fn id(a: any) -> any { return a }

fn main() {
    let (f, n) = (id, 1)
    println(to_string(f("hi")))
}
'
want_reject_anychk any6_c_generic_fn_field '
fn id(a: any) -> any { return a }

struct B<F> { f: F }
fn main() {
    let b = B { f: id }
    println(to_string(b.f("hi")))
}
'
want_reject_anychk any6_c_struct_method_param '
fn id(a: any) -> any { return a }

struct H { n: i64 }
impl H {
    fn run(self, f: fn(any) -> any) -> any { return f("hi") }
}
fn main() {
    let h = H { n: 1 }
    println(to_string(h.run(id)))
}
'
want_reject_anychk any6_c_nested_fn_ret '
fn mk() -> fn(any) -> fn(any) -> any {
    return fn(a: any) -> fn(any) -> any { return fn(b: any) -> any { b } }
}
fn main() { println(to_string(mk()(1)("hi"))) }
'
# --- what a function value returns into an opaque `fn` slot ---
want_reject_any any6_r_closure_infer_str '
fn app(f: fn) { println(to_string(f(1))) }
fn main() { app(|x| "s") }
'
want_reject_any any6_r_closure_infer_f64 '
fn app(f: fn) { println(to_string(f(1))) }
fn main() { app(|x| 2.5) }
'
want_reject_anychk any6_r_closure_infer_bool '
fn app(f: fn) { println(to_string(f(1))) }
fn main() { app(|x| true) }
'
want_reject_any any6_r_closure_explicit_any '
fn app(f: fn(any) -> any) { println(to_string(f(1))) }
fn main() { app(fn(a: any) -> any { "hi" }) }
'
want_reject_anychk any6_r_closure_typed_str '
fn app(f: fn) { println(to_string(f(1))) }
fn main() { app(fn(a: i64) -> str { "hi" }) }
'
want_reject_any any6_r_named_fn_str '
fn s(a: i64) -> str { return "hi" }
fn app(f: fn) { println(to_string(f(1))) }
fn main() { app(s) }
'
want_reject_anychk any6_r_zero_param_closure_str '
fn app(f: fn) { println(to_string(f(1))) }
fn main() { app(|| "s") }
'
want_reject_any any6_r_return_closure '
fn mk() -> fn { return |x| "s" }
fn main() { println(to_string(mk()(1))) }
'
want_reject_anychk any6_r_tail_closure '
fn mk() -> fn { |x| "s" }
fn main() { println(to_string(mk()(1))) }
'
want_reject_any any6_r_let_opaque '
fn main() {
    let f: fn = |x| "s"
    println(to_string(f(1)))
}
'
want_reject_anychk any6_r_let_opaque_named '
fn s(a: i64) -> str { return "hi" }
fn main() {
    let f: fn = s
    println(to_string(f(1)))
}
'
want_reject_anychk any6_r_field '
struct H { f: fn }
fn main() {
    let h = H { f: |x| "s" }
    println(to_string(h.f(1)))
}
'
want_reject_anychk any6_r_array '
fn main() {
    let fs: [fn] = [|x| "a", |x| "b"]
    println(to_string(fs[0](1)))
}
'
want_reject_anychk any6_r_assign '
fn main() {
    let mut f: fn = |x| x + 1
    f = |x| "s"
    println(to_string(f(1)))
}
'
want_reject_anychk any6_r_variant '
enum Cmd { Run(fn), Stop }
fn main() {
    let c = Cmd.Run(|x| "s")
}
'
want_reject_anychk any6_r_generic_return '
fn app<T>(g: fn(i64) -> T) {
    let f: fn = g
    println(to_string(f(1)))
}
fn main() { app(fn(a: i64) -> str { "hi" }) }
'
want_jit_output any6_r_i64_ok '42' '
fn app(f: fn) { println(to_string(f(1))) }
fn main() { app(|x| x + 41) }
'
want_jit_output any6_r_void_ok '7' '
fn app2(f: fn) { f(7) }
fn main() { app2(|x| println(to_string(x))) }
'
want_jit_output any6_r_ret_closure_i64_ok '2' '
fn mk() -> fn { return |x| x + 1 }
fn main() { println(to_string(mk()(1))) }
'
want_pass any6_r_array_ret_ok '
fn app(f: fn) { let r = f(1) }
fn main() { app(|x| [x, x]) }
'
want_reject_anychk any6_r_nested_fn_ret_closure '
fn mk() -> fn(any) -> fn(any) -> any {
    return fn(a: any) -> fn(any) -> any { return fn(b: any) -> any { "s" } }
}
fn main() { println(to_string(mk()(1)(2))) }
'
# --- a function with an `any` parameter reaching a typed fn slot ---
want_reject_any any6_x_for_each '
use std::iter::{for_each}
fn pr(a: any) { println(to_string(a)) }
fn main() { for_each(["hi", "yo"], pr) }
'
want_reject_any any6_x_typed_param '
fn pr(a: any) { println(to_string(a)) }
fn run(f: fn(str)) { f("hi") }
fn main() { run(pr) }
'
want_reject_anychk any6_x_typed_param_f64 '
fn pr(a: any) { println(to_string(a)) }
fn run(f: fn(f64)) { f(2.5) }
fn main() { run(pr) }
'
want_jit_output any6_x_typed_param_i64_ok '5' '
fn pr(a: any) { println(to_string(a)) }
fn run(f: fn(i64)) { f(5) }
fn main() { run(pr) }
'
want_reject_anychk any6_x_let_typed '
fn pr(a: any) { println(to_string(a)) }
fn main() {
    let f: fn(str) = pr
    f("hi")
}
'
want_reject_anychk any6_x_opaque_into_typed_let '
fn conv(f: fn) -> fn(str) -> str {
    let g: fn(str) -> str = f
    return g
}
fn main() { println("ok") }
'
want_reject_any any6_x_opaque_id_map '
use std::iter::{map}
fn id(a: any) -> any { return a }
fn main() {
    let ys = map(["a", "b"], id)
    println(to_string(len(ys)))
}
'
want_reject_any any6_x_generic_hof '
fn apply<T>(f: fn(T), x: T) { f(x) }
fn pr(a: any) { println(to_string(a)) }
fn main() { apply(pr, "hi") }
'
want_jit_output any6_x_generic_hof_i64_ok '3' '
fn apply<T>(f: fn(T), x: T) { f(x) }
fn pr(a: any) { println(to_string(a)) }
fn main() { apply(pr, 3) }
'
want_reject_anychk any6_x_closure_anyparam '
fn run(f: fn(str)) { f("hi") }
fn main() { run(fn(a: any) { println(to_string(a)) }) }
'
want_reject_anychk any6_x_return_typed_slot '
fn pr(a: any) { println(to_string(a)) }
fn mk() -> fn(str) { return pr }
fn main() { mk()("hi") }
'
want_reject_anychk any6_x_field_typed_slot '
fn pr(a: any) { println(to_string(a)) }
struct H { f: fn(str) }
fn main() {
    let h = H { f: pr }
    h.f("hi")
}
'
want_reject_anychk any6_x_generic_return '
fn pr(a: any) { println(to_string(a)) }
fn mk<T>() -> fn(T) { return pr }
fn main() { mk()("hi") }
'
# --- a generic impl reached through `dyn Trait` or a bound, with nested generic calls ---
want_reject_any any6_d_arg_str '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}

fn go(s: dyn Sink) { s.put() }
fn main() { go(W { v: "hi" }) }
'
want_reject_any any6_d_arg_f64 '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}

fn go(s: dyn Sink) { s.put() }
fn main() { go(W { v: 2.5 }) }
'
want_reject_anychk any6_d_arg_bool '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}

fn go(s: dyn Sink) { s.put() }
fn main() { go(W { v: true }) }
'
want_jit_output any6_d_arg_i64_ok '5' '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}

fn go(s: dyn Sink) { s.put() }
fn main() { go(W { v: 5 }) }
'
want_reject_any any6_d_let '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}

fn main() {
    let s: dyn Sink = W { v: "hi" }
    s.put()
}
'
want_reject_any any6_d_return '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}

fn mk() -> dyn Sink { return W { v: "hi" } }
fn main() { mk().put() }
'
want_reject_anychk any6_d_return_tail '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}

fn mk() -> dyn Sink { W { v: "hi" } }
fn main() { mk().put() }
'
want_reject_anychk any6_d_field '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}

struct H { s: dyn Sink }
fn main() {
    let h = H { s: W { v: "hi" } }
    h.s.put()
}
'
want_reject_any any6_d_generic_wrapper '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}

fn wrap<T>(x: T) -> dyn Sink { return W { v: x } }
fn main() { wrap("hi").put() }
'
want_jit_output any6_d_generic_wrapper_i64_ok '3' '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}

fn wrap<T>(x: T) -> dyn Sink { return W { v: x } }
fn main() { wrap(3).put() }
'
want_reject_anychk any6_d_generic_arg_chain '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) {
        let mut x: any = self.v
        println(to_string(x))
    }
}

fn go(s: dyn Sink) { s.put() }
fn outer<T>(x: T) { go(W { v: x }) }
fn main() { outer("hi") }
'
want_reject_any any6_d_nested_impl_chain '
trait Sink { fn put(self) }
struct W<T> { v: T }
fn show<U>(u: U) {
    let mut x: any = u
    println(to_string(x))
}
impl<T> Sink for W<T> {
    fn put(self) { show(self.v) }
}
fn go(s: dyn Sink) { s.put() }
fn main() { go(W { v: "hi" }) }
'
want_jit_output any6_d_plain_impl_str_ok 'hi' '
trait Sink { fn put(self) }
struct W<T> { v: T }
impl<T> Sink for W<T> {
    fn put(self) { println(self.v) }
}
fn go(s: dyn Sink) { s.put() }
fn main() { go(W { v: "hi" }) }
'
want_jit_output any6_d_non_generic_ok '3' '
trait Sink { fn put(self) }
struct S { n: i64 }
impl Sink for S {
    fn put(self) { println(to_string(self.n)) }
}
fn go(s: dyn Sink) { s.put() }
fn main() { go(S { n: 3 }) }
'
want_reject_any any6_d_bound_nested_chain '
trait Sink { fn put(self) }
struct W<T> { v: T }
fn show<U>(u: U) {
    let mut x: any = u
    println(to_string(x))
}
impl<T> Sink for W<T> {
    fn put(self) { show(self.v) }
}
fn go<S: Sink>(s: S) { s.put() }
fn main() { go(W { v: "hi" }) }
'
want_jit_output any6_d_bound_nested_i64_ok '4' '
trait Sink { fn put(self) }
struct W<T> { v: T }
fn show<U>(u: U) {
    let mut x: any = u
    println(to_string(x))
}
impl<T> Sink for W<T> {
    fn put(self) { show(self.v) }
}
fn go<S: Sink>(s: S) { s.put() }
fn main() { go(W { v: 4 }) }
'
want_reject_anychk any6_d_nested_two_levels '
trait Sink { fn put(self) }
struct W<T> { v: T }
fn deep<V>(v: V) {
    let mut x: any = v
    println(to_string(x))
}
fn mid<U>(u: U) { deep(u) }
impl<T> Sink for W<T> {
    fn put(self) { mid(self.v) }
}
fn go(s: dyn Sink) { s.put() }
fn main() { go(W { v: "hi" }) }
'
want_reject_anychk any6_d_nested_wrapped_arr '
trait Sink { fn put(self) }
struct W<T> { v: T }
fn deep<V>(v: [V]) {
    let mut x: any = v[0]
    println(to_string(x))
}
impl<T> Sink for W<T> {
    fn put(self) { deep([self.v]) }
}
fn go(s: dyn Sink) { s.put() }
fn main() { go(W { v: "hi" }) }
'
# --- the stdlib bridge stays ---
want_pass any6_b_result_map_accept '
use std::result::{Result, Ok, Err, map}
fn main() {
    let ok: Result<str, str> = Ok("a")
    let r2 = map(ok, |v| v + "!")
}
'
# --- typed callbacks, the way to write these ---
want_output any6_t_typed_cb_str 'hi' '
fn app(f: fn(str) -> str) { println(f("hi")) }
fn main() { app(fn(a: str) -> str { a }) }
'
want_output any6_t_typed_cb_f64 '2.5' '
fn app(f: fn(f64) -> f64) { println(to_string(f(2.5))) }
fn main() { app(fn(a: f64) -> f64 { a }) }
'
want_output any6_t_typed_cb_bool 'true' '
fn app(f: fn(bool) -> bool) { println(to_string(f(true))) }
fn main() { app(fn(a: bool) -> bool { a }) }
'
want_output any6_t_generic_hof_str 'hi' '
fn app<T>(f: fn(T) -> T, x: T) -> T { return f(x) }
fn main() { println(app(fn(a: str) -> str { a }, "hi")) }
'
want_output any6_t_generic_hof_f64 '2.5' '
fn app<T>(f: fn(T) -> T, x: T) -> T { return f(x) }
fn main() { println(to_string(app(fn(a: f64) -> f64 { a }, 2.5))) }
'
want_output any6_t_generic_ret_t 's' '
fn call<T>(f: fn() -> T) -> T { return f() }
fn main() { println(call(|| "s")) }
'

# --- a cast to `any` is a store into an `any` slot (the sentinel destination left the cast set unchecked) ---
want_reject_any any6_u_cast_str '
fn main() {
    let x = "hi" as any
    println(to_string(x))
}
'
want_reject_anychk any6_u_cast_str_alias '
type Any2 = any
fn main() {
    let x = "hi" as Any2
    println(to_string(x))
}
'
want_reject_any any6_u_cast_generic_str '
fn f<T>(x: T) -> any { return x as any }
fn main() { println(to_string(f("hi"))) }
'
want_jit_output any6_u_cast_generic_i64 '7' '
fn f<T>(x: T) -> any { return x as any }
fn main() { println(to_string(f(7))) }
'
want_jit_output any6_u_cast_f64_converts '2' '
fn main() {
    let x = 2.5 as any
    println(to_string(x))
}
'
# v1.4 G4 round 4: `len` of an `any` is E0110 -- with no tag, a real array in `any`
# and an integer laundered through it are the same bits, and the integer was read
# as an array header (rc 139).
want_reject_any any6_u_cast_array_handle '
fn main() {
    let x = [1, 2] as any
    println(to_string(len(x)))
}
'
# --- a long chain of generic callers is judged to the end (the cap used to be 16 and silently accepted the rest) ---
want_reject_anychk any6_z_chain_24_str '
fn g0<T>(x: T) {
    let mut y: any = x
    println(to_string(y))
}
fn g1<T>(x: T) { g0(x) }
fn g2<T>(x: T) { g1(x) }
fn g3<T>(x: T) { g2(x) }
fn g4<T>(x: T) { g3(x) }
fn g5<T>(x: T) { g4(x) }
fn g6<T>(x: T) { g5(x) }
fn g7<T>(x: T) { g6(x) }
fn g8<T>(x: T) { g7(x) }
fn g9<T>(x: T) { g8(x) }
fn g10<T>(x: T) { g9(x) }
fn g11<T>(x: T) { g10(x) }
fn g12<T>(x: T) { g11(x) }
fn g13<T>(x: T) { g12(x) }
fn g14<T>(x: T) { g13(x) }
fn g15<T>(x: T) { g14(x) }
fn g16<T>(x: T) { g15(x) }
fn g17<T>(x: T) { g16(x) }
fn g18<T>(x: T) { g17(x) }
fn g19<T>(x: T) { g18(x) }
fn g20<T>(x: T) { g19(x) }
fn g21<T>(x: T) { g20(x) }
fn g22<T>(x: T) { g21(x) }
fn g23<T>(x: T) { g22(x) }
fn main() { g23("hi") }
'
want_jit_output any6_z_chain_24_i64 '5' '
fn g0<T>(x: T) {
    let mut y: any = x
    println(to_string(y))
}
fn g1<T>(x: T) { g0(x) }
fn g2<T>(x: T) { g1(x) }
fn g3<T>(x: T) { g2(x) }
fn g4<T>(x: T) { g3(x) }
fn g5<T>(x: T) { g4(x) }
fn g6<T>(x: T) { g5(x) }
fn g7<T>(x: T) { g6(x) }
fn g8<T>(x: T) { g7(x) }
fn g9<T>(x: T) { g8(x) }
fn g10<T>(x: T) { g9(x) }
fn g11<T>(x: T) { g10(x) }
fn g12<T>(x: T) { g11(x) }
fn g13<T>(x: T) { g12(x) }
fn g14<T>(x: T) { g13(x) }
fn g15<T>(x: T) { g14(x) }
fn g16<T>(x: T) { g15(x) }
fn g17<T>(x: T) { g16(x) }
fn g18<T>(x: T) { g17(x) }
fn g19<T>(x: T) { g18(x) }
fn g20<T>(x: T) { g19(x) }
fn g21<T>(x: T) { g20(x) }
fn g22<T>(x: T) { g21(x) }
fn g23<T>(x: T) { g22(x) }
fn main() { g23(5) }
'
want_reject_anychk any6_z_chain_70_unjudgeable '
fn g0<T>(x: T) {
    let mut y: any = x
    println(to_string(y))
}
fn g1<T>(x: T) { g0(x) }
fn g2<T>(x: T) { g1(x) }
fn g3<T>(x: T) { g2(x) }
fn g4<T>(x: T) { g3(x) }
fn g5<T>(x: T) { g4(x) }
fn g6<T>(x: T) { g5(x) }
fn g7<T>(x: T) { g6(x) }
fn g8<T>(x: T) { g7(x) }
fn g9<T>(x: T) { g8(x) }
fn g10<T>(x: T) { g9(x) }
fn g11<T>(x: T) { g10(x) }
fn g12<T>(x: T) { g11(x) }
fn g13<T>(x: T) { g12(x) }
fn g14<T>(x: T) { g13(x) }
fn g15<T>(x: T) { g14(x) }
fn g16<T>(x: T) { g15(x) }
fn g17<T>(x: T) { g16(x) }
fn g18<T>(x: T) { g17(x) }
fn g19<T>(x: T) { g18(x) }
fn g20<T>(x: T) { g19(x) }
fn g21<T>(x: T) { g20(x) }
fn g22<T>(x: T) { g21(x) }
fn g23<T>(x: T) { g22(x) }
fn g24<T>(x: T) { g23(x) }
fn g25<T>(x: T) { g24(x) }
fn g26<T>(x: T) { g25(x) }
fn g27<T>(x: T) { g26(x) }
fn g28<T>(x: T) { g27(x) }
fn g29<T>(x: T) { g28(x) }
fn g30<T>(x: T) { g29(x) }
fn g31<T>(x: T) { g30(x) }
fn g32<T>(x: T) { g31(x) }
fn g33<T>(x: T) { g32(x) }
fn g34<T>(x: T) { g33(x) }
fn g35<T>(x: T) { g34(x) }
fn g36<T>(x: T) { g35(x) }
fn g37<T>(x: T) { g36(x) }
fn g38<T>(x: T) { g37(x) }
fn g39<T>(x: T) { g38(x) }
fn g40<T>(x: T) { g39(x) }
fn g41<T>(x: T) { g40(x) }
fn g42<T>(x: T) { g41(x) }
fn g43<T>(x: T) { g42(x) }
fn g44<T>(x: T) { g43(x) }
fn g45<T>(x: T) { g44(x) }
fn g46<T>(x: T) { g45(x) }
fn g47<T>(x: T) { g46(x) }
fn g48<T>(x: T) { g47(x) }
fn g49<T>(x: T) { g48(x) }
fn g50<T>(x: T) { g49(x) }
fn g51<T>(x: T) { g50(x) }
fn g52<T>(x: T) { g51(x) }
fn g53<T>(x: T) { g52(x) }
fn g54<T>(x: T) { g53(x) }
fn g55<T>(x: T) { g54(x) }
fn g56<T>(x: T) { g55(x) }
fn g57<T>(x: T) { g56(x) }
fn g58<T>(x: T) { g57(x) }
fn g59<T>(x: T) { g58(x) }
fn g60<T>(x: T) { g59(x) }
fn g61<T>(x: T) { g60(x) }
fn g62<T>(x: T) { g61(x) }
fn g63<T>(x: T) { g62(x) }
fn g64<T>(x: T) { g63(x) }
fn g65<T>(x: T) { g64(x) }
fn g66<T>(x: T) { g65(x) }
fn g67<T>(x: T) { g66(x) }
fn g68<T>(x: T) { g67(x) }
fn g69<T>(x: T) { g68(x) }
fn main() { g69("hi") }
'
want_reject_anychk any6_z_dyn_chain_20_str '
trait Sink { fn put(self) }
struct W<T> { v: T }
fn g0<T>(x: T) {
    let mut y: any = x
    println(to_string(y))
}
fn g1<T>(x: T) {
    if false {
        g0(x)
        g0(x)
        g0(x)
        g0(x)
        g0(x)
    }
}
fn g2<T>(x: T) {
    if false {
        g1(x)
        g1(x)
        g1(x)
        g1(x)
        g1(x)
    }
}
fn g3<T>(x: T) {
    if false {
        g2(x)
        g2(x)
        g2(x)
        g2(x)
        g2(x)
    }
}
fn g4<T>(x: T) {
    if false {
        g3(x)
        g3(x)
        g3(x)
        g3(x)
        g3(x)
    }
}
fn g5<T>(x: T) {
    if false {
        g4(x)
        g4(x)
        g4(x)
        g4(x)
        g4(x)
    }
}
fn g6<T>(x: T) {
    if false {
        g5(x)
        g5(x)
        g5(x)
        g5(x)
        g5(x)
    }
}
fn g7<T>(x: T) {
    if false {
        g6(x)
        g6(x)
        g6(x)
        g6(x)
        g6(x)
    }
}
fn g8<T>(x: T) {
    if false {
        g7(x)
        g7(x)
        g7(x)
        g7(x)
        g7(x)
    }
}
fn g9<T>(x: T) {
    if false {
        g8(x)
        g8(x)
        g8(x)
        g8(x)
        g8(x)
    }
}
fn g10<T>(x: T) {
    if false {
        g9(x)
        g9(x)
        g9(x)
        g9(x)
        g9(x)
    }
}
fn g11<T>(x: T) {
    if false {
        g10(x)
        g10(x)
        g10(x)
        g10(x)
        g10(x)
    }
}
fn g12<T>(x: T) {
    if false {
        g11(x)
        g11(x)
        g11(x)
        g11(x)
        g11(x)
    }
}
fn g13<T>(x: T) {
    if false {
        g12(x)
        g12(x)
        g12(x)
        g12(x)
        g12(x)
    }
}
fn g14<T>(x: T) {
    if false {
        g13(x)
        g13(x)
        g13(x)
        g13(x)
        g13(x)
    }
}
fn g15<T>(x: T) {
    if false {
        g14(x)
        g14(x)
        g14(x)
        g14(x)
        g14(x)
    }
}
fn g16<T>(x: T) {
    if false {
        g15(x)
        g15(x)
        g15(x)
        g15(x)
        g15(x)
    }
}
fn g17<T>(x: T) {
    if false {
        g16(x)
        g16(x)
        g16(x)
        g16(x)
        g16(x)
    }
}
fn g18<T>(x: T) {
    if false {
        g17(x)
        g17(x)
        g17(x)
        g17(x)
        g17(x)
    }
}
fn g19<T>(x: T) {
    if false {
        g18(x)
        g18(x)
        g18(x)
        g18(x)
        g18(x)
    }
}
impl<T> Sink for W<T> {
    fn put(self) { g19(self.v) }
}
fn go(s: dyn Sink) { s.put() }
fn main() { go(W { v: "hi" }) }
'
want_pass any6_z_dyn_chain_20_i64 '
trait Sink { fn put(self) }
struct W<T> { v: T }
fn g0<T>(x: T) {
    let mut y: any = x
    println(to_string(y))
}
fn g1<T>(x: T) {
    if false {
        g0(x)
        g0(x)
        g0(x)
        g0(x)
        g0(x)
    }
}
fn g2<T>(x: T) {
    if false {
        g1(x)
        g1(x)
        g1(x)
        g1(x)
        g1(x)
    }
}
fn g3<T>(x: T) {
    if false {
        g2(x)
        g2(x)
        g2(x)
        g2(x)
        g2(x)
    }
}
fn g4<T>(x: T) {
    if false {
        g3(x)
        g3(x)
        g3(x)
        g3(x)
        g3(x)
    }
}
fn g5<T>(x: T) {
    if false {
        g4(x)
        g4(x)
        g4(x)
        g4(x)
        g4(x)
    }
}
fn g6<T>(x: T) {
    if false {
        g5(x)
        g5(x)
        g5(x)
        g5(x)
        g5(x)
    }
}
fn g7<T>(x: T) {
    if false {
        g6(x)
        g6(x)
        g6(x)
        g6(x)
        g6(x)
    }
}
fn g8<T>(x: T) {
    if false {
        g7(x)
        g7(x)
        g7(x)
        g7(x)
        g7(x)
    }
}
fn g9<T>(x: T) {
    if false {
        g8(x)
        g8(x)
        g8(x)
        g8(x)
        g8(x)
    }
}
fn g10<T>(x: T) {
    if false {
        g9(x)
        g9(x)
        g9(x)
        g9(x)
        g9(x)
    }
}
fn g11<T>(x: T) {
    if false {
        g10(x)
        g10(x)
        g10(x)
        g10(x)
        g10(x)
    }
}
fn g12<T>(x: T) {
    if false {
        g11(x)
        g11(x)
        g11(x)
        g11(x)
        g11(x)
    }
}
fn g13<T>(x: T) {
    if false {
        g12(x)
        g12(x)
        g12(x)
        g12(x)
        g12(x)
    }
}
fn g14<T>(x: T) {
    if false {
        g13(x)
        g13(x)
        g13(x)
        g13(x)
        g13(x)
    }
}
fn g15<T>(x: T) {
    if false {
        g14(x)
        g14(x)
        g14(x)
        g14(x)
        g14(x)
    }
}
fn g16<T>(x: T) {
    if false {
        g15(x)
        g15(x)
        g15(x)
        g15(x)
        g15(x)
    }
}
fn g17<T>(x: T) {
    if false {
        g16(x)
        g16(x)
        g16(x)
        g16(x)
        g16(x)
    }
}
fn g18<T>(x: T) {
    if false {
        g17(x)
        g17(x)
        g17(x)
        g17(x)
        g17(x)
    }
}
fn g19<T>(x: T) {
    if false {
        g18(x)
        g18(x)
        g18(x)
        g18(x)
        g18(x)
    }
}
impl<T> Sink for W<T> {
    fn put(self) { g19(self.v) }
}
fn go(s: dyn Sink) { s.put() }
fn main() { go(W { v: 5 }) }
'

# --- controls and the working shapes the oracle pins ---
want_output any6_k_row6 'hi' '
fn main() {
    let x: any = "hi"
    println(to_string(x))
}
'
want_jit_output any6_k_row6_ctl 'hi' '
fn main() {
    let x: str = "hi"
    println(to_string(x))
}
'
want_pass any6_k_diag_gate '
fn main() {
    let a: any = 42
    let b: any = "hello"
    println(to_string(a))
}
'
want_reject_any any6_k_imm_then_param '
fn takes(a: any) { println(to_string(a)) }
fn main() {
    let x: any = "hi"
    takes(x)
}
'
want_reject_e0110 any6_k_imm_then_ret '
fn pick() -> any {
    let x: any = "hi"
    return x
}
fn main() { println(to_string(pick())) }
'
want_output any6_k_imm_concat 'hi!' '
fn main() {
    let x: any = "hi"
    println(x + "!")
}
'
want_reject_e0110 any6_k_imm_f64 '
fn main() {
    let x: any = 1.5
}
'
want_reject_e0110 any6_k_imm_bool '
fn main() {
    let x: any = true
}
'
want_pass any6_k_poly_builtins '
fn main() {
    println(to_string(true))
    println(to_string(1.5))
    println(to_string("s"))
    println(len("abc"))
}
'
# v1.4 A7: contains on an `any` is rejected (no runtime tag).
want_reject_e0100 any6_k_contains_any_str '
fn has(a: any, v: str) -> bool { return contains(a, v) }
fn main() { if not has("axb", "x") { exit(1) } }
'
# v1.4 A7: contains on an `any` is rejected (no runtime tag).
want_reject_e0100 any6_k_contains_any_arr '
fn has(a: any, v: str) -> bool { return contains(a, v) }
fn main() {
    let a = ["x", "y"]
    if not (has(a, "y") and not has(a, "z") and has("axb", "x")) { exit(1) }
}
'
want_reject_e0110 any6_k_contains_plus_other_use '
fn has(a: any, v: str) -> bool {
    println(to_string(a))
    return contains(a, v)
}
fn main() { if not has("axb", "x") { exit(1) } }
'
want_pass any6_k_result_ok_str '
use std::result::{Result, Ok, Err}
fn f() -> Result<str, str> { return Ok("hi") }
fn main() {
    match f() {
        Ok(v) => println(v),
        Err(e) => println(e),
    }
}
'
want_pass any6_k_result_unwrap_or_str '
use std::result::{Result, Ok, Err, unwrap_or}
fn f() -> Result<str, str> { return Err("bad") }
fn main() {
    let r: Result<str, str> = f()
    let s: str = unwrap_or(r, "default")
    println(s)
}
'
want_pass any6_k_option_some_str '
use std::option::{Option, Some, None}
fn f() -> Option<str> { return Some("hi") }
fn main() {
    match f() {
        Some(v) => println(v),
        None() => println("none"),
    }
}
'
want_pass any6_k_bare_fn_callback_str '
use std::result::{Result, Ok, Err, unwrap_or_else}
fn main() {
    let r: Result<str, str> = Err("bad")
    let s: str = unwrap_or_else(r, || "default")
    println(s)
}
'
want_pass any6_k_bare_fn_param_user '
fn apply(f: fn) { f(1) }
fn main() { apply(fn(x: i64) { println(to_string(x)) }) }
'
# Round 3, third attempt: this row was `want_pass`. `fn mk() -> fn { return |x| "s" }` returns a closure that
# yields a `str` into the opaque `fn(any) -> any` result; called (`mk()(1)`) and printed it showed a raw pointer
# (executed on ae98014c: 140700058537984), so the shape is now E0110 like every other `str` into an `any` slot.
# `any6_k_bare_fn_ret_closure_i64` below is the working form.
want_reject_any any6_k_bare_fn_ret_closure_str '
fn mk() -> fn { return |x| "s" }
fn main() { println("ok") }
'
want_jit_output any6_k_bare_fn_ret_closure_i64 '2' '
fn mk() -> fn { return |x| x + 1 }
fn main() { println(to_string(mk()(1))) }
'
want_pass any6_k_iter_map_str '
use std::iter::{map}
fn main() {
    let xs = ["a", "b"]
    let ys = map(xs, |x| x + "!")
    println(ys[0])
}
'
want_pass any6_k_struct_any_i64 '
struct H { v: any }
fn main() { let h = H { v: 4 } }
'
want_jit_output any6_k_generic_struct_str 'hi' '
struct Box2<T> { v: T }
fn main() {
    let b = Box2 { v: "hi" }
    println(b.v)
}
'
want_output any6_k_generic_fn_str_ret 'hi' '
fn id<T>(x: T) -> T { return x }
fn main() { println(id("hi")) }
'
want_pass any6_k_user_enum_str_payload '
enum E { A(str), B(i64) }
fn main() { let e = E.A("s") }
'

# --- the stdlib bridge and the polymorphic builtins stay untouched ---
want_pass any6_n_stdlib_unwrap_or_user '
use std::result::{Result, Ok, Err, unwrap_or}
fn pick(r: Result<str, str>) -> str { return unwrap_or(r, "fallback") }
fn main() { println(pick(Err("bad"))) }
'
want_pass any6_n_generic_main_only '
fn id<T>(x: T) -> T { return x }
fn main() {
    let a = id(5)
    let b = id("s")
    let c = id(1.5)
    println(to_string(a))
}
'

if [ "$fail" -eq 0 ]; then
  echo "type-soundness: all probes correct (unsound rejected, correct accepted)"
else
  echo "type-soundness: $fail probe(s) FAILED"
  exit 1
fi
