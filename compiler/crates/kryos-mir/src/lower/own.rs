//! The MIR ownership model (docs/plans/v1.4-ownership-model.md).
//!
//! A counted value (a str / array / map / closure handle) the lowering holds
//! in a local is either OWNED (the local holds one reference of its own,
//! which someone must release) or BORROWED (the local aliases a reference
//! some other place keeps). Producers decide which (`rvalue_own`, the one
//! producer table); every value-position `if` / `match` result slot is made
//! owned on each path that writes it (`join_into_slot`) and recorded owned
//! once every path did (`finish_join`); consumers ask the slot
//! (`operand_own`) instead of re-deriving freshness from the AST shape.

use std::collections::{HashMap, HashSet};

use super::{is_map_get_fn, retain_for_ty, LoweringContext};
use crate::ir::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Own {
    /// Holds a reference of its own: the holder releases it.
    Owned,
    /// Aliases a reference another place keeps.
    Borrowed,
    /// Not reference-counted (a scalar, or a type outside the model).
    Plain,
}

/// Per-function ownership facts.
#[derive(Default, Clone, PartialEq)]
pub(super) struct OwnState {
    /// Unnamed temps whose ownership is known across blocks (join slots).
    temp_own: HashMap<u32, Own>,
    /// Value-position `if` / `match` result slots being lowered: only these
    /// are normalized by `join_into_slot`. Value: the first block id of the
    /// slot's lowering and the number of paths normalized so far.
    join_slots: HashMap<u32, (u32, usize)>,
    /// Join slots with a path whose tail could not be classified.
    unsure: HashSet<u32>,
    /// Owned unnamed temps (join slot copies, block values, owned struct
    /// slots) whose reference no consumer has taken over yet: the
    /// statement-end temp pass releases each one that does not escape.
    pub(super) owned_temps: HashSet<u32>,
    /// Locals whose value is the caller's (A20 value copies): the current
    /// function's parameters (a closure's captures are its parameters) and
    /// the entry copy a written-through parameter is rebound to, which still
    /// shares the caller's arrays. Keyed by MIR local, so a later `let` of
    /// the same name is a local of its own.
    param_origin: HashSet<u32>,
    /// Parameter names whose entry copy (`vcopy_param_entry_copies`) has not
    /// been bound yet: the next local of that name inherits the origin.
    pending_param_copy: HashSet<String>,
    /// Names a closure of this function captures AND this function (or any
    /// of its closures) assigns: the capture table, built once per function
    /// by `capture_table` before any binding is lowered.
    boxed_names: HashSet<String>,
    /// Bindings whose capture mode is `Box`, allocated but not boxed yet:
    /// the box needs the bound value, so it is made once the binding form
    /// has stored it (`box_bindings_since`).
    pending_boxes: Vec<LocalId>,
    /// One entry per `match` being lowered: does its subject hold the
    /// caller's storage (`match Some(p)`, `match (p, 1)`)? Its arms' pattern
    /// bindings then carry the caller origin (Rule 4).
    match_from_caller: Vec<bool>,
}

/// A `match` whose subject does (or does not) hold the caller's storage is
/// about to be lowered.
pub(super) fn enter_match(ctx: &mut LoweringContext, from_caller: bool) {
    ctx.own.match_from_caller.push(from_caller);
}

pub(super) fn exit_match(ctx: &mut LoweringContext) {
    ctx.own.match_from_caller.pop();
}

/// Rule 4 for a match arm's pattern bindings (allocated since local index
/// `mark`): over a subject holding the caller's storage they carry its
/// origin, so a value returned out of them is copied (1.4.1 verifier round 2,
/// F3/F4).
pub(super) fn caller_bindings_since(ctx: &mut LoweringContext, mark: usize) {
    if ctx.own.match_from_caller.last() != Some(&true) {
        return;
    }
    for i in mark.min(ctx.locals.len())..ctx.locals.len() {
        let (id, ty, named) = (ctx.locals[i].id, ctx.locals[i].ty.clone(), ctx.locals[i].name.is_some());
        if named && super::vcopy_ty(ctx, &ty) {
            ctx.own.param_origin.insert(id.0);
        }
    }
}

/// How a closure sees a named binding of the current function, decided
/// once per function from the capture table.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CaptureMode {
    /// No closure can observe a write after it captured the binding (nobody
    /// writes it, or no closure names it): the Lambda arm may share or
    /// snapshot its value.
    Value,
    /// A closure captures it and someone assigns it: the binding lives in one
    /// variable box for its whole lifetime (`capvar_box_local`), so every
    /// assignment and every closure built from it see the same variable.
    Box,
}

/// Install the current function's capture table (`super::capture_table`).
pub(super) fn set_capture_table(ctx: &mut LoweringContext, names: HashSet<String>) {
    ctx.own.boxed_names = names;
}

/// The capture mode of binding `name` in the current function.
pub(super) fn capture_mode(ctx: &LoweringContext, name: &str) -> CaptureMode {
    if !name.starts_with("__") && ctx.own.boxed_names.contains(name) {
        CaptureMode::Box
    } else {
        CaptureMode::Value
    }
}

/// Record `l` as one of the current function's parameters.
pub(super) fn set_param_origin(ctx: &mut LoweringContext, l: LocalId) {
    ctx.own.param_origin.insert(l.0);
}

/// The entry copy of parameter `name` is about to be bound.
pub(super) fn expect_param_copy(ctx: &mut LoweringContext, name: &str) {
    ctx.own.pending_param_copy.insert(name.to_string());
}

/// A named local was allocated (the one allocation path every binding form
/// goes through): the pending entry copy of that name takes the parameter's
/// origin, and a binding whose capture mode is `Box` waits for its box.
pub(super) fn note_named_local(own: &mut OwnState, name: &str, l: LocalId, ty: &MirType) {
    if own.pending_param_copy.remove(name) {
        own.param_origin.insert(l.0);
    }
    if !name.starts_with("__") && own.boxed_names.contains(name) && super::is_boxable_scalar(ty) {
        own.pending_boxes.push(l);
    }
}

/// Box every pending `Box`-mode binding allocated since local index `mark`
/// that is still in scope. Called where a binding form has stored its
/// values: the end of a statement (`let`, destructuring `let`), the top of a
/// loop body (`for` variables) and the top of a match arm (pattern bindings).
pub(super) fn box_bindings_since(ctx: &mut LoweringContext, mark: usize) {
    if ctx.own.pending_boxes.is_empty() {
        return;
    }
    let since: HashSet<u32> = ctx.locals[mark.min(ctx.locals.len())..].iter().map(|l| l.id.0).collect();
    let (now, later): (Vec<LocalId>, Vec<LocalId>) =
        std::mem::take(&mut ctx.own.pending_boxes).into_iter().partition(|l| since.contains(&l.0));
    ctx.own.pending_boxes = later;
    for l in now {
        if !ctx.hidden_locals.contains(&l.0) {
            super::capvar_box_local(ctx, l);
        }
    }
}

/// Does `l` hold the caller's value (a parameter or its entry copy)?
pub(super) fn is_param_origin(ctx: &LoweringContext, l: LocalId) -> bool {
    ctx.own.param_origin.contains(&l.0)
}

/// Is `ty` one of the counted handle types the model covers?
pub(super) fn is_counted(ty: &MirType) -> bool {
    retain_for_ty(ty).is_some()
}

fn local_ty(ctx: &LoweringContext, l: LocalId) -> Option<MirType> {
    ctx.locals.iter().find(|x| x.id == l).map(|x| x.ty.clone())
}

fn is_unnamed(ctx: &LoweringContext, l: LocalId) -> bool {
    ctx.locals.iter().any(|x| x.id == l && x.name.is_none())
}

/// Does `insts` hold a retain call whose sole argument is `l`?
pub(super) fn retains(insts: &[Instruction], l: LocalId) -> bool {
    insts.iter().any(|i| {
        matches!(i, Instruction::Assign { value: RValue::Call { func, args }, .. }
            if (func.contains("_retain") || func == "kryos_fn_retain")
                && args.len() == 1
                && matches!(&args[0], Operand::Local(x) if *x == l))
    })
}

/// THE producer table: does the value `rv` (of type `ty`) carry a reference
/// of its own? Facts per backend (Cranelift / LLVM codegen): a struct field
/// read of a str / array / map retains; an array element read of a str /
/// array / map / closure retains (Cranelift clones a str); a call returns an
/// owned result, except `push` (its receiver) and a raw map get (the map's
/// own entry, retained by the MIR after the call); a tuple field, an enum
/// payload and a closure field are raw loads.
pub(super) fn rvalue_own(ctx: &LoweringContext, rv: &RValue, ty: &MirType) -> Own {
    if !is_counted(ty) {
        return Own::Plain;
    }
    match rv {
        // A string constant is static, a null handle owns nothing to release.
        RValue::Use(Operand::Constant(_)) | RValue::ConstString(_) | RValue::ConstNone | RValue::ConstInt(_) => {
            Own::Owned
        }
        RValue::Use(Operand::Local(l)) => local_own(ctx, *l, 0),
        // A module-level value read (`kryos_global_get`) is the global's own
        // reference too.
        RValue::Call { func, .. } if func == "push" || is_map_get_fn(func) || func.starts_with("kryos_global_get") => {
            Own::Borrowed
        }
        RValue::Call { .. } | RValue::CallIndirect { .. } | RValue::VtableCall { .. } => Own::Owned,
        RValue::Array(_)
        | RValue::Map(_)
        | RValue::Closure { .. }
        | RValue::StringConcat(_)
        | RValue::BinOp { .. } => Own::Owned,
        RValue::Field { object: Operand::Local(o), .. } => match local_ty(ctx, *o) {
            Some(MirType::Struct(_)) if !matches!(ty, MirType::Function { .. }) => Own::Owned,
            _ => Own::Borrowed,
        },
        RValue::Index { object: Operand::Local(o), .. } => match local_ty(ctx, *o) {
            Some(MirType::Array(_, _)) => Own::Owned,
            _ => Own::Borrowed,
        },
        _ => Own::Borrowed,
    }
}

/// Ownership round O (leak): the named counted locals declared since
/// `locals_mark` (a match arm's pattern bindings) whose binding retained them
/// in the current block. A failed guard releases them before the next arm.
/// Round R (leak L-3): a struct / enum payload binding (`E.A(p)`, `Some(p)`)
/// takes its reference through STRUCT_SHARE_FN instead of a retain; a failed
/// guard releases it the same way.
pub(super) fn retained_bindings_since(ctx: &LoweringContext, locals_mark: usize) -> Vec<LocalId> {
    let shared = |id: LocalId| {
        ctx.current_instructions.iter().any(|i| {
            matches!(i, Instruction::Assign { value: RValue::Call { func, args }, .. }
                if func == STRUCT_SHARE_FN && matches!(args.as_slice(), [Operand::Local(x)] if *x == id))
        })
    };
    ctx.locals[locals_mark.min(ctx.locals.len())..]
        .iter()
        .filter(|l| l.name.is_some() && !ctx.hidden_locals.contains(&l.id.0))
        .map(|l| (l.id, is_counted(&l.ty)))
        .filter(|&(id, counted)| if counted { retains(&ctx.current_instructions, id) } else { shared(id) })
        .map(|(id, _)| id)
        .collect()
}

/// Ownership round O (leak): fill `rel`, the block a failed pattern test or
/// guard reaches before going on to `next`, once the arm body is lowered. A
/// binding the body moved out (its scope-end drop suppressed for every path)
/// is released there; any other binding keeps its scope-end drop.
pub(super) fn push_release_block(ctx: &mut LoweringContext, rel: BlockId, bound: &[LocalId], next: BlockId) {
    let instructions = bound
        .iter()
        .filter(|l| ctx.dropped_locals.contains(&l.0))
        .map(|l| Instruction::Drop { local: *l })
        .collect();
    ctx.blocks.push(BasicBlock { id: rel, instructions, terminator: Terminator::Goto(next) });
}

/// Ownership round O (leak): is `x` (in the tail window `insts`, or a plain
/// copy of such a local) the result of `push(r, v)` whose lowering retained the
/// receiver `r` right before the call (consume_call_args: the receiver retain,
/// then the element's when it is a heap value)? That result is `r`'s
/// buffer with a reference the tail already took; retaining the join slot again
/// kept one array per call (`match i { _ if c => xs, _ => push(xs, 4) }`).
/// Round Q (leak): a push lowered as an ordinary call into a temp the arm then
/// copies (`w => push(ys, w)`, `Some(w) => { push(ys, w) }`) retains its
/// RESULT right after the call instead; that reference is the same one.
pub(super) fn push_took_receiver(insts: &[Instruction], mut x: LocalId) -> bool {
    for _ in 0..4 {
        let Some(at) = insts.iter().rposition(|i| matches!(i, Instruction::Assign { dest, .. } if *dest == x)) else {
            return false;
        };
        match &insts[at] {
            Instruction::Assign { value: RValue::Use(Operand::Local(y)), .. } => x = *y,
            Instruction::Assign { value: RValue::Call { func, args }, .. } if func == "push" => {
                let before = at > 0
                    && matches!(args.first(), Some(Operand::Local(r)) if retains(&insts[at.saturating_sub(2)..at], *r));
                let after = retains(&insts[at + 1..(at + 2).min(insts.len())], x);
                return before || after;
            }
            _ => return false,
        }
    }
    false
}

/// Round Q: is `t` (in the window `insts`) the result of `push(r, ..)` whose
/// lowering retained the receiver `r` right before the call? `t` then holds a
/// reference of its own (the operand path's push result).
pub(super) fn push_result_owned(insts: &[Instruction], t: LocalId) -> bool {
    let Some(at) = insts.iter().rposition(|i| matches!(i, Instruction::Assign { dest, .. } if *dest == t)) else {
        return false;
    };
    matches!(&insts[at], Instruction::Assign { value: RValue::Call { func, args }, .. } if func == "push"
        && matches!(args.first(), Some(Operand::Local(r)) if retains(&insts[at.saturating_sub(2)..at], *r)))
}

/// Is `rv` a `push` onto an owned unnamed temp (`push([5, 6], 3)`)? Its value
/// is that temp's buffer, which the temp still owns.
pub(super) fn push_of_owned_temp(ctx: &LoweringContext, rv: &RValue) -> bool {
    matches!(rv, RValue::Call { func, args } if func == "push"
        && matches!(args.first(), Some(Operand::Local(r))
            if is_unnamed(ctx, *r) && local_own(ctx, *r, 0) == Own::Owned))
}

/// Producer fact over an instruction window (the statement-end temp pass,
/// which sees instructions after the fact): is `src` a raw map get or a tuple
/// field read followed by a retain of it, i.e. a read that took its own
/// reference? (Struct field reads are retained by the backends themselves.)
pub(super) fn retained_read(insts: &[Instruction], src: LocalId) -> bool {
    let defined_by_read = insts.iter().any(|i| {
        matches!(i, Instruction::Assign { dest, value } if *dest == src
            && (matches!(value, RValue::Field { .. })
                || matches!(value, RValue::Call { func, .. } if is_map_get_fn(func))))
    });
    defined_by_read && retains(insts, src)
}

/// Ownership of what local `l` holds at this point of the current block.
fn local_own(ctx: &LoweringContext, l: LocalId, depth: u32) -> Own {
    if let Some(o) = ctx.own.temp_own.get(&l.0) {
        return *o;
    }
    if !is_unnamed(ctx, l) || depth > 8 {
        return Own::Borrowed;
    }
    let insts = &ctx.current_instructions;
    let Some(at) = insts.iter().rposition(|i| matches!(i, Instruction::Assign { dest, .. } if *dest == l)) else {
        return Own::Borrowed;
    };
    let Instruction::Assign { value, .. } = &insts[at] else { return Own::Borrowed };
    let ty = local_ty(ctx, l).unwrap_or(MirType::I64);
    let own = match value {
        RValue::Use(Operand::Local(src)) => local_own(ctx, *src, depth + 1),
        v => rvalue_own(ctx, v, &ty),
    };
    if own == Own::Borrowed && retains(&insts[at + 1..], l) {
        return Own::Owned;
    }
    own
}

/// Ownership of operand `op` at this point of the current block.
pub(super) fn operand_own(ctx: &LoweringContext, op: &Operand) -> Own {
    match op {
        Operand::Local(l) => {
            let counted = local_ty(ctx, *l).is_some_and(|t| is_counted(&t));
            if counted { local_own(ctx, *l, 0) } else { Own::Plain }
        }
        Operand::Constant(_) => Own::Plain,
    }
}

/// Is `op` an owned counted temp (one whose reference a consumer may take
/// over or must release)?
pub(super) fn is_owned_temp(ctx: &LoweringContext, op: &Operand) -> bool {
    matches!(op, Operand::Local(l) if is_unnamed(ctx, *l)) && operand_own(ctx, op) == Own::Owned
}

/// Does the model hold a recorded fact for local `l` (a finished join slot)?
/// Consumers keep their older shape rules only for slots it does not.
pub(super) fn recorded(ctx: &LoweringContext, l: LocalId) -> bool {
    ctx.own.temp_own.contains_key(&l.0)
}

/// The recorded fact behind operand `op` (a join slot, or a plain copy of one
/// in the current block): `Some(owned)`, or `None` when the model holds none.
pub(super) fn slot_fact(ctx: &LoweringContext, op: &Operand) -> Option<bool> {
    let Operand::Local(mut l) = op else { return None };
    for _ in 0..8 {
        if let Some(o) = ctx.own.temp_own.get(&l.0) {
            return Some(*o == Own::Owned);
        }
        if !is_unnamed(ctx, l) {
            return None;
        }
        let def = ctx.current_instructions.iter().rev().find_map(|i| match i {
            Instruction::Assign { dest, value } if *dest == l => Some(value),
            _ => None,
        });
        match def {
            Some(RValue::Use(Operand::Local(src))) => l = *src,
            _ => return None,
        }
    }
    None
}

/// The STORE consumer (a literal component, a `push` value, an index / field
/// store, an enum payload, a capture): the container ends up holding one
/// reference of its own. An owned operand is moved in; a borrowed one is
/// retained for the container. Returns false for a type outside the model
/// (the caller keeps its own rule).
pub(super) fn consume_store(ctx: &mut LoweringContext, op: &Operand) -> bool {
    let Operand::Local(l) = op else { return false };
    let Some(ty) = local_ty(ctx, *l) else { return false };
    let Some(rf) = retain_for_ty(&ty) else { return false };
    // 1.4.1 verifier round 35 (V35-8): a `push(r, v)` result whose lowering
    // retained the receiver holds that reference of its own; it moves in.
    // Retained again, `("x", push(ys, 3))` leaked one array per evaluation.
    let push_owned = is_unnamed(ctx, *l) && push_result_owned(&ctx.current_instructions, *l);
    if local_own(ctx, *l, 0) == Own::Borrowed && !push_owned {
        let sink = ctx.alloc_temp(MirType::I64);
        ctx.emit(Instruction::Assign {
            dest: sink,
            value: RValue::Call { func: rf.to_string(), args: vec![op.clone()] },
        });
    }
    true
}

/// A point in the instruction stream: (current block, instruction index).
pub(super) type Mark = (BlockId, usize);

pub(super) fn mark(ctx: &LoweringContext) -> Mark {
    (ctx.current_block, ctx.current_instructions.len())
}

pub(super) fn note_own(ctx: &mut LoweringContext, l: LocalId, own: Own) {
    ctx.own.temp_own.insert(l.0, own);
}

/// `slot` is the result slot of a value-position `if` / `match` about to be
/// lowered: its branch tails are normalized (`join_into_slot`).
pub(super) fn begin_join(ctx: &mut LoweringContext, slot: LocalId) {
    if local_ty(ctx, slot).is_some_and(|t| is_counted(&t)) {
        let mark = ctx.current_block.0;
        ctx.own.join_slots.insert(slot.0, (mark, 0));
    }
}

/// Is `slot` the result slot of a join being lowered (its tails go through
/// `join_into_slot`)?
pub(super) fn is_join_slot(ctx: &LoweringContext, slot: LocalId) -> bool {
    ctx.own.join_slots.contains_key(&slot.0)
}

/// A path that reaches the join without writing `slot` in a way this model
/// can classify.
pub(super) fn join_unsure(ctx: &mut LoweringContext, slot: LocalId) {
    if ctx.own.join_slots.contains_key(&slot.0) {
        ctx.own.unsure.insert(slot.0);
    }
}

/// One branch tail was just written into join slot `slot` (instructions from
/// `mark` on belong to that tail, including whatever the per-shape tail code
/// emitted). Afterwards the slot holds a reference of its own on this path:
/// a borrowed tail (a name read, `push`'s receiver, a raw load) is retained;
/// an owned one (a fresh value, a retained read, a block local moved into the
/// slot) is taken as is.
pub(super) fn join_into_slot(ctx: &mut LoweringContext, slot: LocalId, mark: Mark) {
    let Some(entry) = ctx.own.join_slots.get_mut(&slot.0) else { return };
    entry.1 += 1;
    // The tail's instructions in the current block: from the mark, or all of
    // them when the tail itself branched.
    let mark = if mark.0 == ctx.current_block { mark.1.min(ctx.current_instructions.len()) } else { 0 };
    let insts = &ctx.current_instructions;
    let Some(at) = insts.iter().rposition(|i| matches!(i, Instruction::Assign { dest, .. } if *dest == slot)) else {
        ctx.own.unsure.insert(slot.0);
        return;
    };
    let Instruction::Assign { value, .. } = &insts[at] else { return };
    let ty = local_ty(ctx, slot).unwrap_or(MirType::I64);
    let own = if retains(&insts[at + 1..], slot) {
        Own::Owned
    } else {
        match value {
            // A named place read: owned when the tail code moved the name into
            // the slot (its drop suppressed) or retained it for the slot.
            RValue::Use(Operand::Local(x)) if !is_unnamed(ctx, *x) => {
                if ctx.dropped_locals.contains(&x.0) || retains(&insts[mark..], *x) {
                    Own::Owned
                } else {
                    Own::Borrowed
                }
            }
            RValue::Use(Operand::Local(x)) => {
                let o = local_own(ctx, *x, 0);
                if o == Own::Borrowed && (retains(&insts[mark..], *x) || push_took_receiver(&insts[mark.min(at)..at], *x)) {
                    Own::Owned
                } else {
                    o
                }
            }
            // `push(<owned temp>, v)` returns its receiver: the slot takes
            // over the temp's reference (nothing releases a temp built in a
            // branch, so retaining here left the temp's own behind).
            v if push_of_owned_temp(ctx, v) => Own::Owned,
            v => rvalue_own(ctx, v, &ty),
        }
    };
    if own == Own::Borrowed {
        if let Some(rf) = retain_for_ty(&ty) {
            let sink = ctx.alloc_temp(MirType::I64);
            // Round R (MS-1): the retain goes right after the slot's write, before
            // the tail's own releases. `push(push(ws, "a"), { ws = .. "b" })`
            // left the inner push's temporary as the array's only owner, and the
            // temp pass released it before an appended retain: the slot held
            // freed memory.
            ctx.current_instructions.insert(
                at + 1,
                Instruction::Assign {
                    dest: sink,
                    value: RValue::Call { func: rf.to_string(), args: vec![Operand::Local(slot)] },
                },
            );
        }
    }
}

/// Every path of join slot `slot` has been lowered: record it owned unless a
/// path could not be classified.
/// A path that writes the slot without going through `join_into_slot` (a
/// lowering path this model was not wired into) makes the slot unsure: the
/// writes of a non-constant value are counted against the normalized paths.
pub(super) fn finish_join(ctx: &mut LoweringContext, slot: LocalId) {
    let Some((block_mark, joined)) = ctx.own.join_slots.remove(&slot.0) else { return };
    let writes = |insts: &[Instruction]| {
        insts
            .iter()
            .filter(|i| {
                // A string literal arm written as `Use(Constant(Str))` (the sequential match
                // path; the switch path writes `ConstString`) is a joined path like any other
                // (ownership round N: not counting it made every guarded / binding match with
                // a literal arm "unsure", and `let r = match ..` retained a fresh result that
                // nothing released). Only the non-string constant of the no-arm fall-through
                // is excluded.
                matches!(i, Instruction::Assign { dest, value }
                    if *dest == slot
                        && !matches!(value, RValue::Use(Operand::Constant(c)) if !matches!(c, Constant::Str(_))))
            })
            .count()
    };
    let mut count = writes(&ctx.current_instructions);
    for b in ctx.blocks.iter().rev() {
        if b.id.0 < block_mark {
            break;
        }
        count += writes(&b.instructions);
    }
    if ctx.own.unsure.remove(&slot.0) || count != joined {
        return;
    }
    ctx.own.temp_own.insert(slot.0, Own::Owned);
}
