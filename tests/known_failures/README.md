# Known failures (Kryos 1.4.0 public preview)

Minimal repros for every defect that is still open in 1.4.0. Each file starts
with the result measured on 2026-12-12 (branch `closeout/zero-holes`, commit
`145b8360`; all re-run at `7adfcf3b` with `KRYOS_FREE_DIAG=1`: same output,
same build failures, no free diagnostic; leak growth counters not re-taken)
on the three backends: JIT (`kryos run`), CL (`kryos build`,
Cranelift AOT) and LL (`kryos build --release`, LLVM AOT), followed by what the
program should do and what it does. The ledger lines quoted in the headers are
in [../../tools/loop/LEDGER.md](../../tools/loop/LEDGER.md).

**None of these is a memory-safety bug or a capability escape.** Every program
here ran with `KRYOS_FREE_DIAG=1` on all three backends with no free
diagnostic. Each was re-run before it was listed; inventory rows that no longer
reproduce are listed at the end and were left out.

These files are deliberately **outside** the `tests/conformance/conf_*.kry`
and `tests/zero_holes/` globs, so those suites stay a real signal rather than
suites with expected-red entries. Run one by hand:

    kryos run tests/known_failures/NAME.kry
    kryos build --release tests/known_failures/NAME.kry -o x && ./x

A leak repro loops; to see the growth compare
`KRYOS_MEMSTATS=1` (strings, arrays) or `KRYOS_ALLOC_STATS=1` (arc and box
blocks) at two loop counts, as `tests/ownership_matrix_gate.sh` does. When one
is fixed, turn it into a `tests/zero_holes/` row or an ownership-matrix row and
delete the file here.

## Silent wrong values (4)

| File | Defect | Backends |
|---|---|---|
| `swv_map_alias.kry` | `let mut m2 = m` then `m2["k"] = v` writes through to `m`: map values are outside the value-copy rule (CLAUDE.md #23) | all |
| `swv_param_into_returned_literal.kry` | a parameter stored into a struct / tuple / enum literal that a NAMED function returns shares the caller's arrays (`fn mk(t) -> W { return W { t: t } }`); copy in the caller | all |
| `swv_closure_struct_reassign.kry` | a closure's whole reassignment of a captured struct (`p = P {..}`) is seen by a value the struct was shared into earlier | CL, JIT |
| `swv_float_key_signed_zero.kry` | map float keys compare by bit pattern: `0.0` and `-0.0` are two keys | all |

## Leaks (17, plus one ownership-matrix row)

| File | What is not released | Backends |
|---|---|---|
| `leak_try_early_exit.kry` | the statement's temporaries on a `?` early return | all |
| `leak_try_temps_on_throw.kry` | `try` body temporaries when the body throws | all |
| `leak_tuple_match_bind.kry` | a tuple bound by `let r = match t { q => q }` | all |
| `leak_nested_pattern_share.kry` | one inner share per match of a nested enum pattern (`Out.W(In.X(s))`) | all |
| `leak_tuple_enum_element.kry` | a local tuple holding an enum or closure element | all |
| `leak_fn_field_struct_copy.kry` | the captures of a closure in a struct `fn` field when the struct is copied into another literal | all |
| `leak_map_struct_entry_double_read.kry` | the first read when one statement reads a map-of-struct entry twice | all |
| `leak_chain_field_store.kry` | the old value of a three-level field store under `m.o.h` after `let hh = m.o.h` | all |
| `leak_map_delete.kry` | the key and value removed by `map_delete` | all |
| `leak_ref_store_str.kry` | the old value of `*r = ..` through a `&mut str` parameter | all |
| `leak_shared_nonstruct_payload.kry` | the payload of a `shared` / `weak` str, array, map or closure (struct payloads are released) | all |
| `leak_fn_value_pass.kry` | one arc block per pass of a named function as a function value | CL, LL (JIT not measured) |
| `leak_closure_enum_payload.kry` | a closure stored in a user enum payload | CL, JIT |
| `leak_enum_tuple_strarr.kry` | an enum payload holding a tuple holding `[str]` (`Some((1, ["b" + s]))`) | CL, JIT |
| `leak_map_entry_field_store.kry` | the old value of a field store through a map entry into a struct / `Option` / tuple field | CL (JIT not measured) |
| `leak_closure_struct_param_llvm.kry` | one arc block per call of a closure that takes a struct parameter | LL |
| `leak_copy_struct_call.kry` | a `@copy` struct with a `str` field passed to a call (one string per call; one more when the callee writes the field) | CL, LL (JIT not measured) |
| `tools/ownership_matrix/extra/oa_tuple_branch_arg.kry` | a tuple branch value read by a call argument (`use_t(if c { tl } else { tl })`); the one known-red row of `tests/ownership_matrix/EXPECTED_RED.txt` | all |

## Valid programs that fail to build, or fail loudly (7)

| File | Defect | Backends |
|---|---|---|
| `loud_bare_range_link.kry` | `range(a, b)` used as a value without `use std::iter::{range}` passes `check` and fails to link | all |
| `loud_impl_bound_self_field_link.kry` | `impl<T: Sh> Sh for Box<T>` calling the bound's method on `self.v` fails to link | all |
| `loud_str_byte_len_link.kry` | the self-host intrinsic `str_byte_len` passes `check`; no backend defines it (link error) | all |
| `loud_self_default_llvm_build.kry` | `let s: Self = self` in a trait default runs on Cranelift, fails to build on LLVM | LL |
| `loud_panic_arm_typing.kry` | a `panic(..)` arm in a value `match` is typed `void` (`E0100`) | all |
| `loud_deep_recursive_eq.kry` | structural `==` / `to_string` of a 1,000,000-deep recursive enum stops at the stack guard (rc 253, fail-closed; fine at 100,000) | all |
| `loud_deny_actor_forward.kry` | inside `deny!(..)`, a function value forwarded through two actor messages to a helper that calls it is charged `all` (`E0507`), even when it needs nothing; fail-closed, the attack twin stays rejected | all |

## Hardening deferred to 1.4.1 (no repro found)

Two review findings with no reachable program, so no file here:

- `std::json` nodes are runtime blocks addressed by pointer, and a freed
  block's address is reused. A stale JSON handle is safe only because MIR
  ownership never releases a JSON value twice (`shared_own.rs`); there is no
  live-set check behind it as there is for the `@opaque` handles (B9). Plan:
  an id table or a live-set check.
- `json.rs` `retain_child` could retain a node whose count already reached
  zero if two threads raced on it. JSON handles cross threads only as
  integers the MIR treats as escaped, so no program reaches it.

Resource limits from the 1.4.0 security audit (no capability bypass; a
program must already hold the capability involved):

- HTTP responses are read to the end with no total size or time cap
  (`kryos-stdlib-native/src/bindings.rs`), so a hostile server can exhaust
  a client's memory.
- `recv` buffers on TCP, TLS and unix sockets are sized from the caller's
  argument with no ceiling.
- `dir_walk` follows symlinks, so a symlink loop never ends.
- A spawned process inherits the whole environment of its parent.

## Language limits that are rules, not bugs

Rejected with a diagnostic on purpose; documented in
[../../docs/19-language-reference.md](../../docs/19-language-reference.md) and
CLAUDE.md: references are frame-local (`let r = if c { &a } else { &b }`, a
closure naming an outer reference, assigning `x` while `&x` is live, a generic
`T` bound to a reference, `&mut` of an element / field / map entry are
`E0110`); the never type `!` only as a named function's whole return type;
range patterns, char-literal patterns and `let [a, b] = ..` are not syntax;
two impl blocks of one generic type do not combine (`E0107`); a trait whose
methods take or return `Self` cannot be used as `dyn` or through a bound that
needs it (`E0100` / `E0110`); `f32` only in scalar locals (`E0110`); `exit`
cannot be a function value (`E0110`). Capability choices of the same kind
(B5, B6, B7) are in [../../docs/THREAT-MODEL.md](../../docs/THREAT-MODEL.md)
section 4.5.

## Re-probed and not reproduced (left out)

`while g[f()] > 0` with `f` reassigning the global `g` (and the same shape in a
`for` over the global): correct output, no free diagnostic on any backend.
A stale buffer handle after `buf_free`: a clean "not a live buffer handle"
panic on every backend. A generic lambda calling `keys`: runs. Fifteen leak
rows of the inventory (tuple of `shared`, `Option` tuple payload of a struct
parameter, element and field self-store, guard pushing a bound array, element
store of a branch, closure mutating a struct's str field, block tail array,
enum rebind by `match`, `f = g` rebind, map rebind, `match Some([..])`, tuple
from a struct pattern, struct sub-pattern, map-entry store whose right side
reassigns the map): flat str / array counters on all three backends, flat arc
and box counters and about 4 MB peak RSS at the full loop count (up to 2,000,000 iterations) on both AOT
backends.
