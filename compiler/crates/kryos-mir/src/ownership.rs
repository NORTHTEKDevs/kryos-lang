//! The ownership pass (v1.5 Phase 1, docs/mir-ownership-spec.md section 5):
//! one entry point for every module-level rewrite that makes MIR own its heap
//! references explicitly, so the backends lower `Retain` / `Release` / `Drop`
//! as written and never decide ownership themselves.
//!
//! `run` is called by the driver once, on the lowered module, before the
//! optimizer. `record_facts` is called once more on the final MIR (after the
//! optimizer and TCO, which may delete or move drops) and stores the per-function
//! facts the backends read instead of re-deriving them.
//!
//! `dyn` trait-object ownership (`dyn_own::own_dyn_refs`) stays inside
//! `lower_module`: it must run before the lowering tail passes (unsigned
//! widening, sink coercion, tuple canonicalization, builtin-shadow renaming)
//! that later rewrite the same instructions, and `lower_module` callers outside
//! the driver (tests, benches) rely on it.

use crate::ir::{Instruction, MirModule, Operand, RValue};

/// The operand position a local is used in, the one vocabulary the ownership
/// passes classify (each maps a position to what the use does to a reference:
/// lends, copies, keeps). One walker visits every position in a fixed order.
#[derive(Clone, Copy)]
pub(crate) enum Pos<'a> {
    /// `dest = src`.
    Copy,
    /// Argument `index` of a direct call to `func`.
    CallArg { func: &'a str, index: usize },
    /// The function value of an indirect call.
    IndirectCallee,
    /// Argument `index` of an indirect call through `callee`.
    IndirectArg { callee: &'a Operand, index: usize },
    /// The receiver or an argument of a `dyn` method call.
    VtableArg,
    /// The value boxed into a trait object.
    TraitObjectValue,
    /// An operand of a binary or unary operator.
    Operator,
    /// The pointer read by `*p`.
    Deref,
    /// The operand of a cast, enum-tag read or payload read.
    Convert,
    /// The value moved into a new `shared` cell.
    ArcInner,
    /// An element, field, entry or bound of a literal.
    Element,
    /// The object of a field read.
    FieldObject,
    /// The object of an index read.
    IndexObject,
    /// The index of an index read.
    IndexKey,
    /// A closure capture.
    Capture,
    /// A local whose address is taken.
    AddrOf,
    /// The object of a field store.
    StoreObject,
    /// The value of a field or pointer store.
    StoreValue,
    /// The pointer of a pointer store.
    StorePtr,
    /// An argument of a `spawn`.
    SpawnArg,
    /// The channel or the value of a `send`.
    Send,
    /// An argument of an actor message.
    ActorSendArg,
    /// The initial state of a spawned actor, or a value stored into its state.
    ActorState,
}

/// Call `f(local, position)` for every local `inst` reads, in operand order.
pub(crate) fn for_each_use<'a>(inst: &'a Instruction, f: &mut dyn FnMut(u32, Pos<'a>)) {
    let op = |o: &Operand, p: Pos<'a>, f: &mut dyn FnMut(u32, Pos<'a>)| {
        if let Operand::Local(l) = o {
            f(l.0, p);
        }
    };
    match inst {
        Instruction::Assign { value, .. } => rvalue_uses(value, f),
        Instruction::StoreField { object, value, .. } => {
            op(object, Pos::StoreObject, f);
            op(value, Pos::StoreValue, f);
        }
        Instruction::StoreDeref { ptr, value } => {
            op(ptr, Pos::StorePtr, f);
            op(value, Pos::StoreValue, f);
        }
        Instruction::Spawn { args, .. } => {
            for a in args {
                op(a, Pos::SpawnArg, f);
            }
        }
        Instruction::Send { channel, value } => {
            f(channel.0, Pos::Send);
            f(value.0, Pos::Send);
        }
        Instruction::ActorSend { args, .. } => {
            for a in args {
                op(a, Pos::ActorSendArg, f);
            }
        }
        Instruction::ActorSpawn { state, .. } => op(state, Pos::ActorState, f),
        Instruction::ActorStateStore { value, .. } => op(value, Pos::ActorState, f),
        Instruction::ArcRetain { .. }
        | Instruction::ArcRelease { .. }
        | Instruction::Drop { .. }
        | Instruction::DropIfNe { .. }
        | Instruction::Nop
        | Instruction::DebugLine(_)
        | Instruction::Receive { .. }
        | Instruction::ActorStateLoad { .. } => {}
    }
}

fn rvalue_uses<'a>(value: &'a RValue, f: &mut dyn FnMut(u32, Pos<'a>)) {
    let op = |o: &Operand, p: Pos<'a>, f: &mut dyn FnMut(u32, Pos<'a>)| {
        if let Operand::Local(l) = o {
            f(l.0, p);
        }
    };
    match value {
        RValue::Use(o) => op(o, Pos::Copy, f),
        RValue::Call { func, args } => {
            for (index, a) in args.iter().enumerate() {
                op(a, Pos::CallArg { func, index }, f);
            }
        }
        RValue::CallIndirect { callee, args } => {
            op(callee, Pos::IndirectCallee, f);
            for (index, a) in args.iter().enumerate() {
                op(a, Pos::IndirectArg { callee, index }, f);
            }
        }
        RValue::VtableCall { object, args, .. } => {
            op(object, Pos::VtableArg, f);
            for a in args {
                op(a, Pos::VtableArg, f);
            }
        }
        RValue::MakeTraitObject { value, .. } => op(value, Pos::TraitObjectValue, f),
        RValue::BinOp { left, right, .. } => {
            op(left, Pos::Operator, f);
            op(right, Pos::Operator, f);
        }
        RValue::UnOp { operand, .. } => op(operand, Pos::Operator, f),
        RValue::Deref { operand } => op(operand, Pos::Deref, f),
        RValue::Cast { operand, .. } | RValue::EnumTag { operand } | RValue::EnumPayload { operand, .. } => {
            op(operand, Pos::Convert, f)
        }
        RValue::ArcAlloc { inner } => op(inner, Pos::ArcInner, f),
        RValue::Array(ops) | RValue::Tuple(ops) | RValue::StringConcat(ops) => {
            for o in ops {
                op(o, Pos::Element, f);
            }
        }
        RValue::EnumVariant { fields, .. } => {
            for o in fields {
                op(o, Pos::Element, f);
            }
        }
        RValue::Struct { fields, .. } => {
            for (_, o) in fields {
                op(o, Pos::Element, f);
            }
        }
        RValue::Field { object, .. } => op(object, Pos::FieldObject, f),
        RValue::Index { object, index } => {
            op(object, Pos::IndexObject, f);
            op(index, Pos::IndexKey, f);
        }
        RValue::Closure { captures, .. } => {
            for o in captures {
                op(o, Pos::Capture, f);
            }
        }
        RValue::Map(entries) => {
            for (k, v) in entries {
                op(k, Pos::Element, f);
                op(v, Pos::Element, f);
            }
        }
        RValue::Range { start, end, .. } => {
            if let Some(s) = start {
                op(s, Pos::Element, f);
            }
            if let Some(e) = end {
                op(e, Pos::Element, f);
            }
        }
        RValue::AddrOf { local, .. } => f(local.0, Pos::AddrOf),
        RValue::Comptime(inner) => rvalue_uses(inner, f),
        RValue::ConstInt(_)
        | RValue::ConstFloat(_)
        | RValue::ConstBool(_)
        | RValue::ConstString(_)
        | RValue::ConstNone => {}
    }
}

/// Make the module's heap ownership explicit: `shared` handles first (they
/// replace lowering's per-shape retains of handle locals), then the drop of
/// an overwritten `@copy` value, in the order the driver used to run them.
pub fn run(module: &mut MirModule) {
    crate::shared_own::own_shared_refs_module(module);
    crate::copy_own::drop_overwritten_copies(module);
}

/// Record, on each function of the final MIR, the `@copy` struct locals whose
/// `Drop` may free their value (`MirAttributes::owned_copy_locals`).
pub fn record_facts(module: &mut MirModule) {
    if module.copy_structs.is_empty() {
        return;
    }
    let copy_structs = &module.copy_structs;
    let struct_defs = &module.struct_defs;
    for func in module.functions.iter_mut() {
        let owned = crate::copy_own::owned_copy_locals(func, copy_structs, struct_defs);
        func.attributes.owned_copy_locals = Some(owned);
    }
}
