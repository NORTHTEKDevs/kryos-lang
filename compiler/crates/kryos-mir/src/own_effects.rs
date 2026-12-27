//! The ownership effect of every MIR instruction and runtime call
//! (docs/mir-ownership-spec.md section 4). One table: the verifier
//! (`verify_own`) and, from Phase 1 Task 6, the ownership pass read it.

use crate::ir::*;

/// What an instruction does to the ownership state of one local.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnEffect {
    /// A use that needs the value alive.
    Read(LocalId),
    /// +1 reference: the local now owns one.
    Retain(LocalId),
    /// The local's reference is released; the local is dead after this.
    Free(LocalId),
    /// The OLD value in `old` is released unless it equals the value in `new`.
    ReleaseIfNe { old: LocalId, new: Option<LocalId> },
    /// `dest` holds a fresh allocation of its own.
    ProduceOwned(LocalId),
    /// `dest` holds a new reference to a value that lives elsewhere too
    /// (a retained field / element read).
    ProduceShared(LocalId),
    /// `dest` aliases a reference another place keeps.
    ProduceBorrowed(LocalId),
    /// `dest` is a named field read out of `object`: a new reference when
    /// `object` is a struct and the field is a `str` / array / map, borrowed
    /// otherwise. The verifier decides by type.
    ProduceFieldRead { dest: LocalId, object: LocalId },
    /// `dest` is the same value as `src` (no reference is taken).
    ProduceAlias { dest: LocalId, src: LocalId },
    /// The local's reference moves into another holder (a store, the caller).
    Consume(LocalId),
    /// A struct literal field: copied when it is a `str` / array (the holder
    /// keeps its reference), taken over otherwise. The verifier decides by type.
    StructField(LocalId),
    /// `dest` is written, its ownership is not classified (never a finding).
    ProduceUnknown(LocalId),
    /// `dest` is written with a plain (uncounted) value.
    ProducePlain(LocalId),
}

/// The ownership class of a runtime or user call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallClass {
    /// Retains argument 0 (the destination is a discarded sink).
    Retain,
    /// Releases argument 0 when it differs from argument 1.
    ReleaseIfNe,
    /// Releases argument 0.
    Free,
    /// Returns a fresh heap handle the caller owns.
    ProducesOwned,
    /// Reads its arguments; the result is not classified.
    Unknown,
}

const RETAIN_FNS: &[&str] = &[
    "kryos_string_retain",
    "kryos_string_retain_opt",
    "kryos_array_retain",
    "kryos_array_retain_opt",
    "kryos_map_retain",
    "kryos_map_retain_opt",
    "kryos_fn_retain",
    "kryos_arc_retain",
    "kryos_arc_retain_i64",
    "kryos_struct_retain",
    STRUCT_SHARE_FN,
];

const FREE_FNS: &[&str] = &[
    "kryos_string_free",
    "kryos_array_free",
    "kryos_array_free_elems",
    "kryos_array_free_tuples",
    "kryos_array_free_chain",
    "kryos_map_free",
    "kryos_map_free_typed",
    "kryos_map_free_with",
    "kryos_map_free_tuple_values",
    "kryos_arc_release",
    "kryos_arc_release_i64",
    "kryos_free",
    "kryos_struct_release_shared",
    "kryos_enum_box_release",
    "kryos_tuple_release",
    "kryos_dyn_drop",
];

const PRODUCES_OWNED_FNS: &[&str] = &[
    "kryos_string_clone",
    "kryos_array_dup",
    "kryos_array_clone",
    "kryos_map_clone",
    "kryos_map_snapshot",
];

/// Compiler-generated deep-copy helpers return an owned copy.
const PRODUCES_OWNED_PREFIXES: &[&str] = &["__kryos_vcopy_", "__kryos_pcopy_"];

/// Classify a call by its callee name. `is_user_fn` says whether the callee
/// is a function of the module (a user function returns an owned reference
/// to a counted result, spec section 4).
pub fn call_class(func: &str, is_user_fn: bool) -> CallClass {
    if RETAIN_FNS.contains(&func) {
        CallClass::Retain
    } else if func.ends_with("_release_if_ne") {
        CallClass::ReleaseIfNe
    } else if FREE_FNS.contains(&func) {
        CallClass::Free
    } else if PRODUCES_OWNED_FNS.contains(&func)
        || PRODUCES_OWNED_PREFIXES.iter().any(|p| func.starts_with(p))
        || is_user_fn
    {
        CallClass::ProducesOwned
    } else {
        CallClass::Unknown
    }
}

fn operand_local(op: &Operand) -> Option<LocalId> {
    match op {
        Operand::Local(l) => Some(*l),
        _ => None,
    }
}

fn reads(ops: &[&Operand], out: &mut Vec<OwnEffect>) {
    out.extend(ops.iter().filter_map(|o| operand_local(o)).map(OwnEffect::Read));
}

/// Locals an r-value reads.
fn rvalue_operands(rv: &RValue) -> Vec<&Operand> {
    match rv {
        RValue::Use(o) => vec![o],
        RValue::BinOp { left, right, .. } => vec![left, right],
        RValue::UnOp { operand, .. }
        | RValue::Cast { operand, .. }
        | RValue::EnumTag { operand }
        | RValue::EnumPayload { operand, .. }
        | RValue::Deref { operand } => vec![operand],
        RValue::Call { args, .. } => args.iter().collect(),
        RValue::CallIndirect { callee, args } => std::iter::once(callee).chain(args).collect(),
        RValue::Array(v) | RValue::Tuple(v) | RValue::StringConcat(v) => v.iter().collect(),
        RValue::Struct { fields, .. } => fields.iter().map(|(_, o)| o).collect(),
        RValue::EnumVariant { fields, .. } => fields.iter().collect(),
        RValue::Closure { captures, .. } => captures.iter().collect(),
        RValue::Map(kv) => kv.iter().flat_map(|(k, v)| [k, v]).collect(),
        RValue::Field { object, .. } => vec![object],
        RValue::Index { object, index } => vec![object, index],
        RValue::ArcAlloc { inner, .. } => vec![inner],
        RValue::Range { start, end, .. } => start.iter().chain(end.iter()).collect(),
        RValue::MakeTraitObject { value, .. } => vec![value],
        RValue::VtableCall { object, args, .. } => std::iter::once(object).chain(args).collect(),
        RValue::Comptime(inner) => rvalue_operands(inner),
        RValue::AddrOf { .. }
        | RValue::ConstInt(_)
        | RValue::ConstFloat(_)
        | RValue::ConstBool(_)
        | RValue::ConstString(_)
        | RValue::ConstNone => vec![],
    }
}

fn assign_effects(dest: LocalId, rv: &RValue, is_user_fn: &dyn Fn(&str) -> bool) -> Vec<OwnEffect> {
    let mut out = Vec::new();
    if let RValue::Call { func, args } = rv {
        let first = args.first().and_then(operand_local);
        match (call_class(func, is_user_fn(func)), first) {
            (CallClass::Retain, Some(a)) => {
                out.push(OwnEffect::Retain(a));
                out.push(OwnEffect::ProducePlain(dest));
                return out;
            }
            (CallClass::ReleaseIfNe, Some(old)) => {
                reads(&args.iter().skip(1).collect::<Vec<_>>(), &mut out);
                out.push(OwnEffect::ReleaseIfNe { old, new: args.get(1).and_then(operand_local) });
                out.push(OwnEffect::ProducePlain(dest));
                return out;
            }
            (CallClass::Free, Some(a)) => {
                out.push(OwnEffect::Free(a));
                out.push(OwnEffect::ProducePlain(dest));
                return out;
            }
            (CallClass::ProducesOwned, _) => {
                reads(&args.iter().collect::<Vec<_>>(), &mut out);
                out.push(OwnEffect::ProduceOwned(dest));
                return out;
            }
            _ => {
                reads(&args.iter().collect::<Vec<_>>(), &mut out);
                // Calls that take over an argument's reference, and `push`,
                // which returns the array it grew in place (CLAUDE.md #22).
                match func.as_str() {
                    "push" => {
                        out.extend(args.get(1).and_then(operand_local).map(OwnEffect::Consume));
                        match first {
                            Some(a) => out.push(OwnEffect::ProduceAlias { dest, src: a }),
                            None => out.push(OwnEffect::ProduceUnknown(dest)),
                        }
                        return out;
                    }
                    "kryos_global_set" => out.extend(args.get(1).and_then(operand_local).map(OwnEffect::Consume)),
                    // The container takes over the stored value (argument 2).
                    "kryos_array_set" | "kryos_map_insert" | "kryos_map_insert_str" => {
                        out.extend(args.get(2).and_then(operand_local).map(OwnEffect::Consume))
                    }
                    _ => {}
                }
                out.push(OwnEffect::ProduceUnknown(dest));
                return out;
            }
        }
    }
    reads(&rvalue_operands(rv), &mut out);
    // Literal components (calibrated on the zero_holes corpus): an array,
    // tuple, enum payload, map or box literal takes over each component's
    // reference; a struct literal copies its `str` / array fields (Cranelift
    // clones / dups them, lowering then releases the component) and takes
    // over the rest; a closure snapshots its captures (CLAUDE.md #11).
    match rv {
        RValue::Array(_) | RValue::Tuple(_) | RValue::ArcAlloc { .. } => {
            out.extend(rvalue_operands(rv).into_iter().filter_map(operand_local).map(OwnEffect::Consume));
        }
        // An enum payload follows the struct-field rule; a map literal copies
        // its keys (the runtime copies a `str` key) and takes over its values.
        RValue::Struct { .. } | RValue::EnumVariant { .. } => {
            out.extend(rvalue_operands(rv).into_iter().filter_map(operand_local).map(OwnEffect::StructField));
        }
        RValue::Map(kv) => {
            for (k, v) in kv {
                out.extend(operand_local(k).map(OwnEffect::StructField));
                out.extend(operand_local(v).map(OwnEffect::Consume));
            }
        }
        _ => {}
    }
    out.push(match rv {
        RValue::Use(Operand::Local(src)) => OwnEffect::ProduceAlias { dest, src: *src },
        // A tuple element read (`t.0`) aliases the tuple's reference: lowering
        // retains it explicitly when it keeps it.
        RValue::Field { field, .. } if field.bytes().all(|b| b.is_ascii_digit()) => OwnEffect::ProduceBorrowed(dest),
        // A named struct field read: every backend retains a `str` / array /
        // map field of a `Struct`-typed object on the read (Cranelift's
        // field-read retain, LLVM's borrow-to-own retain) and nothing else
        // (a closure field, an object of opaque type). The verifier decides
        // by the object's and the field's types.
        RValue::Field { object, .. } => match operand_local(object) {
            Some(object) => OwnEffect::ProduceFieldRead { dest, object },
            None => OwnEffect::ProduceBorrowed(dest),
        },
        // An element read gives the reader a reference of its own.
        RValue::Index { .. } => OwnEffect::ProduceShared(dest),
        // A payload binding or a box read can take over the place's reference
        // (a match that moves the payload out, a capture-box rebind): unclassified.
        RValue::EnumPayload { .. } | RValue::Deref { .. } => OwnEffect::ProduceUnknown(dest),
        // `str + str` is a fresh string; every other BinOp result is plain
        // (the verifier only looks at counted destinations).
        RValue::BinOp { .. } => OwnEffect::ProduceOwned(dest),
        RValue::StringConcat(_)
        | RValue::Array(_)
        | RValue::Tuple(_)
        | RValue::Struct { .. }
        | RValue::EnumVariant { .. }
        | RValue::Closure { .. }
        | RValue::Map(_)
        | RValue::ArcAlloc { .. }
        | RValue::MakeTraitObject { .. } => OwnEffect::ProduceOwned(dest),
        // A string literal is static (never released); calls through a value are unclassified.
        RValue::ConstString(_) | RValue::CallIndirect { .. } | RValue::VtableCall { .. } | RValue::Comptime(_) => {
            OwnEffect::ProduceUnknown(dest)
        }
        _ => OwnEffect::ProducePlain(dest),
    });
    out
}

/// The ownership effects of one instruction, in order.
pub fn inst_effects(inst: &Instruction, is_user_fn: &dyn Fn(&str) -> bool) -> Vec<OwnEffect> {
    let mut out = Vec::new();
    match inst {
        Instruction::Assign { dest, value } => return assign_effects(*dest, value, is_user_fn),
        Instruction::ArcRetain { ptr } => out.push(OwnEffect::Retain(*ptr)),
        Instruction::ArcRelease { ptr } => out.push(OwnEffect::Free(*ptr)),
        Instruction::Drop { local } => out.push(OwnEffect::Free(*local)),
        Instruction::DropIfNe { old, new, .. } => {
            reads(&[new], &mut out);
            out.push(OwnEffect::ReleaseIfNe { old: *old, new: operand_local(new) });
        }
        // The place takes over the stored reference.
        Instruction::StoreField { object, value, .. } => {
            reads(&[object, value], &mut out);
            out.extend(operand_local(value).map(OwnEffect::Consume));
        }
        Instruction::StoreDeref { ptr, value } => {
            reads(&[ptr, value], &mut out);
            out.extend(operand_local(value).map(OwnEffect::Consume));
        }
        Instruction::Spawn { args, .. } => reads(&args.iter().collect::<Vec<_>>(), &mut out),
        Instruction::Send { channel, value } => {
            out.push(OwnEffect::Read(*channel));
            out.push(OwnEffect::Read(*value));
        }
        Instruction::Receive { dest, channel } => {
            out.push(OwnEffect::Read(*channel));
            out.push(OwnEffect::ProduceUnknown(*dest));
        }
        Instruction::ActorSpawn { dest, state, .. } => {
            reads(&[state], &mut out);
            out.push(OwnEffect::ProduceUnknown(*dest));
        }
        Instruction::ActorSend { actor, args, .. } => {
            out.push(OwnEffect::Read(*actor));
            reads(&args.iter().collect::<Vec<_>>(), &mut out);
        }
        Instruction::ActorStateLoad { dest, state_ptr, .. } => {
            out.push(OwnEffect::Read(*state_ptr));
            out.push(OwnEffect::ProduceUnknown(*dest));
        }
        Instruction::ActorStateStore { state_ptr, value, .. } => {
            out.push(OwnEffect::Read(*state_ptr));
            // The actor state takes over the stored reference.
            out.extend(operand_local(value).map(OwnEffect::Consume));
        }
        Instruction::Nop | Instruction::DebugLine(_) => {}
    }
    out
}

/// Locals a terminator reads.
pub fn terminator_reads(t: &Terminator) -> Vec<LocalId> {
    match t {
        Terminator::Return(Some(o)) | Terminator::Branch { cond: o, .. } | Terminator::Switch { value: o, .. } => {
            operand_local(o).into_iter().collect()
        }
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(n: u32) -> LocalId {
        LocalId(n)
    }
    fn call(dest: u32, f: &str, args: &[u32]) -> Instruction {
        Instruction::Assign {
            dest: l(dest),
            value: RValue::Call {
                func: f.to_string(),
                args: args.iter().map(|a| Operand::Local(l(*a))).collect(),
            },
        }
    }
    fn no_user(_: &str) -> bool {
        false
    }

    #[test]
    fn retain_call_retains_arg0() {
        assert_eq!(
            inst_effects(&call(9, "kryos_string_retain_opt", &[3]), &no_user),
            vec![OwnEffect::Retain(l(3)), OwnEffect::ProducePlain(l(9))]
        );
    }

    #[test]
    fn struct_share_is_a_retain() {
        assert_eq!(inst_effects(&call(9, STRUCT_SHARE_FN, &[4]), &no_user)[0], OwnEffect::Retain(l(4)));
    }

    #[test]
    fn release_if_ne_releases_old() {
        assert_eq!(
            inst_effects(&call(9, "kryos_array_release_if_ne", &[1, 2]), &no_user),
            vec![OwnEffect::Read(l(2)), OwnEffect::ReleaseIfNe { old: l(1), new: Some(l(2)) }, OwnEffect::ProducePlain(l(9))]
        );
    }

    #[test]
    fn drop_frees() {
        assert_eq!(inst_effects(&Instruction::Drop { local: l(5) }, &no_user), vec![OwnEffect::Free(l(5))]);
    }

    #[test]
    fn unknown_runtime_call_is_unclassified() {
        assert_eq!(call_class("kryos_frobnicate", false), CallClass::Unknown);
        assert_eq!(
            inst_effects(&call(9, "kryos_frobnicate", &[1]), &no_user),
            vec![OwnEffect::Read(l(1)), OwnEffect::ProduceUnknown(l(9))]
        );
    }

    #[test]
    fn user_fn_result_is_owned() {
        let user = |f: &str| f == "mk";
        assert_eq!(inst_effects(&call(9, "mk", &[]), &user), vec![OwnEffect::ProduceOwned(l(9))]);
    }

    #[test]
    fn use_of_local_aliases() {
        let i = Instruction::Assign { dest: l(2), value: RValue::Use(Operand::Local(l(1))) };
        assert_eq!(inst_effects(&i, &no_user), vec![OwnEffect::Read(l(1)), OwnEffect::ProduceAlias { dest: l(2), src: l(1) }]);
    }

    #[test]
    fn literal_is_owned_and_takes_over_components() {
        let i = Instruction::Assign { dest: l(3), value: RValue::Array(vec![Operand::Local(l(1))]) };
        assert_eq!(
            inst_effects(&i, &no_user),
            vec![OwnEffect::Read(l(1)), OwnEffect::Consume(l(1)), OwnEffect::ProduceOwned(l(3))]
        );
    }

    #[test]
    fn every_lowering_retain_and_release_name_is_classified() {
        for f in [
            "kryos_string_retain_opt",
            "kryos_array_retain_opt",
            "kryos_map_retain_opt",
            "kryos_fn_retain",
            "kryos_map_retain",
            "kryos_array_retain",
            "kryos_string_retain",
            "kryos_arc_retain_i64",
            STRUCT_SHARE_FN,
        ] {
            assert_eq!(call_class(f, false), CallClass::Retain, "{f}");
        }
        for f in [
            "kryos_string_release_if_ne",
            "kryos_array_release_if_ne",
            "kryos_map_release_if_ne",
            "kryos_fn_release_if_ne",
            "kryos_tuple_handle_release_if_ne",
            "kryos_array_typed_release_if_ne",
            "kryos_tuple_box_release_if_ne",
        ] {
            assert_eq!(call_class(f, false), CallClass::ReleaseIfNe, "{f}");
        }
    }
}
