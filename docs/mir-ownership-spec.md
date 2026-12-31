# MIR Ownership Specification (v1.5)

Status: normative for `kryos-mir` from v1.5 Phase 1 on. It is the contract between lowering, the ownership pass, the verifier (`verify_ownership`) and the three native backends. It describes the MIR, not the language: the language rules (values are shared by ARC, parameters are borrows, value copies per CLAUDE.md #23) are unchanged. Sections 3-4 record the conventions the 1.4.1 lowering actually follows, calibrated against the MIR of every compiling `tests/zero_holes` fixture by the verifier in report mode (Phase 1 Task 3, three sweeps: 678 -> 585 -> 76 findings as the table was corrected). Any later correction is made here first, with a ledger ruling. Evidence for backend behaviour lives in `docs/plans/v1.5-phase1-survey.md`.

## 1. Counted values

A MIR local is **counted** when its `MirType` is a heap handle with a reference count or a unique owner:

| MirType | Heap representation | Release |
|---|---|---|
| `Str` | KryosString (rc) | `kryos_string_free` / release_if_ne |
| `Array(T)` | KryosArray (rc at +24) | `kryos_array_free*` (elements released when rc reaches 0) |
| `Map{..}` | MapHeader (rc) | `kryos_map_free*` |
| `Function{..}` | ArcHeader closure env | `kryos_arc_release` |
| `Shared(T)` | ArcHeader + drop thunk | `kryos_arc_release` |
| `DynTrait` | ArcHeader or calloc box | `kryos_dyn_drop` / `kryos_arc_release` |
| `Struct`/`Enum` (with a counted field, or in `OWNED_STRUCTS`/`OWNED_ENUMS`) | calloc box (16-byte header: size class, extra-owner count); LLVM may keep an inline SSA aggregate in a local | `kryos_struct_release_shared` then field drops + `kryos_free` |
| `Tuple` with a counted element | KryosArray (Cranelift) / inline aggregate (LLVM) | element drops |

Every other type (`I*`, `U*`, `F*`, `Bool`, `Char`, `Void`, `Ptr`, `Ref`, all-scalar structs/tuples) is **plain**.

The verifier currently TRACKS `Str`, `Array`, `Map` and `Function` (one representation on every backend). `Struct` / `Enum` / `Tuple` / `DynTrait` / `Shared` values are NOT tracked yet: their container ABI is unified (Tasks 4-5), but their retain / release conventions are not modelled, so the verifier proves nothing about them.

## 2. Values, not locals

Ownership belongs to VALUES. A counted local points at an abstract value, named by the instruction that produced it; several locals may point at one value (`_1 = _3` is an alias and takes no reference). Each value carries:

- its **origin**: `Fresh` (allocated by this function, so every reference to it is accounted for here) or `Foreign` (it lives elsewhere too: a parameter, an element, a field, a payload);
- **owned**: how many references this function holds to it (known count, or unknown);
- **escaped**: it was passed to a call or stored, so something else may hold it;
- **dead**: it is `Fresh`, never escaped, and its last reference was released.

At a CFG join a local that points at different values, or a value whose facts differ, becomes **unknown**. Unknown never produces a finding. A `Drop` of a slot that may be uninitialized is legal: backends zero-initialize every counted slot and a `Drop` of 0 is a no-op, and lowering relies on that (lexical, path-insensitive scope drops). Backends do NOT null a slot after a `Drop` (only an owned `@copy` struct and the exception slot are reset), so a second `Drop` on a path where the first ran is a real double free. The verifier reports it when it is definite; a join of a path that released the value with one that did not becomes unknown, so a double free or a leak that exists on only one path into a join is not reported (`join-disagree`, rule 6, stays reserved).

## 3. Function entry

Parameter conventions differ by function kind (plain function: borrowed; impl method and lambda parameters: some are dropped by the callee; actor handlers, `__spawn_*` wrappers and the actor `__dispatch` loop: owned sinks; struct parameters: owned after the entry share), so every parameter starts `Foreign` with an UNKNOWN count. Making the convention explicit per function kind was planned for Task 6 and is deferred; the verifier checks nothing about parameter counts. Every other local starts uninitialized.

## 4. Effects

The table lives in `kryos-mir/src/own_effects.rs`; this section is its specification.

| MIR | Effect |
|---|---|
| `Assign{d, Use(Local(s))}` | `d` aliases `s`'s value |
| `Assign{d, Use(Constant)}` / `ConstString` | `d` unknown (a string literal is static, never released) |
| `Assign{d, StringConcat / Array / Tuple / Struct / EnumVariant / Map / ArcAlloc / MakeTraitObject / Closure}` | `d` = a new `Fresh` value, owned 1 |
| components of `Array` / `Tuple` / `ArcAlloc` | taken over (the literal holds the component's reference) |
| fields of `Struct`, payloads of `EnumVariant`, keys of `Map` | a `str` / array component is COPIED (Cranelift clones / dups it, the holder keeps and later releases its own reference); any other component is taken over, EXCEPT a struct-typed `Struct` field: the literal takes its own reference to it and the lowering drops the component after the literal (`Outer { inner: _14 }` then `drop(_14)`; pinned by `tests/wasm_ledger/nested_struct.kry`, v1.5 P2 - struct values are outside what the verifier tracks, so this row only records the lowering) |
| values of `Map` | taken over |
| captures of `Closure` | read only (the env snapshots them, CLAUDE.md #11) |
| `Assign{d, BinOp}` | `d` = `Fresh`, owned 1 (`str + str` is a fresh string; other BinOps have plain results) |
| `Assign{d, Index}` | `d` = `Foreign`, owned 1 (the element read gives the reader its own reference) |
| `Assign{d, Field "<digits>"}` (tuple element) | `d` = `Foreign`, owned 0 (an alias of the tuple's reference; lowering retains it explicitly when it keeps it) |
| `Assign{d, Field <name>}` (struct field) | object `Struct`-typed and `d` a `str` / array / map: `d` = `Foreign`, owned 1 (every backend retains the read: Cranelift's field-read retain, LLVM's borrow-to-own retain; the lowering producer table `own::rvalue_own` agrees). Anything else (a closure field, an object of opaque type): `d` unknown (a borrow whose retain-after-store the model does not pair with its store yet). |
| `Assign{d, EnumPayload / Deref}` | `d` unknown (a match may move the payload out; a capture-box read may take over the box's reference) |
| `Assign{d, CallIndirect / VtableCall / Comptime}` | `d` unknown |
| `ArcRetain{p}` / retain calls | +1 on `p`'s value |
| `ArcRelease{p}` / `Drop{l}` / free calls | -1 on the value (rules 1, 2, 6) |
| `DropIfNe{old, new}` / release-if-ne calls | if `old` and `new` are the same value: nothing; if `old` is `Fresh`: -1; if `old` is `Foreign`: count unknown (an overwrite releases the reference the overwritten PLACE held, which is not one of this function's) |
| `StoreField{_, _, v}` / `StoreDeref{_, v}` / `ActorStateStore{v}` | the place takes over `v`'s reference |
| `Send` / `ActorSend` / `Spawn` | read only (the backend snapshots / dups / boxes the payload) |
| `Return(Some(v))` | the caller takes over one reference of `v`'s value |

Runtime and user call classes (by exact callee name):

- **retain** (+1 on argument 0): `kryos_string_retain`, `kryos_string_retain_opt`, `kryos_array_retain`, `kryos_array_retain_opt`, `kryos_map_retain`, `kryos_map_retain_opt`, `kryos_fn_retain`, `kryos_arc_retain`, `kryos_arc_retain_i64`, `kryos_struct_retain`, `STRUCT_SHARE_FN` (`kryos_struct_share`, expanded per backend).
- **release-if-ne** (argument 0 is the old value, argument 1 the new): every `kryos_*_release_if_ne`.
- **free** (-1 on argument 0): `kryos_string_free`, `kryos_array_free*`, `kryos_map_free*`, `kryos_arc_release`, `kryos_arc_release_i64`, `kryos_free`, `kryos_struct_release_shared`, `kryos_enum_box_release`, `kryos_tuple_release`, `kryos_dyn_drop`.
- **producing-owned** (`d` = `Fresh`, owned 1): `kryos_string_clone`, `kryos_array_dup`, `kryos_array_clone`, `kryos_map_clone`, `kryos_map_snapshot`, the `__kryos_vcopy_*` / `__kryos_pcopy_*` deep copies, and every function of the module (a callee returns an owned reference).
- **taking over an argument**: `push` (argument 1; `d` aliases argument 0, the array it grew in place), `kryos_global_set` (argument 1), `kryos_array_set` / `kryos_map_insert` / `kryos_map_insert_str` (argument 2).
- **everything else** reads its arguments; a counted destination is unknown.

Any argument passed to a call is marked escaped.

## 5. Edges

- Normal CFG successors of `Goto`, `Branch`, `Switch`. A `Switch` on `enum_tag(e)` where `e` holds the same known variant on every incoming path (`e = E::variant#k(..)`, e.g. the `Err` a `try` stores before its result switch) follows only that variant's edge: the others are infeasible.
- `Return` ends the function.
- A call to the builtin `panic` / `exit` / `abort` (not a user function of that name) ends the path: the rest of its block and the block's terminator are unreachable, and what the path still holds goes away with the process.
- **Exception edges in MIR.** Inside a `try`, lowering emits `c = call kryos_exception_check()` + `branch c -> [handler, ok]` after a call. Only `kryos_exception_throw` sets the flag, and a function that raised returns 0 (`throw` lowers to `return 0`; the codegen exception exit below returns a zero default), so on the `handler` edge the destination of the ONE call (a user / stdlib `.kry` function, a closure call or `kryos_exception_throw`) since the previous check holds no reference: the verifier forgets its value on that edge. After every call in `kryos_mir::ir::backend_checks_after_call` that no MIR check follows, the backends check the flag themselves and return (section 5, next bullet), so a path that goes on has nothing pending: an earlier call's throw never reaches a later MIR check. Only a call the backends do not check after (a user function named like a builtin they skip, `max`) can leave a throw pending past a later call; then any of them may have raised and the later one still returned a real reference, so nothing is forgotten. A check with no such call since a check that found nothing pending on every path can never fire: its `handler` edge is infeasible. Other natives never raise.
- **Exception edges outside a `try`.** After every call outside a `try` that can leave an exception pending, codegen synthesizes an early return that releases every named non-parameter counted local not in `MirAttributes.non_owned_locals`, the loop holds in `exception_hold_locals`, and the statement temps listed for that call's destination in `exception_call_temps`. These edges are NOT in the MIR and the verifier does not check them (`leak-on-throw` stays reserved for them); `tests/ownership_matrix_gate.sh` and the zero_holes `free-diag` fixtures cover them at run time.
- `throw` lowers to explicit MIR (drops, then `Return`).
- `?` is desugared by the parser into `match` + `return Err(e)`: ordinary MIR.
- `break`/`continue`: ordinary `Goto`s with the loop-body drops lowering emitted before them.

## 6. Verifier rules

`verify_ownership_module(m)` runs a forward dataflow over each function's CFG with the model of section 2 and the effects of section 4, and reports only DEFINITE violations:

1. `use-after-drop` - a read or retain of a dead value.
2. `double-drop` - a release of a dead value.
3. `drop-borrowed` - a release of a value whose known count is 0 (this function holds no reference to it).
4. `leak-on-return` - a `Return` reached while this function holds a known, positive number of references to a value some local still points at (after the returned value's reference is handed to the caller).
5. `leak-on-throw` - reserved (exception edges, section 5).
6. `join-disagree` - reserved: a disagreement at a join becomes unknown today, so it surfaces only through rules 1-4 on later definite paths.

Not tracked: a closure local in `MirAttributes.kept_fn_locals`. Lowering removes the caller's drop of a closure passed to a parameter that escapes (stored, returned, sent to another thread, or handed on to such a parameter), because not every escape route takes a reference of its own: that closure leaks rather than dangles. This is a fail-safe, not a verifier finding: no program is known to reach it since v1.6 (the last known one, a closure passed on through a call through a function value, is the ownership-matrix row `lk_closure_kept_through_fn_param`).

Modes (`KRYOS_VERIFY_OWNERSHIP`): `deny` (THE DEFAULT since v1.5 Task 7: every compile verifies its MIR), `report` (stderr lines `kryos: ownership-verify: <rule> in <fn> bb<N>[<i>] _<l>: <msg>`), compilation fails with `internal compiler error: ownership: ...` in `deny`; `off` skips the verifier and exists only for bisecting a compiler change. The verifier runs on the final MIR (after the release optimizer, before codegen and before the `--emit-mir` return), so every backend sees verified MIR. `tests/verify_ownership_gate.sh` ratchets the report-mode findings of every zero_holes fixture, ownership-matrix program, conformance and smoke test, self-host compiler source and example, debug and release MIR, against `tests/verify_ownership/BASELINE.txt`.

## 7. Target ABI (end of Phase 1)

1. One box for aggregate container elements: a `Struct`/`Enum`/tuple value stored as an array element or a map value is a calloc box with `__kryos_drop_<T>` on every backend. `DropIfNe.via_map` is deleted.
2. No backend-implicit ownership: a retain the backend used to add (Cranelift's store retain on `kryos_array_set`/`kryos_map_insert`, its field- and index-read retains) is either an explicit MIR retain or gone. `DropIfNe.retained_by_store` is deleted. Struct field reads then have one classification in section 4. Status (Task 5): the store retain and `retained_by_store` are gone (a container store takes its owner through STRUCT_SHARE_FN in MIR); the field- and index-read retains stay in the backends because they are the SAME on every backend, and section 4 now classifies them as such.
3. One ownership pass (`kryos_mir::ownership::run`) owns every MIR-level insertion of retains, releases and drops after lowering; the backends do not re-run ownership analysis.
4. The exception-edge release sets of calls outside a `try` stay side tables (section 5); the in-MIR `try` edges are verified.
