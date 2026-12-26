# MIR Ownership Specification (v1.5)

Status: normative for `kryos-mir` from v1.5 Phase 1 on. Sections 4-5 were written from a read of the 1.4.1 code and are calibrated against real MIR by the verifier in report mode (Phase 1 Task 3); any correction is made here first, with a ledger ruling. It is the contract between lowering, the ownership pass, the verifier (`verify_ownership`) and the three native backends. It describes the MIR, not the language: the language rules (values are shared by ARC, parameters are borrows, value copies per CLAUDE.md #23) are unchanged. Evidence for the current behaviour lives in `docs/plans/v1.5-phase1-survey.md`.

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

Every other type (`I*`, `U*`, `F*`, `Bool`, `Char`, `Void`, `Ptr`, `Ref`, all-scalar structs/tuples) is **plain**: it has no ownership state and the verifier ignores it.

## 2. Slot states

Per counted local, at each program point:

- `Uninit` - never written on this path (the backend slot is zero).
- `Owned` - holds one reference of its own; this function must release it or move it on every path.
- `Borrowed` - aliases a reference another place keeps; this function must not release it.
- `Moved` - its reference was transferred (into a container, a callee that sinks it, a channel, a return value).
- `Dropped` - released by this function.
- `Maybe` - paths disagree (the merge of two different states).

A `Drop` of a slot that may be `Uninit` or already `Dropped` is legal: backends zero-initialize every counted slot and null it after a `Drop`, and lowering relies on that (lexical, path-insensitive scope drops). The verifier therefore rejects only **definite** violations (rule 6).

## 3. Function entry

- Parameters: `Borrowed`, except a `Struct`/`Enum` parameter, which is `Owned` after the entry share the callee takes (CLAUDE.md #22: "a struct param is owned by the callee"), and the `Owned` sink parameters of compiler-generated functions (`__spawn_*` wrappers, actor handlers `actor_handler`, the `__dispatch` loop `actor_dispatch`).
- Every other local: `Uninit`.

## 4. Effects

Every instruction is a list of effects on locals (the table lives in `kryos-mir/src/own_effects.rs`; this section is its specification).

| MIR | Effect |
|---|---|
| `Assign{d, Use(Local(s))}` | `Read(s)`; `d` = `Borrowed` (an alias). A retain that follows (`retain_for_ty`, `STRUCT_SHARE_FN`) makes it `Owned`. |
| `Assign{d, Call{f, args}}` | by call class (below); unclassified: `Read` on each local argument, `d` = `Maybe` (never produces a finding) |
| `Assign{d, ConstString / Array / Map / Tuple / Struct / EnumVariant / Closure / StringConcat / ArcAlloc / MakeTraitObject}` | `d` = `Owned` (a fresh allocation); every local component is `Read`: the backends copy or retain components into the new value (Cranelift clones `str` fields, dups arrays, retains struct fields), so the component keeps its own state and an owned temp component is still released by the statement-end drops; Task 5 makes those copies explicit |
| `Assign{d, Field / Index / EnumPayload / Deref}` | `Read(base)`; `d` = `Borrowed` |
| `Assign{d, BinOp / UnOp / Cast / Const* scalar}` | `Read` operands; `d` plain |
| `ArcRetain{p}` | `Retain(p)`: `Borrowed`/`Owned` -> `Owned` |
| `ArcRelease{p}` | `Release(p)` -> `Dropped` |
| `Drop{l}` | `Free(l)` -> `Dropped` |
| `DropIfNe{old, new}` | `old` -> `Dropped` (released only if it differs from `new`); `Read(new)` |
| `StoreField{obj, _, v}` / `StoreDeref{p, v}` | `Read(obj/p)`; an `Owned` `v` is `Moved` into the place |
| `Send{_, v}` | `Read(v)` (the backend clones/dups the payload; the sender keeps its reference) |
| `ActorSend{args}` / `Spawn{args}` | `Read` each (snapshot / dup / box taken by the backend) |
| `Return(Some(Local(v)))` | an `Owned` `v` is `Moved` to the caller; a `Borrowed` `v` must have been retained or copied first (the lowering's return-retain) |

Runtime call classes (by exact symbol name):

- **retain** (`Retain(arg0)`): `kryos_string_retain`, `kryos_string_retain_opt`, `kryos_array_retain`, `kryos_array_retain_opt`, `kryos_map_retain`, `kryos_map_retain_opt`, `kryos_fn_retain`, `kryos_arc_retain`, `kryos_struct_retain`, `STRUCT_SHARE_FN` (`kryos_struct_share`, expanded per backend).
- **release-if-ne** (`old = arg0`): every `kryos_*_release_if_ne` returned by `release_if_ne_fn`.
- **free** (`Free(arg0)`): `kryos_string_free`, `kryos_array_free*`, `kryos_map_free*`, `kryos_arc_release`, `kryos_free`, `kryos_struct_release_shared`, `kryos_enum_box_release`, `kryos_tuple_release`, `kryos_dyn_drop`.
- **producing-owned** (`d` = `Owned`): every runtime call that returns a fresh heap handle (string builders, `kryos_string_clone`, `kryos_array_dup`, `kryos_map_clone`, `kryos_map_snapshot`, `__kryos_vcopy_*` / `__kryos_pcopy_*` deep copies, and every user function returning a counted type: a callee returns an owned reference).
- **consuming** (`Moved(arg_i)` for an `Owned` argument): `kryos_array_push*`, `kryos_array_set*`, `kryos_map_insert*`; Task 5 fixes which argument indices.
- **borrowing**: every other call reads its arguments (`Read`).

## 5. Edges

- Normal CFG successors of `Goto`, `Branch`, `Switch`.
- `Return` ends the function: no local may remain `Owned` (rule 4) except the returned one.
- **Exception edges.** A Kryos exception is a thread-local flag, not unwinding. After every call outside a `try` that can leave an exception pending, codegen synthesizes an early return that releases: every named non-parameter counted local not in `MirAttributes.non_owned_locals`, the loop holds in `exception_hold_locals`, and the statement temps listed for that call's destination in `exception_call_temps`. The verifier models this as an edge to a synthetic exit with exactly those releases (rule 5). Inside a `try`, the edge goes to the catch block lowering emitted.
- `throw` lowers to explicit MIR (drops, then `Return`).
- `?` is desugared by the parser into `match` + `return Err(e)`: ordinary MIR, no special edge.
- `break`/`continue`: ordinary `Goto`s with the loop-body drops lowering emitted before them.

## 6. Verifier rules

`verify_ownership(f, m) -> Vec<OwnershipIce>` runs a forward dataflow over each function's CFG with the states of section 2 and the effects of section 4. It reports, per rule:

1. `use-after-drop` - a `Read` of a local that is DEFINITELY `Dropped` or `Moved` on every path reaching it.
2. `double-drop` - a `Free`/`Release` of a local that is DEFINITELY `Dropped` (not `Maybe`) and was not rewritten in between.
3. `join-disagree` - a block entered with the local DEFINITELY `Owned` on one predecessor and DEFINITELY `Dropped`/`Moved` on another, and a later definite `Free` or `Return` depends on it.
4. `leak-on-return` - a `Return` reached with a local DEFINITELY `Owned` that is not the returned value.
5. `leak-on-throw` - an exception edge reached with a local DEFINITELY `Owned` that the edge's release set (section 5) does not cover.
6. `drop-borrowed` - a `Free`/`Release` of a local that is DEFINITELY `Borrowed` and never retained.

`Maybe` never produces a finding. An unclassified call never produces a finding. These two rules keep the verifier sound against false ICEs while lowering is still path-insensitive; Phase 1 Task 7 tightens them as the ownership pass makes states definite.

Modes (`KRYOS_VERIFY_OWNERSHIP`): `off`, `report` (stderr lines `kryos: ownership-verify: <rule> in <fn> bb<N>[<i>] _<l>: <msg>`), `deny` (compilation fails with `internal compiler error: ownership: ...`). The verifier runs on the final MIR, after the release optimizer, immediately before codegen and before the `--emit mir` return, so every backend sees verified MIR.

## 7. Target ABI (end of Phase 1)

1. One box for aggregate container elements: a `Struct`/`Enum`/tuple value stored as an array element or a map value is a calloc box with `__kryos_drop_<T>` on every backend. `DropIfNe.via_map` is deleted.
2. No backend-implicit ownership: a retain the backend used to add (Cranelift's store retain on `kryos_array_set`/`kryos_map_insert`, its field- and index-read retains) is either an explicit MIR retain or gone. `DropIfNe.retained_by_store` is deleted.
3. One ownership pass (`kryos_mir::ownership::run`) owns every MIR-level insertion of retains, releases and drops after lowering; the backends do not re-run ownership analysis.
4. The exception-edge release sets stay side tables (they are MIR facts the verifier checks), until a later phase makes the exception edge explicit in MIR.
