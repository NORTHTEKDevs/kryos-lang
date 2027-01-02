# Known failures (Kryos 1.5.1)

This directory held a minimal repro for every defect still open in the 1.4.0
public preview. 1.4.1 fixed all of them; the file left here is a
**by-design** behaviour, kept as runnable documentation with the reason it
stays. Each file starts with the result measured on the three backends: JIT
(`kryos run`), CL (`kryos build`, Cranelift AOT) and LL
(`kryos build --release`, LLVM AOT). The ledger lines quoted in the headers are
in [../../tools/loop/LEDGER.md](../../tools/loop/LEDGER.md).

These files are deliberately **outside** the `tests/conformance/conf_*.kry`
and `tests/zero_holes/` globs, so those suites stay a real signal rather than
suites with expected-red entries. Run one by hand:

    kryos run tests/known_failures/NAME.kry
    kryos build --release tests/known_failures/NAME.kry -o x && ./x

When a defect is found, add its repro here; when it is fixed, turn it into a
`tests/zero_holes/` row or an ownership-matrix row
(`tools/ownership_matrix/extra/lk_*.kry`) and delete the file.

## Silent wrong values (0)

None. `swv_map_alias.kry` (1.4.0) was moved out in 1.4.1: a map shared by
`let mut m2 = m` is the documented behaviour
(`docs/19-language-reference.md` 7.2, "A `map` argument is shared the same
way." and "Map values are not covered by the copy rule."), now pinned by
`tests/zero_holes/swv_map_alias_shared.kry`.

## Leaks (0 open)

`v15_kept_closure_leak.kry` (found by the v1.5 ownership sweep: a closure
passed through a function-typed parameter to a function that stores it kept
one reference the caller never released) is fixed in v1.6 P0 B1. A call
through a function value now borrows an argument whose slot type no function
lets escape, in the callee's escape analysis as on the caller's side. It is
now the ownership-matrix row `lk_closure_kept_through_fn_param`.

`leak_tensor_set_slot.kry` (found by the v1.5 ownership verifier: every
`std::tensor` `tensor_set` / `tensor_scale` call leaked the 1-element array
`f64_to_bits` reads its bits through) is fixed in v1.5 Phase 1 Task 5 (a pointer
view borrows a named local) and is now the ownership-matrix row
`lk_tensor_set_slot`.

All 17 leak repros of 1.4.0 are fixed in 1.4.1. Each is an ownership-matrix
row with all three legs green, and `tests/ownership_matrix/EXPECTED_RED.txt`
is empty: `leak_chain_field_store`, `leak_map_delete`, `leak_ref_store_str`,
`leak_shared_nonstruct_payload`, `leak_tuple_match_bind`,
`leak_fn_field_struct_copy`, `leak_map_struct_entry_double_read`,
`leak_fn_value_pass`, `leak_enum_tuple_strarr`, `leak_map_entry_field_store`,
`leak_copy_struct_call`, `leak_try_early_exit`, `leak_try_temps_on_throw`,
`leak_nested_pattern_share`, `leak_tuple_enum_element`,
`leak_closure_enum_payload`, `leak_closure_struct_param_llvm`, plus
`pr(Ok(s))` (a `Result` temporary passed to a call, found in 1.4.1).

## Valid programs that failed to build or failed loudly (1 open)

`v151_try_closure_element_call.kry` (found by the 1.5.1 review probe, older
than 1.5.1): calling a closure read out of an array field (`h.fs[i](50)`) as a
call argument inside `try`, with a `catch` that returns, makes the ownership
verifier refuse the build (`internal compiler error: ownership: 1 unbalanced
MIR path(s)`, leak-on-return, all three backends). Nothing runs wrong: with
`KRYOS_VERIFY_OWNERSHIP=report` the program prints `ok caught`. 1.5.0 reported
two unbalanced paths here; 1.5.1's handler-edge release of indexed field temps
closes one. Workaround: bind the closure first (`let f = h.fs[i]`). Carried to
v1.6.

Fixed in 1.4.1, pinned by `tests/zero_holes/l141_*.kry`:
`loud_bare_range_link` (now `E0110` naming the missing
`use std::iter::{range}`), `loud_impl_bound_self_field_link`,
`loud_str_byte_len_link` (the intrinsic now links and needs `ffi`, `E0505`
without it), `loud_self_default_llvm_build`, `loud_panic_arm_typing`. Also
fixed: an LLVM build failure for `match` on a struct with an array field with
only a `_` arm, an LLVM build failure for a trait method returning a
heap-bearing struct called statically, and the `|| -> dyn T { .. }` return
mismatch, which named the enclosing function instead of the closure
(`tests/diagnostics_gate.sh`).

## By design (2 files here)

| File | Behaviour | Why it stays |
|---|---|---|
| `loud_deep_recursive_eq.kry` | structural `==` / `to_string` of a 1,000,000-deep recursive enum stops at the stack guard (rc 253; fine at 100,000) | fail-closed and documented (`kryos explain E0401`); making it iterative changes no result a program can rely on, only the depth limit |
| `bd_actor_lifetime.kry` | an actor lives, with its thread and state, until `main` returns, even after its last handle is gone (verifier round 63, V63-4) | an actor handle is an uncounted id and a message may still be queued when the handle goes away; reclaiming earlier needs counted handles, a lifetime-semantics change. Documented in `docs/09-concurrency.md` (Actors) and CLAUDE.md gotcha #22 |

`loud_deny_actor_forward.kry` (1.4.0: a function value forwarded through two
same-named actor handlers inside `deny!(..)` was charged `all`) is fixed in
1.4.1: the capability checker charges each actor's handler separately, using
the receiver types the type checker resolved. It is now
`tests/zero_holes/l141_cap_actor_same_name_forward.kry`; its attack twins
(`l141_cap_actor_same_name_{forward,field,reverse}_attack.kry`,
`l141_cap_actor_struct_same_name{,_attack}.kry`) keep a `file_read` value
forwarded through the same names rejected.

## Hardening (1.4.1)

- `dir_walk` no longer follows a symlink or a Windows junction, so a link loop
  ends (`kryos-stdlib-native/tests/hardening_141.rs`).
- HTTP and HTTPS responses are read with a 256 MiB total cap and the request's
  deadline (`read_response_capped`, unit-tested in `bindings.rs`).
- `recv` on TCP, TLS and unix sockets caps its buffer at 16 MiB whatever the
  caller asks for.
- `std::json` `retain_child` takes a reference only while the node's count is
  above zero (`arc_try_retain`, unit-tested in `kryos-rt`), so a node whose
  last reference is gone is never revived. A stale JSON handle was already
  checked against the live node table (1.4.0, commit `e391a1ac`); reusing a
  freed address needs a double release the ownership model does not emit.
- A spawned process still inherits its parent's environment. By design: the
  `process` capability that spawning needs already grants reading the
  environment (`env_get`), so inheritance gives a child nothing its parent
  could not pass anyway, and clearing it would break `PATH` lookup for every
  `exec`.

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
cannot be a function value (`E0110`); `range(a, b)` outside a `for` needs
`use std::iter::{range}` (`E0110`). Capability choices of the same kind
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
