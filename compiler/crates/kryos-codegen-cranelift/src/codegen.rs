//! AOT compilation: MIR -> Cranelift IR -> object file bytes.

use std::collections::{BTreeMap, HashMap, HashSet};

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    types, AbiParam, Function, InstBuilder, MemFlags, Signature, StackSlotData, StackSlotKind,
    Type, UserFuncName,
};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};

use kryos_mir::ir::{
    BasicBlock, Constant, EnumVariantDef, Instruction, LocalId, MirBinOp, MirFunction, MirModule,
    MirType, MirUnOp, Operand, RValue, Terminator,
};

use crate::CodegenError;

// ---------------------------------------------------------------------------
// Codegen options
// ---------------------------------------------------------------------------

/// Options controlling code generation behavior.
#[derive(Debug, Clone, Default)]
pub struct CodegenOptions {
    /// Emit overflow checks for integer add/sub/mul.
    pub checked_arithmetic: bool,
}

// ---------------------------------------------------------------------------
// Type mapping
// ---------------------------------------------------------------------------

/// Convert a MIR type to a Cranelift IR type.
///
/// Compound types (arrays, tuples, structs) and strings are lowered to
/// pointer-sized integers (addresses) because Cranelift is a scalar
/// register-oriented IR - aggregate layout lives in the runtime / linker.
pub fn mir_type_to_cl(ty: &MirType) -> Result<Option<Type>, CodegenError> {
    match ty {
        MirType::I8 | MirType::U8 => Ok(Some(types::I8)),
        MirType::I16 | MirType::U16 => Ok(Some(types::I16)),
        MirType::I32 | MirType::U32 => Ok(Some(types::I32)),
        MirType::I64 | MirType::U64 => Ok(Some(types::I64)),
        MirType::I128 | MirType::U128 => Ok(Some(types::I128)),
        MirType::F32 => Ok(Some(types::F32)),
        MirType::F64 => Ok(Some(types::F64)),
        MirType::Bool => Ok(Some(types::I8)),
        MirType::Char => Ok(Some(types::I32)), // Unicode scalar value
        MirType::Str => Ok(Some(types::I64)),  // pointer to string data
        MirType::Void => Ok(None),
        MirType::Ptr(_) | MirType::Ref { .. } | MirType::Shared(_) => Ok(Some(types::I64)), // pointer
        MirType::Array(_, _)
        | MirType::Tuple(_)
        | MirType::Struct(_)
        | MirType::Enum(_)
        | MirType::Map { .. } => {
            Ok(Some(types::I64)) // pointer to heap/stack allocation
        }
        MirType::Function { .. } => Ok(Some(types::I64)), // function pointer
        MirType::DynTrait(_) => Ok(Some(types::I64)), // fat pointer (packed as i64 pair, or data ptr)
    }
}

/// Get the Cranelift type for a MirType, returning I64 for Void (used in
/// contexts where we must have a concrete type, like local variables that
/// hold call results before we know they're void).
fn mir_type_to_cl_or_i64(ty: &MirType) -> Result<Type, CodegenError> {
    Ok(mir_type_to_cl(ty)?.unwrap_or(types::I64))
}

/// Infer a Cranelift type from a MIR operand when we don't have explicit type info.
fn type_of_operand_hint(operand: &Operand, locals: &[kryos_mir::ir::MirLocal]) -> Type {
    match operand {
        Operand::Local(id) => {
            if let Some(local) = locals.iter().find(|l| l.id == *id) {
                mir_type_to_cl(&local.ty)
                    .ok()
                    .flatten()
                    .unwrap_or(types::I64)
            } else {
                types::I64
            }
        }
        Operand::Constant(c) => match c {
            Constant::Int(_) => types::I64,
            Constant::Float(_) => types::F64,
            Constant::Bool(_) => types::I8,
            Constant::Str(_) => types::I64,
            Constant::None => types::I64,
        },
    }
}

/// `kryos_array_dup`'s element kind for an array of `elem`: 1 retains a
/// str/array/map header, 4 a struct or enum box (`kryos_struct_retain`), 2 an
/// arc box (a closure, `Shared`); 0 copies the buffer only. The array drop
/// releases every one of those element types (a closure through
/// `kryos_arc_release`), so a dup that skips them leaves two arrays owning
/// one reference. As `array_elem_dup_kind` in kryos-mir.
fn array_dup_kind(elem: &MirType) -> i64 {
    match elem {
        MirType::Str | MirType::Array(_, _) | MirType::Map { .. } => 1,
        MirType::Struct(_) | MirType::Enum(_) => 4,
        MirType::Function { .. } | MirType::Shared(_) => 2,
        // A tuple element is a refcounted KryosArray here (kind 1), released
        // by the array drop when it is one the drop handles.
        MirType::Tuple(_) if kryos_mir::ir::tuple_array_elem_releasable(elem) => 1,
        _ => 0,
    }
}

/// `kryos_tuple_release`'s element kinds for a tuple type (4 bits per element:
/// 1 str, 2 array, 3 map, 4 shared arc, 0 anything the release leaves alone).
fn tuple_release_kinds(tes: &[MirType]) -> i64 {
    tes.iter().take(16).enumerate().fold(0i64, |acc, (k, t)| {
        let kind = match t {
            MirType::Str => 1,
            // An array of str / arrays / maps releases its elements too.
            MirType::Array(e, _) => match e.as_ref() {
                MirType::Str => 5,
                MirType::Array(_, _) => 6,
                MirType::Map { .. } => 7,
                _ => 2,
            },
            MirType::Map { .. } => 3,
            MirType::Shared(_) => 4,
            _ => 0,
        };
        acc | (kind << (k * 4))
    })
}

/// MIR names a tuple-array dup with `TUPLE_ELEM_DUP_KIND` (it cannot know a
/// backend's tuple representation); Cranelift's tuple is a refcounted array,
/// dup kind 1.
fn remap_tuple_dup_kind(func: &str, args: &[Operand]) -> Option<Vec<Operand>> {
    if func == "kryos_array_dup"
        && args.len() == 2
        && matches!(&args[1], Operand::Constant(Constant::Int(k)) if *k == kryos_mir::ir::TUPLE_ELEM_DUP_KIND)
    {
        return Some(vec![args[0].clone(), Operand::Constant(Constant::Int(1))]);
    }
    if func == "kryos_array_concat_owned"
        && args.len() == 3
        && matches!(&args[2], Operand::Constant(Constant::Int(k)) if *k == kryos_mir::ir::TUPLE_ELEM_DUP_KIND)
    {
        return Some(vec![args[0].clone(), args[1].clone(), Operand::Constant(Constant::Int(1))]);
    }
    None
}

/// Returns true if a type is a floating-point type.
fn is_float_type(ty: Type) -> bool {
    ty == types::F32 || ty == types::F64
}

/// Returns true if the MIR operand has string type.
fn is_string_operand(operand: &Operand, locals: &[kryos_mir::ir::MirLocal]) -> bool {
    match operand {
        Operand::Local(id) => locals
            .iter()
            .find(|l| l.id == *id)
            .is_some_and(|l| l.ty == kryos_mir::ir::MirType::Str),
        Operand::Constant(Constant::Str(_)) => true,
        _ => false,
    }
}

/// Element type of an array-typed MIR operand, when statically known.
fn mir_operand_type<'a>(
    operand: &Operand,
    locals: &'a [kryos_mir::ir::MirLocal],
) -> Option<&'a kryos_mir::ir::MirType> {
    match operand {
        Operand::Local(id) => locals.iter().find(|l| l.id == *id).map(|l| &l.ty),
        _ => None,
    }
}

fn array_elem_type<'a>(
    operand: &Operand,
    locals: &'a [kryos_mir::ir::MirLocal],
) -> Option<&'a kryos_mir::ir::MirType> {
    match operand {
        Operand::Local(id) => locals
            .iter()
            .find(|l| l.id == *id)
            .and_then(|l| match &l.ty {
                kryos_mir::ir::MirType::Array(elem, _) => Some(elem.as_ref()),
                _ => None,
            }),
        _ => None,
    }
}

/// Returns true if the MIR operand has bool type.
fn is_bool_operand(operand: &Operand, locals: &[kryos_mir::ir::MirLocal]) -> bool {
    match operand {
        Operand::Local(id) => locals
            .iter()
            .find(|l| l.id == *id)
            .is_some_and(|l| l.ty == kryos_mir::ir::MirType::Bool),
        Operand::Constant(Constant::Bool(_)) => true,
        _ => false,
    }
}

/// Returns true if the MIR operand has a float type.
fn is_float_operand(operand: &Operand, locals: &[kryos_mir::ir::MirLocal]) -> bool {
    match operand {
        Operand::Local(id) => locals.iter().find(|l| l.id == *id).is_some_and(|l| {
            matches!(
                l.ty,
                kryos_mir::ir::MirType::F32 | kryos_mir::ir::MirType::F64
            )
        }),
        Operand::Constant(Constant::Float(_)) => true,
        _ => false,
    }
}

/// True when the operand is an unsigned-integer-typed local. Used to choose
/// zero- vs sign-extension when widening narrow ints to i64.
fn is_unsigned_mir_type(ty: &kryos_mir::ir::MirType) -> bool {
    matches!(
        ty,
        kryos_mir::ir::MirType::U8
            | kryos_mir::ir::MirType::U16
            | kryos_mir::ir::MirType::U32
            | kryos_mir::ir::MirType::U64
            | kryos_mir::ir::MirType::U128
    )
}

fn is_unsigned_operand(operand: &Operand, locals: &[kryos_mir::ir::MirLocal]) -> bool {
    match operand {
        Operand::Local(id) => locals
            .iter()
            .find(|l| l.id == *id)
            .is_some_and(|l| is_unsigned_mir_type(&l.ty)),
        _ => false,
    }
}

/// Returns the type name string for a MIR operand, used by `type_of()`.
/// Covers all MIR types so that `type_of` can be fully resolved at compile time.
fn mir_type_name_of_operand(operand: &Operand, locals: &[kryos_mir::ir::MirLocal]) -> &'static str {
    match operand {
        Operand::Local(id) => {
            if let Some(local) = locals.iter().find(|l| l.id == *id) {
                mir_type_name(&local.ty)
            } else {
                "i64"
            }
        }
        Operand::Constant(c) => match c {
            Constant::Int(_) => "i64",
            Constant::Float(_) => "f64",
            Constant::Bool(_) => "bool",
            Constant::Str(_) => "str",
            Constant::None => "void",
        },
    }
}

/// Maps a MIR type to its Kryos type name string.
fn mir_type_name(ty: &kryos_mir::ir::MirType) -> &'static str {
    use kryos_mir::ir::MirType;
    match ty {
        MirType::I8 => "i8",
        MirType::I16 => "i16",
        MirType::I32 => "i32",
        MirType::I64 => "i64",
        MirType::I128 => "i128",
        MirType::U8 => "u8",
        MirType::U16 => "u16",
        MirType::U32 => "u32",
        MirType::U64 => "u64",
        MirType::U128 => "u128",
        MirType::F32 => "f32",
        MirType::F64 => "f64",
        MirType::Bool => "bool",
        MirType::Char => "char",
        MirType::Str => "str",
        MirType::Void => "void",
        MirType::Ptr(_) => "ptr",
        MirType::Ref { .. } => "ref",
        MirType::Shared(_) => "shared",
        MirType::Array(_, _) => "array",
        MirType::Tuple(_) => "tuple",
        MirType::Struct(_) => "struct",
        MirType::Enum(_) => "enum",
        MirType::Function { .. } => "fn",
        MirType::DynTrait(_) => "dyn",
        MirType::Map { .. } => "map",
    }
}

// ---------------------------------------------------------------------------
// Struct layout computation
// ---------------------------------------------------------------------------

/// Computed memory layout for a struct type.
struct StructLayout {
    /// Total size of the struct in bytes.
    total_size: u32,
    /// Per-field: (field_name, byte_offset, cranelift_type).
    field_offsets: Vec<(String, u32, Type)>,
}

/// Compute the memory layout for a struct given its ordered field definitions.
/// Fields are naturally aligned (aligned to their own size).
fn compute_struct_layout(fields: &[(String, MirType)]) -> Result<StructLayout, CodegenError> {
    let mut offset = 0u32;
    let mut field_offsets = Vec::new();
    for (name, ty) in fields {
        let cl_ty = mir_type_to_cl(ty)?.unwrap_or(types::I64);
        let size = cl_ty.bytes();
        // Natural alignment: align to the field's own size.
        let align = size;
        if align > 0 {
            offset = (offset + align - 1) & !(align - 1);
        }
        field_offsets.push((name.clone(), offset, cl_ty));
        offset += size;
    }
    Ok(StructLayout {
        total_size: offset,
        field_offsets,
    })
}

// ---------------------------------------------------------------------------
// AOT entry point
// ---------------------------------------------------------------------------

/// Compile a MIR module into object file bytes (ELF / COFF / Mach-O).
pub fn compile_module(module: &MirModule) -> Result<Vec<u8>, CodegenError> {
    compile_module_with_options(module, &CodegenOptions::default())
}

/// Compile a MIR module with explicit codegen options.
pub fn compile_module_with_options(
    module: &MirModule,
    options: &CodegenOptions,
) -> Result<Vec<u8>, CodegenError> {
    // Build ISA for the host.
    let mut flag_builder = settings::builder();
    flag_builder
        .set("opt_level", "speed")
        .map_err(|e| CodegenError::Target(e.to_string()))?;
    flag_builder
        .set("is_pic", "true")
        .map_err(|e| CodegenError::Target(e.to_string()))?;
    // Enable Cranelift's IR verifier so any malformed function emitted by
    // the MIR-to-CL translation is caught at compile time rather than
    // producing silently-wrong machine code. Cheap relative to AOT compile
    // time and catches the class of bugs that produce nondeterministic
    // stage-1 segfaults.
    let _ = flag_builder.set("enable_verifier", "true");

    let isa_builder =
        cranelift_native::builder().map_err(|e| CodegenError::Target(e.to_string()))?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| CodegenError::Target(e.to_string()))?;

    let mut object_module = ObjectModule::new(
        ObjectBuilder::new(
            isa,
            "kryos_module",
            cranelift_module::default_libcall_names(),
        )
        .map_err(|e: cranelift_module::ModuleError| CodegenError::Module(e))?,
    );

    let mut fb_ctx = FunctionBuilderContext::new();

    // First pass: declare all functions so we can reference them.
    //
    // Special handling for `main`: if the user's main returns void, we rename
    // it to `_kryos_main` and later emit a C-compatible `main` wrapper that
    // calls it and returns 0.  This satisfies the linker expectation that
    // `main` has signature `() -> i32`.
    let mut func_ids: HashMap<String, FuncId> = HashMap::new();
    let mut needs_main_wrapper = false;

    // Names of user-defined Kryos functions (including those merged in from
    // imported modules). When a user-defined function shadows a builtin name
    // (e.g. std::io defines `fn print(msg: str) -> i64`), we skip declaring
    // the C-level builtin import for that name so the user fn wins.
    let mut user_func_ids: HashMap<String, cranelift_module::FuncId> = HashMap::new();
    let user_func_names: HashSet<String> = module
        .functions
        .iter()
        .map(|f| f.name.clone())
        .collect();

    for mir_func in &module.functions {
        let sig = build_signature(mir_func, object_module.isa().default_call_conv());

        if mir_func.name == "main" {
            // Declare the user's main under an internal name. The exported
            // `int main()` C-runtime entry point is the wrapper synthesised
            // below - it calls `_kryos_main`, ignores any user return value,
            // runs `kryos_spawn_wait_all`, and returns `0i32`.
            //
            // Both `fn main()` (void) and `fn main() -> i64` route through
            // the same wrapper. Previously only the void form did, and a
            // user `fn main() -> i64` ended up declared as `Linkage::Local`
            // with the bare name `main`, which collided with the C
            // runtime's expected entry-point symbol at link time:
            //   error LNK2019: unresolved external symbol main
            // (the test build_cache_roundtrip_with_cli in v2.8.0 used
            //  `fn main() -> i64 { return 7 }` and exercised this path).
            let func_id = object_module.declare_function("_kryos_main", Linkage::Local, &sig)?;
            func_ids.insert(mir_func.name.clone(), func_id);
            needs_main_wrapper = true;
        } else {
            // User-defined functions are declared as Local (not Export) so they
            // do NOT collide with libc/POSIX symbols of the same name (e.g. a
            // user-level `bind`, `read`, `write`, `open`, `close` would
            // otherwise be resolved via dlsym to libc's version inside the JIT,
            // which causes silent stack overflows or segfaults).
            //
            // KRYOS_EXPORT_USER_FNS=1 overrides this for multi-`.obj` self-host
            // builds, where cross-module symbol resolution is required (e.g.
            // building each self-host/*.kry separately and linking them into
            // a stage-2 binary). Set only when you control the link line and
            // can avoid libc name collisions.
            let user_linkage = if std::env::var_os("KRYOS_EXPORT_USER_FNS").is_some() {
                Linkage::Export
            } else {
                Linkage::Local
            };
            let func_id = object_module.declare_function(&mir_func.name, user_linkage, &sig)?;
            func_ids.insert(mir_func.name.clone(), func_id);
            user_func_ids.insert(mir_func.name.clone(), func_id);
        }
    }

    // ---------------------------------------------------------------------
    // Async poll-wrapper declarations.
    //
    // For every `async fn F`, declare an exported `__kryos_poll_F` with the
    // Kryos runtime poll ABI:
    //   extern "C" fn(*mut u8) -> i32   ; KRYOS_PENDING=0 / KRYOS_READY=1
    //
    // The body (synthesised below) reads params back out of the state
    // struct, calls the original fn synchronously, stores the result into
    // the state struct's `result` field, marks state = -1 (done), and
    // returns KRYOS_READY. This makes async fns runnable end-to-end via
    // kryos_async_block_on while preserving today's semantics (await is
    // still a direct call; the wrapper is just glue to the executor).
    //
    // Names match kryos_mir::async_lower::poll_fn_name_for so the rest of
    // the toolchain stays in lock-step.
    // ---------------------------------------------------------------------
    let mut async_poll_ids: HashMap<String, FuncId> = HashMap::new();
    {
        let call_conv = object_module.isa().default_call_conv();
        for mir_func in &module.functions {
            if !mir_func.attributes.is_async {
                continue;
            }
            let poll_name = kryos_mir::async_lower::poll_fn_name_for(&mir_func.name);
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // state pointer (as i64)
            sig.returns.push(AbiParam::new(types::I32)); // KryosPoll discriminant
            let id = object_module.declare_function(&poll_name, Linkage::Export, &sig)?;
            async_poll_ids.insert(mir_func.name.clone(), id);
            func_ids.insert(poll_name, id);
        }
    }

    // -----------------------------------------------------------------------
    // Closure env-wrapper (thunk) generation
    // -----------------------------------------------------------------------
    // Scan all MIR functions for RValue::Closure to collect info about which
    // functions are used as closure values and how many captures they have.
    // For each, we generate a thunk `{name}_env(env, user_args...) -> i64`
    // that unpacks captures from the env pointer and calls the original.
    // This gives ALL function values a uniform env-based calling convention:
    //   env layout: [thunk_fn_ptr, cap0, cap1, ...]
    //   CallIndirect: load fn from env[0], call fn(env, user_args...)
    let mir_func_map: HashMap<&str, &MirFunction> = module
        .functions
        .iter()
        .map(|f| (f.name.as_str(), f))
        .collect();

    // Maps func_name -> (num_captures, user_param_count, capture_types).
    // capture_types tracks the MIR type of each capture so we can generate
    // a dropper function that frees heap-allocated captures when the closure
    // env's ARC ref count reaches zero.
    // Step 48 (overnight): BTreeMap for deterministic iteration order.
    // HashMap's randomized hash seed produced non-deterministic emit order
    // across builds, breaking reproducible-build hygiene for stage-1.
    // 4th tuple field: env-slot index (among captures) whose value must be
    // refreshed with the call's return value, copied from `MirFunction::
    // attributes.mutated_capture_slot` (kryos-mir/src/lower.rs). This is
    // what makes a mutating counter/accumulator closure's state persist
    // across calls instead of resetting to the initial capture value every
    // time -- see the thunk-body loop below.
    // 5th tuple field: `needs_capture_lock` from `MirFunction::attributes`
    // (kryos-mir/src/lower.rs), set whenever this closure has ANY mutated
    // capture. LEDGER item 7b: the closure's env allocation is SHARED (not
    // snapshotted) across `spawn`-ed threads via `kryos_arc_retain`, so
    // concurrent calls through the same env race on the unlocked persisted-
    // capture load-mutate-store. When true, the thunk body loop below wraps
    // the underlying-function call with `kryos_mutex_lock`/`unlock` on a
    // lock word stored in one extra env slot (see the env-alloc site in
    // `RValue::Closure` codegen).
    #[allow(clippy::type_complexity)]
    let mut closure_info: BTreeMap<String, (usize, usize, Vec<Option<MirType>>, Option<u32>, bool)> =
        BTreeMap::new();
    for mir_func in &module.functions {
        for bb in &mir_func.blocks {
            for inst in &bb.instructions {
                if let Instruction::Assign {
                    value:
                        RValue::Closure {
                            func_name,
                            captures,
                        },
                    ..
                } = inst
                {
                    if !closure_info.contains_key(func_name.as_str()) {
                        let (user_params, mutated_slot, needs_lock) =
                            if let Some(f) = mir_func_map.get(func_name.as_str()) {
                                (
                                    f.params.len().saturating_sub(captures.len()),
                                    f.attributes.mutated_capture_slot,
                                    f.attributes.needs_capture_lock,
                                )
                            } else {
                                (0, None, false)
                            };
                        let cap_types: Vec<Option<MirType>> = captures
                            .iter()
                            .map(|cap| match cap {
                                Operand::Local(id) => mir_func
                                    .locals
                                    .iter()
                                    .find(|l| l.id == *id)
                                    .map(|l| l.ty.clone()),
                                _ => None,
                            })
                            .collect();
                        closure_info.insert(
                            func_name.clone(),
                            (captures.len(), user_params, cap_types, mutated_slot, needs_lock),
                        );
                    }
                }
            }
        }
    }

    // LEDGER item 7b: func names (of closures' OWN underlying functions)
    // whose env allocation needs the extra lock-word slot -- consulted by
    // `RValue::Closure` codegen (env alloc) via `FuncTranslator::
    // closure_needs_lock` during the per-function translate loop below.
    let closure_needs_lock_set: HashSet<String> = closure_info
        .iter()
        .filter(|(_, (_, _, _, _, needs_lock))| *needs_lock)
        .map(|(name, _)| name.clone())
        .collect();

    // Declare thunk functions in the module.
    let mut thunk_ids: HashMap<String, FuncId> = HashMap::new();
    {
        let call_conv = object_module.isa().default_call_conv();
        for (func_name, (_, user_param_count, _, _, _)) in &closure_info {
            let env_thunk_name = format!("{func_name}_env");
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // env pointer
            for _ in 0..*user_param_count {
                sig.params.push(AbiParam::new(types::I64));
            }
            sig.returns.push(AbiParam::new(types::I64));
            let id = object_module.declare_function(&env_thunk_name, Linkage::Export, &sig)?;
            thunk_ids.insert(func_name.clone(), id);
            func_ids.insert(env_thunk_name, id);
        }
    }

    // Declare dropper functions for closures with heap-typed captures.
    // When ARC ref count reaches 0, the dropper frees each captured value.
    let mut dropper_ids: HashMap<String, FuncId> = HashMap::new();
    {
        let call_conv = object_module.isa().default_call_conv();
        for (func_name, (_, _, cap_types, _, _)) in &closure_info {
            // (Map and Tuple captures need a dropper too: a closure capturing
            // only a map or a tuple got none and leaked it.)
            let has_heap_caps = cap_types.iter().any(|ct| {
                matches!(
                    ct,
                    Some(MirType::Str)
                        | Some(MirType::Array(_, _))
                        | Some(MirType::Function { .. })
                        | Some(MirType::Shared(_))
                        | Some(MirType::DynTrait(_))
                        | Some(MirType::Struct(_))
                        | Some(MirType::Enum(_))
                        | Some(MirType::Map { .. })
                        | Some(MirType::Tuple(_))
                )
            });
            if has_heap_caps {
                let dropper_name = format!("{func_name}_drop");
                let mut sig = Signature::new(call_conv);
                sig.params.push(AbiParam::new(types::I64)); // env ptr
                let id = object_module.declare_function(&dropper_name, Linkage::Local, &sig)?;
                dropper_ids.insert(func_name.clone(), id);
                func_ids.insert(dropper_name, id);
            }
        }
    }

    // Declare named drop helpers for struct/enum types with heap-owning fields.
    // These break compile-time recursion when array elements are structs/enums
    // that themselves contain heap fields (e.g. strings inside structs inside arrays).
    let mut type_drop_ids: HashMap<String, FuncId> = HashMap::new();
    // (wrapper, body) pairs for types that can reach themselves: the wrapper is
    // the `__kryos_drop_<T>` every caller uses and runs the body through the
    // runtime's worklist (`kryos_drop_call`), so no chain drops recursively.
    let mut drop_wrappers: Vec<(FuncId, FuncId)> = Vec::new();
    let rec_drop_types = kryos_mir::ir::recursive_drop_types(&module.struct_defs, &module.enum_defs);
    let mut arc_drop_ids: Vec<(String, FuncId)> = Vec::new();
    let mut map_tuple_drop_ids: Vec<(MirType, FuncId)> = Vec::new();
    let mut arc_typed_drop_ids: Vec<(MirType, FuncId)> = Vec::new();
    {
        let call_conv = object_module.isa().default_call_conv();
        let has_heap_fields = |fields: &[(String, MirType)]| -> bool {
            fields.iter().any(|(_, ty)| {
                matches!(
                    ty,
                    MirType::Str
                        | MirType::Array(_, _)
                        | MirType::Struct(_)
                        | MirType::Function { .. }
                        | MirType::Enum(_)
                        | MirType::Shared(_)
                        | MirType::DynTrait(_)
                        | MirType::Tuple(_)
                        // A map field needs the helper too: without one an
                        // array element / `shared` box / map value of the
                        // struct was freed with a bare `kryos_free` and the
                        // map leaked (1.4.1 verifier round 5).
                        | MirType::Map { .. }
                )
            })
        };
        for (name, fields) in &module.struct_defs {
            if name != "Map" && has_heap_fields(fields) {
                let drop_name = format!("__kryos_drop_{name}");
                let mut sig = Signature::new(call_conv);
                sig.params.push(AbiParam::new(types::I64)); // struct ptr
                if rec_drop_types.contains(name) {
                    let bid = object_module.declare_function(
                        &format!("__kryos_dropb_{name}"),
                        Linkage::Local,
                        &sig,
                    )?;
                    let wid = object_module.declare_function(&drop_name, Linkage::Local, &sig)?;
                    type_drop_ids.insert(name.clone(), bid);
                    drop_wrappers.push((wid, bid));
                    func_ids.insert(drop_name, wid);
                } else {
                    let id = object_module.declare_function(&drop_name, Linkage::Local, &sig)?;
                    type_drop_ids.insert(name.clone(), id);
                    func_ids.insert(drop_name, id);
                }
            }
        }
        for (name, variants) in &module.enum_defs {
            let has_droppable = variants.iter().any(|v| {
                v.fields.iter().any(|f| {
                    matches!(
                        f,
                        MirType::Str
                            | MirType::Array(_, _)
                            | MirType::Struct(_)
                            | MirType::Function { .. }
                            | MirType::Enum(_)
                            | MirType::Shared(_)
                            | MirType::Tuple(_)
                            | MirType::Map { .. }
                    )
                })
            });
            if has_droppable {
                let drop_name = format!("__kryos_drop_{name}");
                let mut sig = Signature::new(call_conv);
                sig.params.push(AbiParam::new(types::I64)); // enum ptr
                if rec_drop_types.contains(name) {
                    let bid = object_module.declare_function(
                        &format!("__kryos_dropb_{name}"),
                        Linkage::Local,
                        &sig,
                    )?;
                    let wid = object_module.declare_function(&drop_name, Linkage::Local, &sig)?;
                    type_drop_ids.insert(name.clone(), bid);
                    drop_wrappers.push((wid, bid));
                    func_ids.insert(drop_name, wid);
                } else {
                    let id = object_module.declare_function(&drop_name, Linkage::Local, &sig)?;
                    type_drop_ids.insert(name.clone(), id);
                    func_ids.insert(drop_name, id);
                }
            }
        }
        // `shared T` over a struct/enum: the arc block holds ONE pointer to
        // the box of T. Its drop function (set at the `arc_alloc`, run when the
        // last reference is released) releases that box through the drop
        // helper of T -- without it a released arc never freed its contents
        // and every value linked through `shared` leaked (LEDGER item 137).
        // @copy structs are never boxed this way and keep no drop function.
        let mut names: Vec<&String> = module
            .struct_defs
            .keys()
            .filter(|n| n.as_str() != "Map" && !module.copy_structs.contains(n.as_str()))
            .chain(module.enum_defs.keys())
            .collect();
        names.sort();
        for name in names {
            let thunk_name = format!("__kryos_arc_drop_{name}");
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // arc user ptr
            let id = object_module.declare_function(&thunk_name, Linkage::Local, &sig)?;
            arc_drop_ids.push((name.clone(), id));
            func_ids.insert(thunk_name, id);
        }
        // A map whose tuple values hold an element the flat
        // `kryos_map_free_tuple_values` kinds cannot name (an enum, a struct, a
        // closure, ...): one typed value-drop helper per such tuple type, for
        // `kryos_map_free_with` (1.4.1: those values leaked with the map).
        let mut tys: Vec<MirType> = Vec::new();
        for f in &module.functions {
            f.locals.iter().for_each(|l| kryos_mir::ir::collect_map_tuple_values(&l.ty, &mut tys));
        }
        for fields in module.struct_defs.values() {
            fields.iter().for_each(|(_, t)| kryos_mir::ir::collect_map_tuple_values(t, &mut tys));
        }
        for vs in module.enum_defs.values() {
            vs.iter().for_each(|v| v.fields.iter().for_each(|t| kryos_mir::ir::collect_map_tuple_values(t, &mut tys)));
        }
        let mut named: Vec<(String, MirType)> = tys
            .into_iter()
            .filter(|t| map_tuple_value_needs_typed_drop(t) || kryos_mir::ir::map_value_map_needs_typed_drop(t))
            .map(|t| (kryos_mir::ir::mapval_tuple_drop_name(&t), t))
            .collect();
        named.sort_by(|a, b| a.0.cmp(&b.0));
        named.dedup_by(|a, b| a.0 == b.0);
        for (name, t) in named {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // tuple handle
            let id = object_module.declare_function(&name, Linkage::Local, &sig)?;
            func_ids.insert(name, id);
            map_tuple_drop_ids.push((t, id));
        }
        // A `shared` array / map payload whose elements own memory
        // (`kryos_mir::ir::arc_payload_typed_drop`): one typed drop per
        // payload type an `arc_alloc` stores, registered as the arc's drop.
        let mut payloads: Vec<(String, MirType)> = Vec::new();
        for f in &module.functions {
            for b in &f.blocks {
                for inst in &b.instructions {
                    let Instruction::Assign { value: RValue::ArcAlloc { inner: Operand::Local(id) }, .. } = inst else {
                        continue;
                    };
                    let Some(t) = f.locals.iter().find(|l| l.id == *id).map(|l| &l.ty) else { continue };
                    if let Some(name) = kryos_mir::ir::arc_payload_typed_drop(t) {
                        if !payloads.iter().any(|(n, _)| *n == name) {
                            payloads.push((name, t.clone()));
                        }
                    }
                }
            }
        }
        payloads.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, t) in payloads {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // arc user ptr
            let id = object_module.declare_function(&name, Linkage::Local, &sig)?;
            func_ids.insert(name, id);
            arc_typed_drop_ids.push((t, id));
        }
    }

    // Pre-declare runtime functions needed by clone helper bodies.
    {
        let call_conv = object_module.isa().default_call_conv();
        let calloc_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            sig
        };
        let one_in_one_out = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            sig
        };
        if !func_ids.contains_key("calloc") {
            let id = object_module.declare_function("calloc", Linkage::Import, &calloc_sig)?;
            func_ids.insert("calloc".to_string(), id);
        }
        // Struct/enum BOXES must come from `kryos_calloc`, never libc `calloc`.
        // `kryos_calloc` reserves a HEADER (16 bytes) in front of the payload:
        // word 0 is the pool size-class tag, word 1 is the EXTRA-owner count
        // that `kryos_struct_retain` bumps and that `kryos_struct_release_shared`
        // and `kryos_free` read at `ptr - 8`. A box from libc `calloc` has no
        // such header, so the generated `__kryos_drop_<T>` preamble reads 8
        // bytes BEFORE the allocation and the matching free lands on a bogus
        // block base - glibc then reports "corrupted size vs. prev_size" or
        // "double free or corruption" at teardown. The LLVM backend has always
        // used `kryos_calloc` here; this keeps the two backends on one layout.
        if !func_ids.contains_key("kryos_calloc") {
            let id = object_module.declare_function("kryos_calloc", Linkage::Import, &calloc_sig)?;
            func_ids.insert("kryos_calloc".to_string(), id);
        }
        // `kryos_free` MUST be declared here, at the earliest declaration point,
        // and with its true void signature. `ensure_func_ref_with_args` falls
        // back to a generic `(i64, ...) -> i64` signature for names it has never
        // seen, and Cranelift rejects a later void re-declaration of the same
        // symbol ("signature ... is incompatible with previous declaration").
        // Declaring it up front means every call site - helper bodies, thunks,
        // droppers, and translated functions - resolves the same FuncId.
        if !func_ids.contains_key("kryos_free") {
            let mut void_sig = Signature::new(object_module.isa().default_call_conv());
            void_sig.params.push(AbiParam::new(types::I64));
            let id = object_module.declare_function("kryos_free", Linkage::Import, &void_sig)?;
            func_ids.insert("kryos_free".to_string(), id);
        }
        for name in ["kryos_string_clone", "kryos_array_clone", "kryos_map_clone"] {
            if !func_ids.contains_key(name) {
                let id = object_module.declare_function(name, Linkage::Import, &one_in_one_out)?;
                func_ids.insert(name.to_string(), id);
            }
        }
        // Ownership check used at the top of every generated `__kryos_drop_<T>`:
        // the helper frees the struct's FIELDS before the box, so a shared
        // struct must bail BEFORE that or two owners each free the same
        // str/array fields.
        if !func_ids.contains_key("kryos_struct_release_shared") {
            let id = object_module.declare_function(
                "kryos_struct_release_shared",
                Linkage::Import,
                &one_in_one_out,
            )?;
            func_ids.insert("kryos_struct_release_shared".to_string(), id);
        }
        // kryos_array_clone_deep(arr, elem_clone_fn) -> arr
        // Per-element deep clone moved into the runtime: takes the array
        // and a (i64) -> i64 clone function pointer (same shape as
        // kryos_string_clone / __kryos_clone_<N>). Replaces the codegen-
        // emitted loops in emit_array_str_deep_clone / emit_array_struct_deep_clone
        // - one call instead of an inline loop, reduces heap pressure.
        let two_in_one_out = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            sig
        };
        if !func_ids.contains_key("kryos_array_clone_deep") {
            let id = object_module.declare_function(
                "kryos_array_clone_deep",
                Linkage::Import,
                &two_in_one_out,
            )?;
            func_ids.insert("kryos_array_clone_deep".to_string(), id);
        }
    }

    // ISOLATION-TEST: declare __kryos_clone_<Name> for @copy structs with heap
    // fields. Body emission below.
    let mut type_clone_ids: HashMap<String, FuncId> = HashMap::new();
    {
        let call_conv = object_module.isa().default_call_conv();
        let has_heap_fields = |fields: &[(String, MirType)]| -> bool {
            fields.iter().any(|(_, ty)| {
                matches!(
                    ty,
                    MirType::Str
                        | MirType::Array(_, _)
                        | MirType::Struct(_)
                        | MirType::Function { .. }
                        | MirType::Enum(_)
                        | MirType::Shared(_)
                        | MirType::DynTrait(_)
                        | MirType::Map { .. }
                )
            })
        };
        for (name, fields) in &module.struct_defs {
            if name != "Map"
                && module.copy_structs.contains(name)
                && has_heap_fields(fields)
            {
                let clone_name = format!("__kryos_clone_{name}");
                let mut sig = Signature::new(call_conv);
                sig.params.push(AbiParam::new(types::I64));
                sig.returns.push(AbiParam::new(types::I64));
                // Linkage::Export, not Local. Linkage::Local on a function whose
                // return value is immediately stored across the call boundary
                // triggers a Cranelift IR materialization bug that segfaults
                // stage-1 at runtime. Diagnosed in shift 2: an identical pattern
                // calling Linkage::Import kryos_string_clone works fine; only the
                // Local variant crashes. Export sidesteps the issue.
                let id = object_module.declare_function(&clone_name, Linkage::Export, &sig)?;
                type_clone_ids.insert(name.clone(), id);
                func_ids.insert(clone_name, id);
            }
        }
    }

    // Declare and define ARC runtime stub functions.
    // These are no-op stubs until a proper runtime library is linked.
    // We define them locally so the linker doesn't require an external runtime.
    let call_conv = object_module.isa().default_call_conv();
    let arc_retain_sig = {
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64));
        sig
    };
    let arc_release_sig = arc_retain_sig.clone();
    let arc_set_drop_sig = {
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64)); // ptr
        sig.params.push(AbiParam::new(types::I64)); // drop_fn (fn ptr as i64)
        sig
    };
    let arc_alloc_sig = {
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        sig
    };

    // Import ARC runtime functions from libkryos_rt (i64 wrappers).
    let arc_retain_id =
        object_module.declare_function("kryos_arc_retain_i64", Linkage::Import, &arc_retain_sig)?;
    let arc_release_id = object_module.declare_function(
        "kryos_arc_release_i64",
        Linkage::Import,
        &arc_release_sig,
    )?;
    let arc_alloc_id =
        object_module.declare_function("kryos_arc_alloc_i64", Linkage::Import, &arc_alloc_sig)?;
    let arc_set_drop_id = object_module.declare_function(
        "kryos_arc_set_drop_i64",
        Linkage::Import,
        &arc_set_drop_sig,
    )?;

    func_ids.insert("kryos_arc_retain".to_string(), arc_retain_id);
    func_ids.insert("kryos_arc_release".to_string(), arc_release_id);
    func_ids.insert("kryos_arc_set_drop".to_string(), arc_set_drop_id);
    func_ids.insert("kryos_arc_alloc".to_string(), arc_alloc_id);
    func_ids.insert("kryos_arc_alloc_i64".to_string(), arc_alloc_id);

    // Declare C `puts` for println support.
    // println("...") in Kryos MIR maps to a call to C puts(const char*).
    let puts_sig = {
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64)); // const char* string pointer
        sig.returns.push(AbiParam::new(types::I32)); // int return
        sig
    };
    let puts_id = object_module.declare_function("puts", Linkage::Import, &puts_sig)?;
    if !user_func_names.contains("println") {
        func_ids.insert("println".to_string(), puts_id);
    }

    // Declare C `printf` for print support (no newline).
    // print("...") in Kryos MIR maps to a call to C printf(const char*).
    let printf_sig = {
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64)); // const char* format/string pointer
        sig.returns.push(AbiParam::new(types::I32)); // int return
        sig
    };
    let printf_id = object_module.declare_function("printf", Linkage::Import, &printf_sig)?;
    if !user_func_names.contains("print") {
        func_ids.insert("print".to_string(), printf_id);
    }
    // Suppress unused-warning when user redefines print.
    let _ = printf_id;

    // Declare fputs and fputc for stderr output (used by eprintln).
    let fputs_sig = {
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64)); // const char*
        sig.params.push(AbiParam::new(types::I64)); // FILE*
        sig.returns.push(AbiParam::new(types::I32));
        sig
    };
    let fputs_id = object_module.declare_function("fputs", Linkage::Import, &fputs_sig)?;

    let fputc_sig = {
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I32)); // int char
        sig.params.push(AbiParam::new(types::I64)); // FILE*
        sig.returns.push(AbiParam::new(types::I32));
        sig
    };
    let fputc_id = object_module.declare_function("fputc", Linkage::Import, &fputc_sig)?;

    // Define kryos_eprintln: writes message to stderr with trailing newline.
    let eprintln_sig = {
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64)); // const char* message
        sig
    };
    let eprintln_id =
        object_module.declare_function("kryos_eprintln", Linkage::Local, &eprintln_sig)?;
    if !user_func_names.contains("eprintln") {
        func_ids.insert("eprintln".to_string(), eprintln_id);
    }
    {
        let mut ep_fn = Function::with_name_signature(
            UserFuncName::user(0, eprintln_id.as_u32()),
            eprintln_sig.clone(),
        );
        {
            let mut builder = FunctionBuilder::new(&mut ep_fn, &mut fb_ctx);
            let block = builder.create_block();
            builder.append_block_params_for_function_params(block);
            builder.switch_to_block(block);
            builder.seal_block(block);

            let msg = builder.block_params(block)[0];

            // Get stderr FILE* - platform-specific.
            let stderr_ptr = if cfg!(target_os = "windows") {
                // Windows UCRT: __acrt_iob_func(2) returns FILE* for stderr.
                let iob_sig = {
                    let mut sig = Signature::new(call_conv);
                    sig.params.push(AbiParam::new(types::I32));
                    sig.returns.push(AbiParam::new(types::I64));
                    sig
                };
                let iob_id =
                    object_module.declare_function("__acrt_iob_func", Linkage::Import, &iob_sig)?;
                let iob_ref = object_module.declare_func_in_func(iob_id, builder.func);
                let two = builder.ins().iconst(types::I32, 2);
                let call = builder.ins().call(iob_ref, &[two]);
                builder.inst_results(call)[0]
            } else {
                // Unix: load from the extern FILE* global. Darwin exports it
                // as `__stderrp` (`stderr` is a macro there); glibc exports
                // `stderr` directly. Referencing "stderr" on macOS fails to
                // link: "_stderr undefined, referenced from _kryos_eprintln".
                let stderr_sym = if cfg!(target_os = "macos") {
                    "__stderrp"
                } else {
                    "stderr"
                };
                let stderr_data_id =
                    object_module.declare_data(stderr_sym, Linkage::Import, false, false)?;
                let stderr_gv = object_module.declare_data_in_func(stderr_data_id, builder.func);
                let addr = builder.ins().global_value(types::I64, stderr_gv);
                builder.ins().load(types::I64, MemFlags::trusted(), addr, 0)
            };

            // fputs(msg, stderr)
            let fputs_ref = object_module.declare_func_in_func(fputs_id, builder.func);
            builder.ins().call(fputs_ref, &[msg, stderr_ptr]);

            // fputc('\n', stderr)
            let fputc_ref = object_module.declare_func_in_func(fputc_id, builder.func);
            let newline = builder.ins().iconst(types::I32, 10);
            builder.ins().call(fputc_ref, &[newline, stderr_ptr]);

            builder.ins().return_(&[]);
            builder.finalize();
        }
        let mut ctx = Context::for_function(ep_fn);
        object_module.define_function(eprintln_id, &mut ctx)?;
        ctx.clear();
    }

    // Declare C `exit` for exit support.
    // exit(code) in Kryos MIR maps to a call to C exit(int).
    let exit_sig = {
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I32)); // int status
        sig
    };
    let exit_id = object_module.declare_function("exit", Linkage::Import, &exit_sig)?;
    if !user_func_names.contains("exit") {
        func_ids.insert("exit".to_string(), exit_id);
    }
    let _ = exit_id;

    // Import len() builtin - reads len field from any Kryos collection.
    // Skip when the user defines their own top-level `fn len` (the self-host
    // compiler's runtime.kry does exactly this): declaring the C symbol as an
    // Import AND then defining a body under the same "len" name made Cranelift
    // reject the module ("Invalid to define identifier declared as an import:
    // kryos_builtin_len"). Mirrors the println/print/eprintln shadow guards
    // above; the user fn then wins, matching the LLVM backend.
    if !user_func_names.contains("len") {
        let len_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // collection handle
            sig.returns.push(AbiParam::new(types::I64)); // length
            sig
        };
        let len_id =
            object_module.declare_function("kryos_builtin_len", Linkage::Import, &len_sig)?;
        func_ids.insert("len".to_string(), len_id);
    }

    // Import to_string() builtin - converts i64 to KryosString.
    let to_string_sig = {
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64)); // value
        sig.returns.push(AbiParam::new(types::I64)); // string handle
        sig
    };
    let to_string_id = object_module.declare_function(
        "kryos_builtin_to_string",
        Linkage::Import,
        &to_string_sig,
    )?;
    func_ids.insert("to_string".to_string(), to_string_id);

    // Import f64_to_string - converts f64 to KryosString.
    let f64_to_string_sig = {
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::F64)); // f64 value
        sig.returns.push(AbiParam::new(types::I64)); // string handle
        sig
    };
    let f64_to_string_id = object_module.declare_function(
        "kryos_f64_to_string",
        Linkage::Import,
        &f64_to_string_sig,
    )?;
    func_ids.insert("kryos_f64_to_string".to_string(), f64_to_string_id);

    // Import bool_to_string - converts i64 (0/nonzero) to "true"/"false" KryosString.
    let bool_to_string_id = object_module.declare_function(
        "kryos_bool_to_string",
        Linkage::Import,
        &to_string_sig, // same signature as builtin_to_string: (i64) -> i64
    )?;
    func_ids.insert("kryos_bool_to_string".to_string(), bool_to_string_id);

    // Import ipow() builtin - integer exponentiation.
    let ipow_sig = {
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64)); // base
        sig.params.push(AbiParam::new(types::I64)); // exp
        sig.returns.push(AbiParam::new(types::I64)); // result
        sig
    };
    let ipow_id = object_module.declare_function("kryos_ipow", Linkage::Import, &ipow_sig)?;
    func_ids.insert("kryos_ipow".to_string(), ipow_id);

    // -------------------------------------------------------------------
    // Low-level FFI helpers (i64 ABI). These let Kryos code cross the
    // FFI boundary without exposing raw `*mut u8` pointers. They map to
    // `kryos_*` symbols in libkryos_rt (see kryos-rt::builtins).
    // -------------------------------------------------------------------
    {
        // str_to_ptr(s: str) -> i64
        let sig_i64_i64 = {
            let mut s = Signature::new(call_conv);
            s.params.push(AbiParam::new(types::I64));
            s.returns.push(AbiParam::new(types::I64));
            s
        };
        // alloc(n: i64) -> i64  (same shape)
        // handle_to_str(h: i64) -> i64
        let str_to_ptr_id = object_module.declare_function(
            "kryos_str_to_ptr",
            Linkage::Import,
            &sig_i64_i64,
        )?;
        func_ids.insert("str_to_ptr".to_string(), str_to_ptr_id);
        func_ids.insert("str_data_ptr".to_string(), str_to_ptr_id);
        let str_byte_len_id = object_module.declare_function(
            "kryos_string_len",
            Linkage::Import,
            &sig_i64_i64,
        )?;
        func_ids.insert("str_byte_len".to_string(), str_byte_len_id);

        // arr_to_ptr(arr) -> i64  (identity on the array handle; same shape)
        let arr_to_ptr_id = object_module.declare_function(
            "kryos_arr_to_ptr",
            Linkage::Import,
            &sig_i64_i64,
        )?;
        func_ids.insert("arr_to_ptr".to_string(), arr_to_ptr_id);

        let alloc_id = object_module.declare_function(
            "kryos_alloc_bytes",
            Linkage::Import,
            &sig_i64_i64,
        )?;
        func_ids.insert("alloc".to_string(), alloc_id);

        let handle_to_str_id = object_module.declare_function(
            "kryos_handle_to_str",
            Linkage::Import,
            &sig_i64_i64,
        )?;
        func_ids.insert("handle_to_str".to_string(), handle_to_str_id);

        // (i64, i64) -> i64
        let sig_i64_i64_to_i64 = {
            let mut s = Signature::new(call_conv);
            s.params.push(AbiParam::new(types::I64));
            s.params.push(AbiParam::new(types::I64));
            s.returns.push(AbiParam::new(types::I64));
            s
        };
        let buf_to_str_id = object_module.declare_function(
            "kryos_buf_to_str",
            Linkage::Import,
            &sig_i64_i64_to_i64,
        )?;
        func_ids.insert("buf_to_str".to_string(), buf_to_str_id);

        let ptr_byte_at_id = object_module.declare_function(
            "kryos_ptr_byte_at",
            Linkage::Import,
            &sig_i64_i64_to_i64,
        )?;
        func_ids.insert("ptr_byte_at".to_string(), ptr_byte_at_id);

        let ptr_read_i64_id = object_module.declare_function(
            "kryos_ptr_read_i64",
            Linkage::Import,
            &sig_i64_i64_to_i64,
        )?;
        func_ids.insert("ptr_read_i64".to_string(), ptr_read_i64_id);

        // (i64, i64) -> void   (free_bytes)
        let sig_i64_i64_void = {
            let mut s = Signature::new(call_conv);
            s.params.push(AbiParam::new(types::I64));
            s.params.push(AbiParam::new(types::I64));
            s
        };
        let free_bytes_id = object_module.declare_function(
            "kryos_free_bytes",
            Linkage::Import,
            &sig_i64_i64_void,
        )?;
        func_ids.insert("free_bytes".to_string(), free_bytes_id);

        // (i64, i64, i64) -> void   (ptr_set_byte, ptr_write_i64)
        let sig_i64_i64_i64_void = {
            let mut s = Signature::new(call_conv);
            s.params.push(AbiParam::new(types::I64));
            s.params.push(AbiParam::new(types::I64));
            s.params.push(AbiParam::new(types::I64));
            s
        };
        let ptr_set_byte_id = object_module.declare_function(
            "kryos_ptr_set_byte",
            Linkage::Import,
            &sig_i64_i64_i64_void,
        )?;
        func_ids.insert("ptr_set_byte".to_string(), ptr_set_byte_id);

        let ptr_write_i64_id = object_module.declare_function(
            "kryos_ptr_write_i64",
            Linkage::Import,
            &sig_i64_i64_i64_void,
        )?;
        func_ids.insert("ptr_write_i64".to_string(), ptr_write_i64_id);
    }

    // NOTE: ARC runtime functions (kryos_arc_alloc, kryos_arc_retain,
    // kryos_arc_release) are declared above via kryos_arc_*_i64 wrappers.
    // Do NOT re-declare them here - the i64 wrappers use the correct
    // 1-param signatures matching the codegen calling convention.

    // Declare C heap functions as imports.
    {
        let malloc_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            sig
        };
        let free_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64));
            sig
        };
        let realloc_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            sig
        };
        let malloc_id = object_module.declare_function("malloc", Linkage::Import, &malloc_sig)?;
        let free_id = object_module.declare_function("free", Linkage::Import, &free_sig)?;
        let realloc_id =
            object_module.declare_function("realloc", Linkage::Import, &realloc_sig)?;
        func_ids.insert("malloc".to_string(), malloc_id);
        func_ids.insert("free".to_string(), free_id);
        func_ids.insert("realloc".to_string(), realloc_id);
    }

    // Declare Kryos runtime string/array functions as imports.
    {
        // String: (ptr, i64) -> ptr
        let string_new_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // ptr
            sig.params.push(AbiParam::new(types::I64)); // len
            sig.returns.push(AbiParam::new(types::I64)); // ptr
            sig
        };
        let string_concat_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // a
            sig.params.push(AbiParam::new(types::I64)); // b
            sig.returns.push(AbiParam::new(types::I64)); // ptr
            sig
        };
        let string_len_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // s
            sig.returns.push(AbiParam::new(types::I64)); // len
            sig
        };
        let string_eq_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // a
            sig.params.push(AbiParam::new(types::I64)); // b
            sig.returns.push(AbiParam::new(types::I8)); // bool
            sig
        };
        let string_slice_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // s
            sig.params.push(AbiParam::new(types::I64)); // start
            sig.params.push(AbiParam::new(types::I64)); // end
            sig.returns.push(AbiParam::new(types::I64)); // ptr
            sig
        };
        let string_find_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // s
            sig.params.push(AbiParam::new(types::I64)); // needle
            sig.returns.push(AbiParam::new(types::I64)); // offset
            sig
        };
        let string_free_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // s
            sig
        };

        let sn_id =
            object_module.declare_function("kryos_string_new", Linkage::Import, &string_new_sig)?;
        let sc_id = object_module.declare_function(
            "kryos_string_concat",
            Linkage::Import,
            &string_concat_sig,
        )?;
        let sl_id =
            object_module.declare_function("kryos_string_len", Linkage::Import, &string_len_sig)?;
        let se_id =
            object_module.declare_function("kryos_string_eq", Linkage::Import, &string_eq_sig)?;
        // kryos_string_compare(a, b) -> i64  (-1/0/+1). Reuse the (i64,i64)->i64 shape of string_concat_sig.
        let scmp_id = object_module.declare_function(
            "kryos_string_compare",
            Linkage::Import,
            &string_concat_sig,
        )?;
        let ss_id = object_module.declare_function(
            "kryos_string_slice",
            Linkage::Import,
            &string_slice_sig,
        )?;
        let sf_id = object_module.declare_function(
            "kryos_string_find",
            Linkage::Import,
            &string_find_sig,
        )?;
        let sfr_id = object_module.declare_function(
            "kryos_string_free",
            Linkage::Import,
            &string_free_sig,
        )?;

        func_ids.insert("kryos_string_new".to_string(), sn_id);
        func_ids.insert("kryos_string_concat".to_string(), sc_id);
        func_ids.insert("kryos_string_len".to_string(), sl_id);
        func_ids.insert("kryos_string_eq".to_string(), se_id);
        func_ids.insert("kryos_string_compare".to_string(), scmp_id);
        func_ids.insert("kryos_string_slice".to_string(), ss_id);
        func_ids.insert("kryos_string_find".to_string(), sf_id);
        func_ids.insert("kryos_string_free".to_string(), sfr_id);

        // kryos_string_char_at(s_handle, idx) -> i64  (same sig as array_get)
        let string_char_at_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // s_handle
            sig.params.push(AbiParam::new(types::I64)); // idx
            sig.returns.push(AbiParam::new(types::I64)); // char handle
            sig
        };
        let sca_id = object_module.declare_function(
            "kryos_string_char_at",
            Linkage::Import,
            &string_char_at_sig,
        )?;
        func_ids.insert("kryos_string_char_at".to_string(), sca_id);

        // Array functions.
        let array_new_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // elem_size
            sig.params.push(AbiParam::new(types::I64)); // cap
            sig.returns.push(AbiParam::new(types::I64)); // ptr
            sig
        };
        let array_push_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // arr
            sig.params.push(AbiParam::new(types::I64)); // val
            sig
        };
        let array_get_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // arr
            sig.params.push(AbiParam::new(types::I64)); // idx
            sig.returns.push(AbiParam::new(types::I64)); // val
            sig
        };
        let array_set_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // arr
            sig.params.push(AbiParam::new(types::I64)); // idx
            sig.params.push(AbiParam::new(types::I64)); // val
            sig
        };
        let array_len_sig = string_len_sig.clone();
        let array_free_sig = string_free_sig.clone();

        // kryos_array_concat(a: i64, b: i64) -> i64
        let array_concat_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // a
            sig.params.push(AbiParam::new(types::I64)); // b
            sig.returns.push(AbiParam::new(types::I64)); // new arr
            sig
        };

        let an_id =
            object_module.declare_function("kryos_array_new", Linkage::Import, &array_new_sig)?;
        let ap_id =
            object_module.declare_function("kryos_array_push", Linkage::Import, &array_push_sig)?;
        let ag_id =
            object_module.declare_function("kryos_array_get", Linkage::Import, &array_get_sig)?;
        let as_id =
            object_module.declare_function("kryos_array_set", Linkage::Import, &array_set_sig)?;
        let al_id =
            object_module.declare_function("kryos_array_len", Linkage::Import, &array_len_sig)?;
        let af_id =
            object_module.declare_function("kryos_array_free", Linkage::Import, &array_free_sig)?;
        let ac_id = object_module.declare_function(
            "kryos_array_concat",
            Linkage::Import,
            &array_concat_sig,
        )?;

        func_ids.insert("kryos_array_new".to_string(), an_id);
        func_ids.insert("kryos_array_push".to_string(), ap_id);
        func_ids.insert("kryos_array_get".to_string(), ag_id);
        func_ids.insert("kryos_array_set".to_string(), as_id);
        func_ids.insert("kryos_array_len".to_string(), al_id);
        func_ids.insert("kryos_array_free".to_string(), af_id);
        func_ids.insert("kryos_array_concat".to_string(), ac_id);

        // Map functions.
        let map_new_sig = {
            let mut sig = Signature::new(call_conv);
            sig.returns.push(AbiParam::new(types::I64)); // opaque handle
            sig
        };
        let map_insert_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // map
            sig.params.push(AbiParam::new(types::I64)); // key
            sig.params.push(AbiParam::new(types::I64)); // value
            sig
        };
        let map_get_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // map
            sig.params.push(AbiParam::new(types::I64)); // key
            sig.returns.push(AbiParam::new(types::I64)); // value
            sig
        };
        let map_len_sig = string_len_sig.clone();
        let map_free_sig = string_free_sig.clone();

        let mn_id =
            object_module.declare_function("kryos_map_new", Linkage::Import, &map_new_sig)?;
        let mi_id =
            object_module.declare_function("kryos_map_insert", Linkage::Import, &map_insert_sig)?;
        let mis_id = object_module.declare_function(
            "kryos_map_insert_str",
            Linkage::Import,
            &map_insert_sig,
        )?;
        let mg_id =
            object_module.declare_function("kryos_map_get", Linkage::Import, &map_get_sig)?;
        let mgs_id =
            object_module.declare_function("kryos_map_get_str", Linkage::Import, &map_get_sig)?;
        let ml_id =
            object_module.declare_function("kryos_map_len", Linkage::Import, &map_len_sig)?;
        let mf_id =
            object_module.declare_function("kryos_map_free", Linkage::Import, &map_free_sig)?;

        func_ids.insert("kryos_map_new".to_string(), mn_id);
        func_ids.insert("kryos_map_insert".to_string(), mi_id);
        func_ids.insert("kryos_map_insert_str".to_string(), mis_id);
        func_ids.insert("kryos_map_get".to_string(), mg_id);
        func_ids.insert("kryos_map_get_str".to_string(), mgs_id);
        func_ids.insert("kryos_map_len".to_string(), ml_id);
        func_ids.insert("kryos_map_free".to_string(), mf_id);
    }

    // Declare trace runtime functions for stack trace support.
    {
        let trace_enter_sig = {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // name_ptr
            sig.params.push(AbiParam::new(types::I64)); // name_len
            sig.params.push(AbiParam::new(types::I64)); // file_ptr
            sig.params.push(AbiParam::new(types::I64)); // file_len
            sig.params.push(AbiParam::new(types::I64)); // line
            sig
        };
        let trace_exit_sig = Signature::new(call_conv);

        let te_id = object_module.declare_function(
            "kryos_trace_enter",
            Linkage::Import,
            &trace_enter_sig,
        )?;
        let tx_id =
            object_module.declare_function("kryos_trace_exit", Linkage::Import, &trace_exit_sig)?;
        func_ids.insert("kryos_trace_enter".to_string(), te_id);
        func_ids.insert("kryos_trace_exit".to_string(), tx_id);
    }

    // Module-level string counter to avoid duplicate data section names.
    let mut global_str_counter: u32 = 0;
    // Module-level cache of interned string-literal constants -> the DataId
    // of their IMMORTAL KryosString header (leak fix, mirrors the LLVM
    // backend's `string_constants`/`intern_string`: previously every
    // evaluation of a string literal called `kryos_string_new`, a fresh heap
    // copy each time -- a literal used in a hot loop (e.g. a repeated map key
    // `m["k"] = ...`) leaked one allocation per iteration forever, since a
    // bare `Operand::Constant`/`RValue::ConstString` has no MIR LocalId for
    // any drop pass to ever target. Each unique literal now gets ONE static,
    // never-freed header built once and reused for every occurrence.
    let mut global_string_constants: HashMap<String, DataId> = HashMap::new();

    // Second pass: translate each function body.
    // A USER function SHADOWS a same-named builtin -- the documented contract,
    // and what the LLVM backend already honours. The runtime-builtin block above
    // runs AFTER user functions are declared and inserts under the BARE name
    // (`func_ids["alloc"] = <import kryos_alloc_bytes>`), clobbering the user's
    // entry. The definition loop below then looked up that import id and tried
    // to define it: `fn alloc(n: i64) -> i64` failed the whole compile with
    // "Invalid to define identifier declared as an import: kryos_alloc_bytes",
    // while the LLVM backend compiled the same program and printed the right
    // answer. Re-assert the user's ids so the shadow wins, for every builtin at
    // once rather than one guard per name (println/print/exit already had
    // individual guards; the FFI and raw-memory ones never got them).
    for (name, id) in &user_func_ids {
        func_ids.insert(name.clone(), *id);
    }

    for mir_func in &module.functions {
        let func_id = func_ids[&mir_func.name];
        let sig = build_signature(mir_func, object_module.isa().default_call_conv());

        let mut cl_func =
            Function::with_name_signature(UserFuncName::user(0, func_id.as_u32()), sig);

        {
            let mut builder = FunctionBuilder::new(&mut cl_func, &mut fb_ctx);
            translate_function(
                mir_func,
                &mut builder,
                &func_ids,
                &mut object_module,
                &module.struct_defs,
                &module.enum_defs,
                &mut global_str_counter,
                &mut global_string_constants,
                &module.trait_vtables,
                options.checked_arithmetic,
                &module.copy_structs,
                &user_func_names,
                &closure_needs_lock_set,
            )?;
            builder.seal_all_blocks();
            builder.finalize();
        }

        check_value_limit(&cl_func.dfg, &mir_func.name)?;
        let mut ctx = Context::for_function(cl_func);
        if std::env::var("KRYOS_DUMP_IR").is_ok() {
            eprintln!("[kryos-aot] IR for '{}':\n{}", mir_func.name, ctx.func.display());
        }
        object_module
            .define_function(func_id, &mut ctx)
            .map_err(|e| {
                eprintln!("[kryos] codegen error in function '{}': {e}", mir_func.name);
                eprintln!("[kryos] full error details: {e:#?}");
                CodegenError::Module(e)
            })?;
    }

    // -----------------------------------------------------------------------
    // Async poll-wrapper bodies.
    //
    // For each async fn F, emit __kryos_poll_F(state: *mut u8) -> i32:
    //   1. Read parameter values from the state struct fields (those marked
    //      is_param in the AsyncPlan have known offsets via the struct layout).
    //   2. Call F(params..., state_ptr) - when split-at-await has rewritten F,
    //      F itself is the dispatcher and returns KRYOS_PENDING (0) or
    //      KRYOS_READY (1). When split-at-await did not run (no awaits, or
    //      `KRYOS_DISABLE_AWAIT_SPLIT=1`), F's natural return value is the
    //      computed result and we store it into the state's `result` field.
    //   3. Store the call's return into `result` (only meaningful when the
    //      callee runs to completion in this poll).
    //   4. Mark state = -1 (done) only when the callee reported READY. When
    //      the callee reported PENDING, leave the state discriminant so the
    //      next poll resumes at the correct split.
    //   5. Return the propagated status.
    //
    // If any prerequisite is missing (no state struct, fields don't match,
    // etc.), we emit a stub that just returns KRYOS_READY = 1 so the binary
    // still links cleanly. The driver-side validation in async_lower::run
    // catches the cases that matter.
    // -----------------------------------------------------------------------
    {
        let call_conv = object_module.isa().default_call_conv();
        for mir_func in &module.functions {
            if !mir_func.attributes.is_async {
                continue;
            }
            let Some(&poll_id) = async_poll_ids.get(&mir_func.name) else {
                continue;
            };
            let state_name = kryos_mir::async_lower::state_struct_name_for(&mir_func.name);
            let state_fields = module.struct_defs.get(&state_name);

            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I32));

            let mut cl_func =
                Function::with_name_signature(UserFuncName::user(0, poll_id.as_u32()), sig);
            {
                let mut builder = FunctionBuilder::new(&mut cl_func, &mut fb_ctx);
                let entry = builder.create_block();
                builder.append_block_params_for_function_params(entry);
                builder.switch_to_block(entry);
                let state_ptr = builder.block_params(entry)[0];

                // Best-effort: only synthesise a real body when we have a
                // matching state-struct layout. Otherwise fall through to
                // the always-ready stub at the bottom.
                let mut emitted_real_body = false;
                if let Some(fields) = state_fields {
                    if let Ok(layout) = compute_struct_layout(fields) {
                        // Build offset map by field name.
                        let mut off: HashMap<&str, (u32, Type)> = HashMap::new();
                        for (n, o, t) in &layout.field_offsets {
                            off.insert(n.as_str(), (*o, *t));
                        }

                        // Look up each param's slot in the state struct.
                        // Param names come from MirParam.name; field names
                        // were inserted by async_lower::apply_state_structs
                        // and match the local's name.
                        let mut call_args: Vec<cranelift_codegen::ir::Value> = Vec::new();
                        let mut all_params_found = true;
                        for param in &mir_func.params {
                            // Look up the param's name via the matching MirLocal.
                            let pname = mir_func
                                .locals
                                .iter()
                                .find(|l| l.id == param.local)
                                .and_then(|l| l.name.as_deref());
                            let Some(pname) = pname else {
                                all_params_found = false;
                                break;
                            };
                            let Some(&(offset, ty)) = off.get(pname) else {
                                all_params_found = false;
                                break;
                            };
                            let v = builder.ins().load(
                                ty,
                                MemFlags::new(),
                                state_ptr,
                                offset as i32,
                            );
                            call_args.push(v);
                        }

                        if all_params_found {
                            // Coerce to the callee's expected signature
                            // (build_signature is the canonical source).
                            let callee_sig =
                                build_signature(mir_func, object_module.isa().default_call_conv());
                            for (i, arg) in call_args.iter_mut().enumerate() {
                                if i >= callee_sig.params.len() {
                                    break;
                                }
                                let expected = callee_sig.params[i].value_type;
                                let actual = builder.func.dfg.value_type(*arg);
                                if expected != actual {
                                    if expected.is_int() && actual.is_int() {
                                        if expected.bits() < actual.bits() {
                                            *arg = builder.ins().ireduce(expected, *arg);
                                        } else {
                                            *arg = builder.ins().sextend(expected, *arg);
                                        }
                                    } else if expected.is_float() && actual.is_int() {
                                        *arg = builder
                                            .ins()
                                            .bitcast(expected, MemFlags::new(), *arg);
                                    } else if expected.is_int() && actual.is_float() {
                                        *arg = builder
                                            .ins()
                                            .bitcast(expected, MemFlags::new(), *arg);
                                    }
                                }
                            }

                            // Capture poll-status awareness: if the function
                            // was split, its signature's first non-param slot
                            // is the *status* (READY/PENDING). We detect this
                            // by checking whether the function was rewritten
                            // (heuristic: it has more than one block and the
                            // entry block ends in a Switch on `state`). For
                            // simplicity and safety we always propagate the
                            // returned i32/i64 as the status when the callee's
                            // single return is an integer type.
                            let callee_id = func_ids[&mir_func.name];
                            let callee_ref =
                                object_module.declare_func_in_func(callee_id, builder.func);
                            let call_inst = builder.ins().call(callee_ref, &call_args);
                            let results = builder.inst_results(call_inst).to_vec();

                            // Store result into state.result (if the slot exists).
                            if let Some(&(res_off, res_ty)) = off.get("result") {
                                let result_val = if results.is_empty() {
                                    builder.ins().iconst(res_ty, 0)
                                } else {
                                    let r = results[0];
                                    let rt = builder.func.dfg.value_type(r);
                                    if rt == res_ty {
                                        r
                                    } else if rt.is_int() && res_ty.is_int() {
                                        if res_ty.bits() < rt.bits() {
                                            builder.ins().ireduce(res_ty, r)
                                        } else if res_ty.bits() > rt.bits() {
                                            builder.ins().sextend(res_ty, r)
                                        } else {
                                            r
                                        }
                                    } else if is_float_type(rt) && res_ty.is_int() {
                                        builder.ins().bitcast(res_ty, MemFlags::new(), r)
                                    } else if rt.is_int() && is_float_type(res_ty) {
                                        builder.ins().bitcast(res_ty, MemFlags::new(), r)
                                    } else {
                                        r
                                    }
                                };
                                builder.ins().store(
                                    MemFlags::new(),
                                    result_val,
                                    state_ptr,
                                    res_off as i32,
                                );
                            }

                            // Mark state = -1 (done). After split-at-await,
                            // the rewritten dispatcher itself updates the
                            // state discriminant on each suspend; if it
                            // returned READY (1) the function is fully
                            // complete and we can stamp DONE. If the callee
                            // returns PENDING (0), the state field already
                            // holds the resume index - do NOT overwrite it.
                            //
                            // We resolve this conservatively by inspecting
                            // the call result: if results[0] is non-zero,
                            // stamp done. For the non-split (legacy) path,
                            // results[0] is the user return value, which we
                            // can't safely interpret as a status - so we keep
                            // the old eager DONE behaviour when there is no
                            // detectable split.
                            let function_was_split =
                                mir_func.blocks.len() > 1
                                && matches!(
                                    mir_func.blocks.first().map(|b| &b.terminator),
                                    Some(kryos_mir::ir::Terminator::Switch { .. })
                                );
                            if let Some(&(s_off, s_ty)) = off.get("state") {
                                if function_was_split && !results.is_empty() {
                                    // Only stamp DONE if the dispatcher
                                    // returned READY (non-zero).
                                    let status = results[0];
                                    let status_ty = builder.func.dfg.value_type(status);
                                    let zero = builder.ins().iconst(status_ty, 0);
                                    let is_done = builder.ins().icmp(
                                        cranelift_codegen::ir::condcodes::IntCC::NotEqual,
                                        status,
                                        zero,
                                    );
                                    let done_const = builder.ins().iconst(s_ty, -1);
                                    // Read current state for the false arm.
                                    let cur_state =
                                        builder.ins().load(
                                            s_ty,
                                            MemFlags::new(),
                                            state_ptr,
                                            s_off as i32,
                                        );
                                    let new_state = builder.ins().select(
                                        is_done,
                                        done_const,
                                        cur_state,
                                    );
                                    builder.ins().store(
                                        MemFlags::new(),
                                        new_state,
                                        state_ptr,
                                        s_off as i32,
                                    );
                                } else {
                                    let done = builder.ins().iconst(s_ty, -1);
                                    builder.ins().store(
                                        MemFlags::new(),
                                        done,
                                        state_ptr,
                                        s_off as i32,
                                    );
                                }
                            }

                            // Propagate the dispatcher's return status when
                            // the function was split; otherwise the legacy
                            // always-READY return below still applies.
                            if function_was_split && !results.is_empty() {
                                let r = results[0];
                                let rt = builder.func.dfg.value_type(r);
                                let status = if rt == types::I32 {
                                    r
                                } else if rt.is_int() {
                                    if rt.bits() > 32 {
                                        builder.ins().ireduce(types::I32, r)
                                    } else {
                                        builder.ins().sextend(types::I32, r)
                                    }
                                } else {
                                    builder.ins().iconst(types::I32, 1)
                                };
                                builder.ins().return_(&[status]);
                                builder.seal_all_blocks();
                                builder.finalize();

                                let mut ctx = Context::for_function(cl_func);
                                object_module
                                    .define_function(poll_id, &mut ctx)
                                    .map_err(|e| {
                                        eprintln!(
                                            "[kryos] codegen error in async poll wrapper for '{}': {e}",
                                            mir_func.name
                                        );
                                        CodegenError::Module(e)
                                    })?;
                                continue;
                            }

                            emitted_real_body = true;
                        }
                    }
                }

                // Final return: KRYOS_READY = 1.
                let _ = emitted_real_body; // (kept for readability / future use)
                let ready = builder.ins().iconst(types::I32, 1);
                builder.ins().return_(&[ready]);
                builder.seal_all_blocks();
                builder.finalize();
            }

            let mut ctx = Context::for_function(cl_func);
            object_module
                .define_function(poll_id, &mut ctx)
                .map_err(|e| {
                    eprintln!(
                        "[kryos] codegen error in async poll wrapper for '{}': {e}",
                        mir_func.name
                    );
                    CodegenError::Module(e)
                })?;
        }
    }

    // LEDGER item 7b (+ item 11(a) reentrancy fix): declare the closure-call
    // serialization lock primitives once, up front, if ANY closure in this
    // module needs a lock. Reused inside the thunk-body loop below to
    // serialize concurrent calls to a shared (spawn-retained, not
    // snapshotted) closure env -- see `closure_info`'s 5th field and
    // `MirAttributes::needs_capture_lock`. `kryos_closure_lock_acquire`/
    // `_release` (kryos-stdlib-native/src/sync_prims.rs) wrap the same
    // underlying CAS lock `kryos_mutex_lock`/`unlock` uses but DETECT same-
    // thread self-reentry (a closure that reaches itself through its own
    // stored value, e.g. a map/struct self-reference) and fail loudly via
    // `kryos_panic` instead of spinning forever against a lock the current
    // thread already holds (was a permanent hang, LEDGER item 11(a)/
    // attack_closure_lock_reentrant_deadlock.kry). Silently ALLOWING the
    // reentrant call was tried and rejected -- see sync_prims.rs's module
    // doc comment: the boxed mutated-capture's store-on-return timing makes
    // a reentrant nested call read a stale value, a silent wrong answer,
    // not just a data race. Deliberately a SEPARATE symbol from
    // `kryos_mutex_lock`/`unlock` -- the user-facing `std::sync::Mutex`
    // keeps its normal, non-reentrant contract; only this compiler-
    // inserted, invisible lock gets this detection.
    let mutex_lock_unlock_ids: Option<(FuncId, FuncId)> = if closure_info
        .values()
        .any(|(_, _, _, _, needs_lock)| *needs_lock)
    {
        let call_conv = object_module.isa().default_call_conv();
        // I64 return (not the Rust-accurate I32) to match the generic
        // all-I64 signature `ensure_func_ref_with_args` uses for ANY extern
        // call by name -- a program that ALSO calls into `std::sync::Mutex`/
        // `wait_group`/etc. (which reach `kryos_mutex_lock` via that generic
        // path) would otherwise hit a hard Cranelift module error
        // ("signature ... is incompatible with previous declaration") the
        // moment both declarations of the same symbol disagree.
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let lock_id =
            object_module.declare_function("kryos_closure_lock_acquire", Linkage::Import, &sig)?;
        let unlock_id = object_module.declare_function(
            "kryos_closure_lock_release",
            Linkage::Import,
            &sig,
        )?;
        func_ids.insert("kryos_closure_lock_acquire".to_string(), lock_id);
        func_ids.insert("kryos_closure_lock_release".to_string(), unlock_id);
        Some((lock_id, unlock_id))
    } else {
        None
    };

    // Generate env-wrapper (thunk) function bodies for closures.
    for (func_name, (num_captures, user_param_count, _, mutated_slot, needs_lock)) in &closure_info
    {
        let env_thunk_id = thunk_ids[func_name.as_str()];
        let call_conv = object_module.isa().default_call_conv();

        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64)); // env
        for _ in 0..*user_param_count {
            sig.params.push(AbiParam::new(types::I64));
        }
        sig.returns.push(AbiParam::new(types::I64));

        let mut cl_func =
            Function::with_name_signature(UserFuncName::user(0, env_thunk_id.as_u32()), sig);

        {
            let mut builder = FunctionBuilder::new(&mut cl_func, &mut fb_ctx);
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);

            let block_params: Vec<_> = builder.block_params(entry).to_vec();
            let env_val = block_params[0];

            // LEDGER item 7b: acquire the closure's lock word (env slot
            // `num_captures`, offset `(num_captures+1)*8`) BEFORE touching
            // any capture, so the entire underlying-function call below --
            // including its own Deref-at-entry / StoreDeref-before-return
            // persistence writeback -- runs under the lock.
            let lock_addr = if *needs_lock {
                let (lock_id, _) = mutex_lock_unlock_ids.expect("declared above when any closure needs a lock");
                let lock_offset = ((*num_captures + 1) * 8) as i64;
                let addr = builder.ins().iadd_imm(env_val, lock_offset);
                let lock_ref = object_module.declare_func_in_func(lock_id, builder.func);
                builder.ins().call(lock_ref, &[addr]);
                Some(addr)
            } else {
                None
            };

            // Load captures from env at offsets 8, 16, ...
            let mut call_args: Vec<cranelift_codegen::ir::Value> = Vec::new();
            // G4 round 46: a rebound str / array / map capture is passed as
            // the ADDRESS of its env slot (`heap_capture_addr_slots`).
            let addr_slots: Vec<u32> = mir_func_map
                .get(func_name.as_str())
                .map(|f| f.attributes.heap_capture_addr_slots.clone())
                .unwrap_or_default();
            for i in 0..*num_captures {
                let offset = ((i + 1) * 8) as i32;
                let cap = if addr_slots.contains(&(i as u32)) {
                    builder.ins().iadd_imm(env_val, offset as i64)
                } else {
                    builder.ins().load(types::I64, MemFlags::new(), env_val, offset)
                };
                call_args.push(cap);
            }

            // Append user args from thunk parameters (indices 1..)
            for i in 0..*user_param_count {
                call_args.push(block_params[1 + i]);
            }

            // Get reference to the original function.
            let orig_id = func_ids[func_name.as_str()];

            // Coerce args to match original function's signature types.
            let orig_sig = if let Some(f) = mir_func_map.get(func_name.as_str()) {
                build_signature(f, call_conv)
            } else {
                let mut s = Signature::new(call_conv);
                for _ in 0..call_args.len() {
                    s.params.push(AbiParam::new(types::I64));
                }
                s.returns.push(AbiParam::new(types::I64));
                s
            };

            for (i, arg) in call_args.iter_mut().enumerate() {
                if i < orig_sig.params.len() {
                    let expected = orig_sig.params[i].value_type;
                    let actual = builder.func.dfg.value_type(*arg);
                    if expected != actual {
                        if expected.is_int() && actual.is_int() {
                            if expected.bits() < actual.bits() {
                                *arg = builder.ins().ireduce(expected, *arg);
                            } else {
                                *arg = builder.ins().sextend(expected, *arg);
                            }
                        } else if expected.is_float() && actual.is_int() {
                            *arg = builder.ins().bitcast(expected, MemFlags::new(), *arg);
                        } else if expected.is_int() && actual.is_float() {
                            *arg = builder.ins().bitcast(expected, MemFlags::new(), *arg);
                        }
                    }
                }
            }

            // Call original function.
            let orig_ref = object_module.declare_func_in_func(orig_id, builder.func);
            let call_inst = builder.ins().call(orig_ref, &call_args);

            // Widen return value to i64.
            let results = builder.inst_results(call_inst).to_vec();
            let ret_val = if results.is_empty() {
                builder.ins().iconst(types::I64, 0)
            } else {
                let result = results[0];
                let result_ty = builder.func.dfg.value_type(result);
                if result_ty == types::I64 {
                    result
                } else if result_ty.is_int() && result_ty.bits() < 64 {
                    builder.ins().sextend(types::I64, result)
                } else if is_float_type(result_ty) {
                    builder.ins().bitcast(types::I64, MemFlags::new(), result)
                } else {
                    result
                }
            };

            // Write the return value back into the closure's own env slot
            // when this lambda mutates exactly one capture and provably
            // returns that same capture's value (`mutated_capture_slot` in
            // kryos-mir/src/lower.rs). Env layout is `[fn_ptr, cap0, cap1,
            // ...]`, so capture index `slot` lives at `env[slot + 1]`.
            // Without this, a stateful counter/accumulator closure's
            // mutation never survives past the current call -- the next
            // call reloads the ORIGINAL capture value from env and the
            // counter silently resets instead of advancing.
            if let Some(slot) = mutated_slot {
                let offset = ((slot + 1) * 8) as i32;
                builder
                    .ins()
                    .store(MemFlags::new(), ret_val, env_val, offset);
            }

            // LEDGER item 7b: release the lock acquired at thunk entry.
            // This is the SOLE return point in this thunk, so this is the
            // one place that needs to unlock regardless of which branch
            // produced `ret_val`.
            if let Some(addr) = lock_addr {
                let (_, unlock_id) =
                    mutex_lock_unlock_ids.expect("declared above when any closure needs a lock");
                let unlock_ref = object_module.declare_func_in_func(unlock_id, builder.func);
                builder.ins().call(unlock_ref, &[addr]);
            }

            builder.ins().return_(&[ret_val]);
            builder.seal_all_blocks();
            builder.finalize();
        }

        let mut ctx = Context::for_function(cl_func);
        object_module
            .define_function(env_thunk_id, &mut ctx)
            .map_err(CodegenError::Module)?;
    }

    // Generate dropper function bodies for closures with heap captures.
    // Each dropper has signature `fn(env_ptr: i64)` and frees captured heap
    // values at their known offsets before the ARC system frees the env buffer.
    //
    // Pre-declare runtime functions needed by droppers (idempotent if already declared).
    {
        let call_conv = object_module.isa().default_call_conv();
        let one_arg_sig = |cc| {
            let mut sig = Signature::new(cc);
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            sig
        };
        let one_arg_void_sig = |cc| {
            let mut sig = Signature::new(cc);
            sig.params.push(AbiParam::new(types::I64));
            sig
        };
        for (rt_name, is_void) in [
            ("kryos_string_free", true),
            ("kryos_array_free", true),
            ("kryos_map_free", true),
            ("free", true),
            // Paired with `kryos_calloc`: subtracts the HEADER before releasing
            // and honours the extra-owner count, so a shared box survives the
            // first owner's drop. Every struct/enum box free goes through this.
            ("kryos_free", true),
        ] {
            if !func_ids.contains_key(rt_name) {
                let sig = if is_void {
                    one_arg_void_sig(call_conv)
                } else {
                    one_arg_sig(call_conv)
                };
                let id = object_module.declare_function(rt_name, Linkage::Import, &sig)?;
                func_ids.insert(rt_name.to_string(), id);
            }
        }
        // Tuple fields of drop helpers are released through this.
        if !func_ids.contains_key("kryos_tuple_release") {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            let id = object_module.declare_function("kryos_tuple_release", Linkage::Import, &sig)?;
            func_ids.insert("kryos_tuple_release".to_string(), id);
        }
        // A `[(..)]` a drop helper or closure dropper owns releases its tuples
        // through this.
        if !func_ids.contains_key("kryos_array_free_tuples") {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            let id = object_module.declare_function("kryos_array_free_tuples", Linkage::Import, &sig)?;
            func_ids.insert("kryos_array_free_tuples".to_string(), id);
        }
        // A captured `[[T]]` releases its rows' elements through this.
        if !func_ids.contains_key("kryos_array_free_chain") {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            let id = object_module.declare_function("kryos_array_free_chain", Linkage::Import, &sig)?;
            func_ids.insert("kryos_array_free_chain".to_string(), id);
        }
        // `[T]` fields of drop helpers release their elements through this.
        if !func_ids.contains_key("kryos_array_free_elems") {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            let id = object_module.declare_function(
                "kryos_array_free_elems",
                Linkage::Import,
                &sig,
            )?;
            func_ids.insert("kryos_array_free_elems".to_string(), id);
        }
        // Recursive types' drop wrappers run their body through this worklist.
        if !func_ids.contains_key("kryos_drop_call") {
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            let id = object_module.declare_function("kryos_drop_call", Linkage::Import, &sig)?;
            func_ids.insert("kryos_drop_call".to_string(), id);
        }
    }
    for (func_name, (_, _, cap_types, _, _)) in &closure_info {
        if let Some(&dropper_id) = dropper_ids.get(func_name.as_str()) {
            let call_conv = object_module.isa().default_call_conv();
            let mut sig = Signature::new(call_conv);
            sig.params.push(AbiParam::new(types::I64)); // env ptr

            let mut cl_func =
                Function::with_name_signature(UserFuncName::user(0, dropper_id.as_u32()), sig);

            {
                let mut builder = FunctionBuilder::new(&mut cl_func, &mut fb_ctx);
                let entry = builder.create_block();
                builder.append_block_params_for_function_params(entry);
                builder.switch_to_block(entry);

                let env_ptr = builder.block_params(entry)[0];

                // The same type-directed release a local's scope-end drop uses,
                // for the captures whose type holds a tuple at any depth (the
                // one-level helpers below stop at the first tuple).
                let dropper_fn = MirFunction {
                    name: format!("{func_name}_drop"),
                    params: Vec::new(),
                    ret_ty: MirType::Void,
                    blocks: Vec::new(),
                    locals: Vec::new(),
                    attributes: Default::default(),
                    source_file: None,
                    source_line: 0,
                };
                let mut dropper_tr = FuncTranslator {
                    mir_func: &dropper_fn,
                    variables: HashMap::new(),
                    blocks: HashMap::new(),
                    func_refs: HashMap::new(),
                    func_ids: &func_ids,
                    string_counter: &mut global_str_counter,
                    string_constants: &mut global_string_constants,
                    struct_defs: &module.struct_defs,
                    enum_defs: &module.enum_defs,
                    borrow_slots: HashMap::new(),
                    mir_module_trait_methods: &module.trait_vtables,
                    next_is_mir_exc_check: false,
                    copy_structs: &module.copy_structs,
                    user_func_names: &user_func_names,
                    closure_needs_lock: &closure_needs_lock_set,
                    owned_copy_locals: HashSet::new(),
                    exc_exit_block: None,
                    exc_slots: HashMap::new(),
                };

                // Free each heap-typed capture at offset (i+1)*8.
                for (i, cap_ty) in cap_types.iter().enumerate() {
                    let offset = ((i + 1) * 8) as i32;
                    if let Some(ct) = cap_ty {
                        // An array of maps (at any row depth) goes through the
                        // scope-end drop too: the element-free paths below free
                        // each map untyped, and once the capture holds a map's
                        // last reference (`a[0] = {..}` after the closure was
                        // made) its str keys and values leaked (1.4.1 round 9).
                        if ty_holds_tuple(ct) || array_holds_map(ct) {
                            let val = builder.ins().load(types::I64, MemFlags::new(), env_ptr, offset);
                            emit_drop_for_value(val, ct, &mut builder, &mut dropper_tr, &mut object_module)?;
                            continue;
                        }
                    }
                    // A tuple capture is the fresh copy MIR made for the env:
                    // release its str/array/map elements and the tuple.
                    if let Some(MirType::Tuple(tes)) = cap_ty {
                        let kinds = tes.iter().take(16).enumerate().fold(0i64, |acc, (k, t)| {
                            let kind = match t {
                                MirType::Str => 1,
                                MirType::Array(_, _) => 2,
                                MirType::Map { .. } => 3,
                                _ => 0,
                            };
                            acc | (kind << (k * 4))
                        });
                        let val = builder.ins().load(types::I64, MemFlags::new(), env_ptr, offset);
                        let kv = builder.ins().iconst(types::I64, kinds);
                        let fid = func_ids["kryos_tuple_release"];
                        let fref = object_module.declare_func_in_func(fid, builder.func);
                        builder.ins().call(fref, &[val, kv]);
                        continue;
                    }
                    // An array with releasable elements: release them with it
                    // (the capture took a reference to each).
                    if let Some(MirType::Array(elem, _)) = cap_ty {
                        if array_dup_kind(elem.as_ref()) != 0 {
                            let val = builder.ins().load(types::I64, MemFlags::new(), env_ptr, offset);
                            // `[[T]]`: the rows' own elements go too.
                            if let Some((chain, leaf)) = array_free_chain(elem.as_ref(), &func_ids) {
                                let leaf_addr = match leaf.and_then(|n| func_ids.get(&n).copied()) {
                                    Some(lid) => {
                                        let lref = object_module.declare_func_in_func(lid, builder.func);
                                        builder.ins().func_addr(types::I64, lref)
                                    }
                                    None => builder.ins().iconst(types::I64, 0),
                                };
                                let cv = builder.ins().iconst(types::I64, chain);
                                let fid = func_ids["kryos_array_free_chain"];
                                let fref = object_module.declare_func_in_func(fid, builder.func);
                                builder.ins().call(fref, &[val, cv, leaf_addr]);
                                continue;
                            }
                            emit_helper_array_field_free(
                                &mut builder,
                                &mut object_module,
                                &func_ids,
                                val,
                                elem.as_ref(),
                            );
                            continue;
                        }
                    }
                    // A struct/enum capture is a deep copy (see RValue::Closure):
                    // its type's drop helper releases its fields and the box --
                    // a bare kryos_free released only the box, leaking the
                    // fields of every captured struct.
                    let helper_name = match cap_ty {
                        Some(MirType::Struct(n)) | Some(MirType::Enum(n)) => {
                            let dn = format!("__kryos_drop_{n}");
                            func_ids.contains_key(&dn).then_some(dn)
                        }
                        _ => None,
                    };
                    let rt_fn_name = match cap_ty {
                        Some(MirType::Str) => Some("kryos_string_free"),
                        Some(MirType::Array(_, _)) => Some("kryos_array_free"),
                        Some(MirType::Map { .. }) => Some("kryos_map_free"),
                        Some(MirType::Function { .. }) | Some(MirType::Shared(_)) | Some(MirType::DynTrait(_)) => {
                            Some("kryos_arc_release")
                        }
                        Some(MirType::Struct(_)) | Some(MirType::Enum(_)) => Some("kryos_free"),
                        _ => None,
                    };
                    if let Some(fn_name) = helper_name.as_deref().or(rt_fn_name) {
                        let val = builder
                            .ins()
                            .load(types::I64, MemFlags::new(), env_ptr, offset);
                        let func_id = func_ids[fn_name];
                        let func_ref = object_module.declare_func_in_func(func_id, builder.func);
                        builder.ins().call(func_ref, &[val]);
                    }
                }

                builder.ins().return_(&[]);
                builder.seal_all_blocks();
                builder.finalize();
            }

            let mut ctx = Context::for_function(cl_func);
            object_module
                .define_function(dropper_id, &mut ctx)
                .map_err(CodegenError::Module)?;
        }
    }

    // Generate type drop helper bodies for struct/enum types with heap fields.
    // These enable array element drop to properly clean up nested struct/enum fields.
    //
    // Step 48 (overnight): iterate in SORTED order. Rust's HashMap uses a
    // randomized hash seed by default, which makes the iteration order
    // non-deterministic. That propagated to the emitted .obj file, producing
    // different binary hashes for stage-1 across builds. Sorting fixes
    // reproducible-build hygiene and reduces sources of bootstrap variance.
    let mut sorted_drop_ids: Vec<(&String, &FuncId)> = type_drop_ids.iter().collect();
    sorted_drop_ids.sort_by_key(|(k, _)| k.as_str());
    for (type_name, &drop_id) in sorted_drop_ids {
        let call_conv = object_module.isa().default_call_conv();
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64)); // type ptr

        let mut cl_func =
            Function::with_name_signature(UserFuncName::user(0, drop_id.as_u32()), sig);

        {
            let mut builder = FunctionBuilder::new(&mut cl_func, &mut fb_ctx);
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            let ptr0 = builder.block_params(entry)[0];

            // A self-recursive enum (`Cons(i64, L)`) is dropped by a loop, not
            // by recursion: the last self-typed field of the active variant is
            // carried to the next iteration as a block param, so a 1M-node
            // list drops in constant stack instead of overflowing it (A9).
            let self_rec = !module.struct_defs.contains_key(type_name)
                && module.enum_defs.get(type_name).is_some_and(|vs| {
                    vs.iter().any(|v| {
                        v.fields
                            .iter()
                            .any(|f| matches!(f, MirType::Enum(n) if n == type_name))
                    })
                });
            let mut loop_blk = None;
            let mut next_param = None;
            let ptr = if self_rec {
                let lb = builder.create_block();
                builder.append_block_param(lb, types::I64);
                builder.ins().jump(lb, &[ptr0]);
                builder.switch_to_block(lb);
                loop_blk = Some(lb);
                builder.block_params(lb)[0]
            } else {
                ptr0
            };

            // Shared-ownership bail-out. A struct box can be referenced by more
            // than one owner (an array-of-structs dup shares its elements), and
            // this helper frees the struct's FIELDS before it reaches the box --
            // so guarding the box free alone let two owners free the same
            // `str`/array twice. `struct Tree { kids: [Tree] }` corrupted the
            // heap that way. Consume an extra owner and return instead.
            {
                let fid = func_ids["kryos_struct_release_shared"];
                let fref = object_module.declare_func_in_func(fid, builder.func);
                let call = builder.ins().call(fref, &[ptr]);
                let still_shared = builder.inst_results(call)[0];
                let shared_ret = builder.create_block();
                let owned = builder.create_block();
                builder
                    .ins()
                    .brif(still_shared, shared_ret, &[], owned, &[]);
                builder.seal_block(shared_ret);
                builder.switch_to_block(shared_ret);
                builder.ins().return_(&[]);
                builder.seal_block(owned);
                builder.switch_to_block(owned);
            }

            if let Some(struct_def) = module.struct_defs.get(type_name) {
                // Struct drop: free each heap-owning field, then free the struct.
                if let Ok(layout) = compute_struct_layout(struct_def) {
                    for (field_name, field_ty) in struct_def.iter() {
                        let field_offset = layout
                            .field_offsets
                            .iter()
                            .find(|(n, _, _)| n == field_name)
                            .map(|(_, off, _)| *off as i32);
                        if let Some(offset) = field_offset {
                            if field_needs_typed_drop(field_ty) {
                                let field_val =
                                    builder.ins().load(types::I64, MemFlags::new(), ptr, offset);
                                let helper_fn = dummy_helper_fn(type_name);
                                let mut tr = FuncTranslator {
                                    mir_func: &helper_fn,
                                    variables: HashMap::new(),
                                    blocks: HashMap::new(),
                                    func_refs: HashMap::new(),
                                    func_ids: &func_ids,
                                    string_counter: &mut global_str_counter,
                                    string_constants: &mut global_string_constants,
                                    struct_defs: &module.struct_defs,
                                    enum_defs: &module.enum_defs,
                                    borrow_slots: HashMap::new(),
                                    mir_module_trait_methods: &module.trait_vtables,
                                    next_is_mir_exc_check: false,
                                    copy_structs: &module.copy_structs,
                                    user_func_names: &user_func_names,
                                    closure_needs_lock: &closure_needs_lock_set,
                                    owned_copy_locals: HashSet::new(),
                                    exc_exit_block: None,
                                    exc_slots: HashMap::new(),
                                };
                                emit_drop_for_value(field_val, field_ty, &mut builder, &mut tr, &mut object_module)?;
                                continue;
                            }
                            if let MirType::Tuple(tes) = field_ty {
                                let kinds = tes.iter().take(16).enumerate().fold(0i64, |acc, (i, t)| {
                                    let k = match t {
                                        MirType::Str => 1,
                                        MirType::Array(_, _) => 2,
                                        MirType::Map { .. } => 3,
                                        _ => 0,
                                    };
                                    acc | (k << (i * 4))
                                });
                                let field_val =
                                    builder.ins().load(types::I64, MemFlags::new(), ptr, offset);
                                let kv = builder.ins().iconst(types::I64, kinds);
                                let fid = func_ids["kryos_tuple_release"];
                                let fref = object_module.declare_func_in_func(fid, builder.func);
                                builder.ins().call(fref, &[field_val, kv]);
                                continue;
                            }
                            if let MirType::Array(elem, _) = field_ty {
                                let field_val =
                                    builder.ins().load(types::I64, MemFlags::new(), ptr, offset);
                                emit_helper_array_field_free(
                                    &mut builder,
                                    &mut object_module,
                                    &func_ids,
                                    field_val,
                                    elem,
                                );
                                continue;
                            }
                            let free_fn = match field_ty {
                                MirType::Str => Some("kryos_string_free"),
                                MirType::Map { .. } => Some("kryos_map_free"),
                                MirType::Function { .. } | MirType::Shared(_) | MirType::DynTrait(_) => {
                                    Some("kryos_arc_release")
                                }
                                MirType::Struct(n) => {
                                    let dn = format!("__kryos_drop_{n}");
                                    if func_ids.contains_key(&dn) {
                                        // Will resolve below
                                        None
                                    } else {
                                        Some("kryos_free")
                                    }
                                }
                                MirType::Enum(n) => {
                                    let dn = format!("__kryos_drop_{n}");
                                    if func_ids.contains_key(&dn) {
                                        None
                                    } else {
                                        Some("kryos_free")
                                    }
                                }
                                _ => continue,
                            };
                            let field_val =
                                builder.ins().load(types::I64, MemFlags::new(), ptr, offset);
                            if let Some(fn_name) = free_fn {
                                let func_id = func_ids[fn_name];
                                let func_ref =
                                    object_module.declare_func_in_func(func_id, builder.func);
                                builder.ins().call(func_ref, &[field_val]);
                            } else {
                                // Named type drop helper for nested struct/enum.
                                let nested_name = match field_ty {
                                    MirType::Struct(n) | MirType::Enum(n) => {
                                        format!("__kryos_drop_{n}")
                                    }
                                    _ => unreachable!(),
                                };
                                let nested_id = func_ids[&nested_name];
                                let nested_ref =
                                    object_module.declare_func_in_func(nested_id, builder.func);
                                builder.ins().call(nested_ref, &[field_val]);
                            }
                        }
                    }
                }
            } else if let Some(variants) = module.enum_defs.get(type_name) {
                // Enum drop: load tag, dispatch per-variant, free fields.
                let tag = builder.ins().load(types::I64, MemFlags::new(), ptr, 0);
                let merge_block = builder.create_block();
                let no_next = builder.ins().iconst(types::I64, 0);
                if self_rec {
                    builder.append_block_param(merge_block, types::I64);
                }

                for (idx, variant) in variants.iter().enumerate() {
                    let droppable_fields: Vec<(usize, &MirType)> = variant
                        .fields
                        .iter()
                        .enumerate()
                        .filter(|(_, f)| {
                            matches!(
                                f,
                                MirType::Str
                                    | MirType::Array(_, _)
                                    | MirType::Struct(_)
                                    | MirType::Function { .. }
                                    | MirType::Enum(_)
                                    | MirType::Shared(_)
                                    | MirType::Tuple(_)
                                    | MirType::Map { .. }
                            )
                        })
                        .collect();
                    if droppable_fields.is_empty() {
                        continue;
                    }

                    let variant_block = builder.create_block();
                    let skip_block = builder.create_block();

                    let tag_val = builder.ins().iconst(types::I64, idx as i64);
                    let cmp = builder.ins().icmp(
                        cranelift_codegen::ir::condcodes::IntCC::Equal,
                        tag,
                        tag_val,
                    );
                    builder.ins().brif(cmp, variant_block, &[], skip_block, &[]);
                    builder.seal_block(variant_block);

                    builder.switch_to_block(variant_block);
                    let defer_fi = if self_rec {
                        droppable_fields
                            .iter()
                            .rev()
                            .find(|(_, t)| matches!(t, MirType::Enum(n) if n == type_name))
                            .map(|(i, _)| *i)
                    } else {
                        None
                    };
                    let mut deferred = no_next;
                    for (field_idx, field_ty) in &droppable_fields {
                        let offset = ((*field_idx + 1) * 8) as i32;
                        let field_val =
                            builder.ins().load(types::I64, MemFlags::new(), ptr, offset);
                        if defer_fi == Some(*field_idx) {
                            deferred = field_val;
                            continue;
                        }
                        if field_needs_typed_drop(field_ty) {
                            let helper_fn = dummy_helper_fn(type_name);
                            let mut tr = FuncTranslator {
                                mir_func: &helper_fn,
                                variables: HashMap::new(),
                                blocks: HashMap::new(),
                                func_refs: HashMap::new(),
                                func_ids: &func_ids,
                                string_counter: &mut global_str_counter,
                                string_constants: &mut global_string_constants,
                                struct_defs: &module.struct_defs,
                                enum_defs: &module.enum_defs,
                                borrow_slots: HashMap::new(),
                                mir_module_trait_methods: &module.trait_vtables,
                                next_is_mir_exc_check: false,
                                copy_structs: &module.copy_structs,
                                user_func_names: &user_func_names,
                                closure_needs_lock: &closure_needs_lock_set,
                                owned_copy_locals: HashSet::new(),
                                exc_exit_block: None,
                                exc_slots: HashMap::new(),
                            };
                            emit_drop_for_value(field_val, field_ty, &mut builder, &mut tr, &mut object_module)?;
                            continue;
                        }
                        if let MirType::Tuple(tes) = *field_ty {
                            // A tuple payload is a refcounted handle the variant
                            // owns one reference to.
                            let kv = builder.ins().iconst(types::I64, tuple_release_kinds(tes));
                            let fid = func_ids["kryos_tuple_release"];
                            let fref = object_module.declare_func_in_func(fid, builder.func);
                            builder.ins().call(fref, &[field_val, kv]);
                            continue;
                        }
                        if let MirType::Array(elem, _) = *field_ty {
                            emit_helper_array_field_free(
                                &mut builder,
                                &mut object_module,
                                &func_ids,
                                field_val,
                                elem,
                            );
                            continue;
                        }
                        let fn_name = match *field_ty {
                            MirType::Str => "kryos_string_free",
                            MirType::Map { .. } => "kryos_map_free",
                            MirType::Function { .. } | MirType::Shared(_) => "kryos_arc_release",
                            MirType::Struct(ref n) | MirType::Enum(ref n) => {
                                let dn = format!("__kryos_drop_{n}");
                                if func_ids.contains_key(&dn) {
                                    let fid = func_ids[&dn];
                                    let fref =
                                        object_module.declare_func_in_func(fid, builder.func);
                                    builder.ins().call(fref, &[field_val]);
                                    continue;
                                }
                                "kryos_free"
                            }
                            _ => continue,
                        };
                        let fid = func_ids[fn_name];
                        let fref = object_module.declare_func_in_func(fid, builder.func);
                        builder.ins().call(fref, &[field_val]);
                    }
                    if self_rec {
                        builder.ins().jump(merge_block, &[deferred]);
                    } else {
                        builder.ins().jump(merge_block, &[]);
                    }

                    builder.switch_to_block(skip_block);
                    builder.seal_block(skip_block);
                }
                if self_rec {
                    builder.ins().jump(merge_block, &[no_next]);
                } else {
                    builder.ins().jump(merge_block, &[]);
                }
                builder.seal_block(merge_block);
                builder.switch_to_block(merge_block);
                if self_rec {
                    next_param = Some(builder.block_params(merge_block)[0]);
                }
            }

            // Free the struct/enum allocation itself. Header-aware: bails out if
            // another owner still holds the box.
            let free_id = func_ids["kryos_free"];
            let free_ref = object_module.declare_func_in_func(free_id, builder.func);
            builder.ins().call(free_ref, &[ptr]);

            if let (Some(lb), Some(nx)) = (loop_blk, next_param) {
                let done_blk = builder.create_block();
                builder.ins().brif(nx, lb, &[nx], done_blk, &[]);
                builder.switch_to_block(done_blk);
            }
            builder.ins().return_(&[]);
            builder.seal_all_blocks();
            builder.finalize();
        }

        let mut ctx = Context::for_function(cl_func);
        object_module
            .define_function(drop_id, &mut ctx)
            .map_err(CodegenError::Module)?;
    }

    // Map tuple-value drop helpers: one reference to the tuple handle, released
    // by the same typed tuple drop a tuple local gets.
    for (tuple_ty, helper_id) in &map_tuple_drop_ids {
        let mut sig = Signature::new(object_module.isa().default_call_conv());
        sig.params.push(AbiParam::new(types::I64));
        let mut cl_func = Function::with_name_signature(UserFuncName::user(0, helper_id.as_u32()), sig);
        {
            let mut builder = FunctionBuilder::new(&mut cl_func, &mut fb_ctx);
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            let val = builder.block_params(entry)[0];
            let helper_fn = dummy_helper_fn("mapval_tuple");
            let mut tr = FuncTranslator {
                mir_func: &helper_fn,
                variables: HashMap::new(),
                blocks: HashMap::new(),
                func_refs: HashMap::new(),
                func_ids: &func_ids,
                string_counter: &mut global_str_counter,
                string_constants: &mut global_string_constants,
                struct_defs: &module.struct_defs,
                enum_defs: &module.enum_defs,
                borrow_slots: HashMap::new(),
                mir_module_trait_methods: &module.trait_vtables,
                next_is_mir_exc_check: false,
                copy_structs: &module.copy_structs,
                user_func_names: &user_func_names,
                closure_needs_lock: &closure_needs_lock_set,
                owned_copy_locals: HashSet::new(),
                exc_exit_block: None,
                exc_slots: HashMap::new(),
            };
            emit_drop_for_value(val, tuple_ty, &mut builder, &mut tr, &mut object_module)?;
            builder.ins().return_(&[]);
            builder.seal_all_blocks();
            builder.finalize();
        }
        let mut ctx = Context::for_function(cl_func);
        object_module
            .define_function(*helper_id, &mut ctx)
            .map_err(CodegenError::Module)?;
    }

    // `shared` array / map payload typed drops: the handle in the arc's slot,
    // released the way a local of that type is (the arc frees the block).
    for (payload_ty, helper_id) in &arc_typed_drop_ids {
        let mut sig = Signature::new(object_module.isa().default_call_conv());
        sig.params.push(AbiParam::new(types::I64));
        let mut cl_func = Function::with_name_signature(UserFuncName::user(0, helper_id.as_u32()), sig);
        {
            let mut builder = FunctionBuilder::new(&mut cl_func, &mut fb_ctx);
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            let slot = builder.block_params(entry)[0];
            let val = builder.ins().load(types::I64, MemFlags::new(), slot, 0);
            let helper_fn = dummy_helper_fn("arc_payload");
            let mut tr = FuncTranslator {
                mir_func: &helper_fn,
                variables: HashMap::new(),
                blocks: HashMap::new(),
                func_refs: HashMap::new(),
                func_ids: &func_ids,
                string_counter: &mut global_str_counter,
                string_constants: &mut global_string_constants,
                struct_defs: &module.struct_defs,
                enum_defs: &module.enum_defs,
                borrow_slots: HashMap::new(),
                mir_module_trait_methods: &module.trait_vtables,
                next_is_mir_exc_check: false,
                copy_structs: &module.copy_structs,
                user_func_names: &user_func_names,
                closure_needs_lock: &closure_needs_lock_set,
                owned_copy_locals: HashSet::new(),
                exc_exit_block: None,
                exc_slots: HashMap::new(),
            };
            emit_drop_for_value(val, payload_ty, &mut builder, &mut tr, &mut object_module)?;
            builder.ins().return_(&[]);
            builder.seal_all_blocks();
            builder.finalize();
        }
        let mut ctx = Context::for_function(cl_func);
        object_module
            .define_function(*helper_id, &mut ctx)
            .map_err(CodegenError::Module)?;
    }

    // Drop wrappers of self-reaching types: `__kryos_drop_<T>(p)` is
    // `kryos_drop_call(p, &__kryos_dropb_<T>)`, which runs the body and any
    // child drops it triggers from a worklist instead of the native stack.
    for (wrapper_id, body_id) in drop_wrappers {
        let call_conv = object_module.isa().default_call_conv();
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64));
        let mut cl_func =
            Function::with_name_signature(UserFuncName::user(0, wrapper_id.as_u32()), sig);
        {
            let mut builder = FunctionBuilder::new(&mut cl_func, &mut fb_ctx);
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            let p = builder.block_params(entry)[0];
            let body_ref = object_module.declare_func_in_func(body_id, builder.func);
            let body_addr = builder.ins().func_addr(types::I64, body_ref);
            let call_ref =
                object_module.declare_func_in_func(func_ids["kryos_drop_call"], builder.func);
            builder.ins().call(call_ref, &[p, body_addr]);
            builder.ins().return_(&[]);
            builder.seal_all_blocks();
            builder.finalize();
        }
        let mut ctx = Context::for_function(cl_func);
        object_module
            .define_function(wrapper_id, &mut ctx)
            .map_err(CodegenError::Module)?;
    }

    // Arc drop thunks: load the box pointer the arc block holds and release
    // it through the type's drop helper (a plain free when the type has no
    // heap fields).
    for (type_name, thunk_id) in &arc_drop_ids {
        let call_conv = object_module.isa().default_call_conv();
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64));
        let mut cl_func =
            Function::with_name_signature(UserFuncName::user(0, thunk_id.as_u32()), sig);
        {
            let mut builder = FunctionBuilder::new(&mut cl_func, &mut fb_ctx);
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            let slot = builder.block_params(entry)[0];
            let boxed = builder.ins().load(types::I64, MemFlags::new(), slot, 0);
            let helper = format!("__kryos_drop_{type_name}");
            let target = if func_ids.contains_key(&helper) {
                func_ids[&helper]
            } else {
                func_ids["kryos_free"]
            };
            let target_ref = object_module.declare_func_in_func(target, builder.func);
            builder.ins().call(target_ref, &[boxed]);
            builder.ins().return_(&[]);
            builder.seal_all_blocks();
            builder.finalize();
        }
        let mut ctx = Context::for_function(cl_func);
        object_module
            .define_function(*thunk_id, &mut ctx)
            .map_err(CodegenError::Module)?;
    }

    // ISOLATION-TEST 2: per-field loop body (calloc + load/store each field,
    // clone Str fields, leave others as raw copy). No Array branch, no
    // nested Struct clone call. Tests if per-field iteration is correct.
    //
    // Step 48 (overnight): sorted iteration for reproducible builds.
    let mut sorted_clone_ids: Vec<(&String, &FuncId)> = type_clone_ids.iter().collect();
    sorted_clone_ids.sort_by_key(|(k, _)| k.as_str());
    for (type_name, &clone_id) in sorted_clone_ids {
        let call_conv = object_module.isa().default_call_conv();
        let mut sig = Signature::new(call_conv);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));

        let mut cl_func =
            Function::with_name_signature(UserFuncName::user(0, clone_id.as_u32()), sig);

        {
            let mut builder = FunctionBuilder::new(&mut cl_func, &mut fb_ctx);
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            let src = builder.block_params(entry)[0];

            // Null guard.
            let zero = builder.ins().iconst(types::I64, 0);
            let nonnull = builder.ins().icmp(
                cranelift_codegen::ir::condcodes::IntCC::NotEqual,
                src,
                zero,
            );
            let body_block = builder.create_block();
            let null_block = builder.create_block();
            builder
                .ins()
                .brif(nonnull, body_block, &[], null_block, &[]);
            builder.seal_block(null_block);
            builder.switch_to_block(null_block);
            builder.ins().return_(&[zero]);
            builder.seal_block(body_block);
            builder.switch_to_block(body_block);

            let struct_def = module
                .struct_defs
                .get(type_name)
                .expect("type_clone_ids only contains names from struct_defs");
            let layout = compute_struct_layout(struct_def)?;

            let one_v = builder.ins().iconst(types::I64, 1);
            let size_v = builder.ins().iconst(types::I64, layout.total_size as i64);
            // Boxed clone: header-bearing allocation (see kryos_calloc note above).
            let calloc_id = func_ids["kryos_calloc"];
            let calloc_ref = object_module.declare_func_in_func(calloc_id, builder.func);
            let alloc_call = builder.ins().call(calloc_ref, &[one_v, size_v]);
            let dst = builder.inst_results(alloc_call)[0];

            for (field_name, offset, cl_ty) in &layout.field_offsets {
                let field_val = builder
                    .ins()
                    .load(*cl_ty, MemFlags::new(), src, *offset as i32);
                let field_mir_ty = struct_def
                    .iter()
                    .find(|(n, _)| n == field_name)
                    .map(|(_, t)| t);

                let stored_val = match field_mir_ty {
                    Some(MirType::Str) => {
                        let f = func_ids["kryos_string_clone"];
                        let fr = object_module.declare_func_in_func(f, builder.func);
                        let c = builder.ins().call(fr, &[field_val]);
                        builder.inst_results(c)[0]
                    }
                    Some(MirType::Array(_, _)) => {
                        let f = func_ids["kryos_array_clone"];
                        let fr = object_module.declare_func_in_func(f, builder.func);
                        let c = builder.ins().call(fr, &[field_val]);
                        builder.inst_results(c)[0]
                    }
                    Some(MirType::Map { .. }) => {
                        let f = func_ids["kryos_map_clone"];
                        let fr = object_module.declare_func_in_func(f, builder.func);
                        let c = builder.ins().call(fr, &[field_val]);
                        builder.inst_results(c)[0]
                    }
                    Some(MirType::Struct(n)) => {
                        if let Some(&inner_clone_id) = type_clone_ids.get(n) {
                            let fr = object_module
                                .declare_func_in_func(inner_clone_id, builder.func);
                            let c = builder.ins().call(fr, &[field_val]);
                            builder.inst_results(c)[0]
                        } else {
                            field_val
                        }
                    }
                    Some(MirType::Function { .. }) | Some(MirType::Shared(_)) | Some(MirType::DynTrait(_)) => {
                        let f = func_ids["kryos_arc_retain"];
                        let fr = object_module.declare_func_in_func(f, builder.func);
                        builder.ins().call(fr, &[field_val]);
                        field_val
                    }
                    _ => field_val,
                };

                builder
                    .ins()
                    .store(MemFlags::new(), stored_val, dst, *offset as i32);
            }

            builder.ins().return_(&[dst]);
            builder.seal_all_blocks();
            builder.finalize();
        }

        let mut ctx = Context::for_function(cl_func);
        object_module
            .define_function(clone_id, &mut ctx)
            .map_err(CodegenError::Module)?;
    }

    // If the user's main returns void, emit a C-compatible `main` wrapper:
    //   i32 main() { _kryos_main(); return 0; }
    if needs_main_wrapper {
        let call_conv = object_module.isa().default_call_conv();

        // Declare the exported `main` symbol with C signature: () -> i32.
        let mut main_sig = Signature::new(call_conv);
        main_sig.returns.push(AbiParam::new(types::I32));
        let main_id = object_module.declare_function("main", Linkage::Export, &main_sig)?;

        // Build the wrapper function body.
        let kryos_main_id = func_ids["main"]; // points to _kryos_main
        let mut cl_func = Function::with_name_signature(
            UserFuncName::user(0, main_id.as_u32()),
            main_sig.clone(),
        );

        {
            let mut builder = FunctionBuilder::new(&mut cl_func, &mut fb_ctx);
            let entry = builder.create_block();
            builder.switch_to_block(entry);
            builder.append_block_params_for_function_params(entry);

            // Initialize runtime (stack guard, panic hook, etc.).
            let init_sig = Signature::new(call_conv);
            let init_id =
                object_module.declare_function("kryos_rt_init", Linkage::Import, &init_sig)?;
            let init_ref = object_module.declare_func_in_func(init_id, builder.func);
            builder.ins().call(init_ref, &[]);

            // Call _kryos_main().
            let main_func = module
                .functions
                .iter()
                .find(|f| f.name == "main")
                .ok_or_else(|| {
                    CodegenError::Internal(
                        "no `fn main()` found — every Kryos program must define a main function"
                            .to_string(),
                    )
                })?;
            let callee_sig = build_signature(main_func, call_conv);
            let callee_sig_ref = builder.import_signature(callee_sig);
            let callee_ref = object_module.declare_func_in_func(kryos_main_id, builder.func);
            let user_call = builder.ins().call(callee_ref, &[]);

            // Preserve the user's main return value (truncated to i32) so a
            // shell-script `$?` reflects what the program intended. Void
            // user-mains fall through to the 0i32 default.
            let user_ret = if !matches!(main_func.ret_ty, MirType::Void) {
                let rets = builder.inst_results(user_call);
                rets.first().copied()
            } else {
                None
            };

            // Drain + join actor threads, then wait for spawned threads.
            let actor_wait_sig = Signature::new(call_conv);
            let actor_wait_id = object_module.declare_function(
                "kryos_actor_wait_all",
                Linkage::Import,
                &actor_wait_sig,
            )?;
            let actor_wait_ref =
                object_module.declare_func_in_func(actor_wait_id, builder.func);
            builder.ins().call(actor_wait_ref, &[]);

            // Wait for all spawned threads before exiting.
            let wait_sig = {
                let mut s = Signature::new(call_conv);
                s.returns.push(AbiParam::new(types::I64));
                s
            };
            let wait_id = object_module.declare_function(
                "kryos_spawn_wait_all",
                Linkage::Import,
                &wait_sig,
            )?;
            let wait_ref = object_module.declare_func_in_func(wait_id, builder.func);
            builder.ins().call(wait_ref, &[]);

            // Return the user's i64 truncated to i32, or 0 if void.
            let exit_code = match user_ret {
                Some(v) => {
                    let actual_ty = builder.func.dfg.value_type(v);
                    if actual_ty == types::I32 {
                        v
                    } else if actual_ty.is_int() && actual_ty.bits() > 32 {
                        builder.ins().ireduce(types::I32, v)
                    } else if actual_ty.is_int() && actual_ty.bits() < 32 {
                        builder.ins().sextend(types::I32, v)
                    } else {
                        builder.ins().iconst(types::I32, 0)
                    }
                }
                None => builder.ins().iconst(types::I32, 0),
            };
            builder.ins().return_(&[exit_code]);

            builder.seal_all_blocks();
            builder.finalize();

            // Suppress unused-variable warning - sig_ref is consumed by the
            // import but not explicitly referenced after; the builder owns it.
            let _ = callee_sig_ref;
        }

        let mut ctx = Context::for_function(cl_func);
        object_module
            .define_function(main_id, &mut ctx)
            .map_err(CodegenError::Module)?;
    }

    let product = object_module.finish();
    let bytes = product
        .emit()
        .map_err(|e| CodegenError::Internal(format!("{e}")))?;
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Signature builder
// ---------------------------------------------------------------------------

/// Build a Cranelift `Signature` from a MIR function.
pub fn build_signature(func: &MirFunction, call_conv: CallConv) -> Signature {
    let mut sig = Signature::new(call_conv);
    for param in &func.params {
        if let Ok(Some(cl_ty)) = mir_type_to_cl(&param.ty) {
            sig.params.push(AbiParam::new(cl_ty));
        }
    }
    if let Ok(Some(ret_ty)) = mir_type_to_cl(&func.ret_ty) {
        sig.returns.push(AbiParam::new(ret_ty));
    }
    sig
}

// ---------------------------------------------------------------------------
// Function translator
// ---------------------------------------------------------------------------

/// State for translating a single MIR function.
struct FuncTranslator<'a> {
    mir_func: &'a MirFunction,
    /// Maps LocalId -> Cranelift Variable.
    variables: HashMap<u32, Variable>,
    /// Maps BlockId -> Cranelift Block.
    blocks: HashMap<u32, cranelift_codegen::ir::Block>,
    /// Declared function refs in the current Cranelift function.
    func_refs: HashMap<String, cranelift_codegen::ir::FuncRef>,
    /// Access to function ID table.
    func_ids: &'a HashMap<String, FuncId>,
    /// Module-level counter for unique string data section names.
    string_counter: &'a mut u32,
    /// Module-level cache of interned string-literal constants -> the DataId
    /// of their immortal KryosString header. See the doc comment at the
    /// `global_string_constants` declaration site in `compile_module_with_options`.
    string_constants: &'a mut HashMap<String, DataId>,
    /// Struct definitions for layout computation.
    struct_defs: &'a HashMap<String, Vec<(String, MirType)>>,
    /// Enum definitions for tag/payload codegen.
    enum_defs: &'a HashMap<String, Vec<EnumVariantDef>>,
    /// Persistent stack slots for address-taken locals (used by &/&mut).
    /// Maps LocalId -> StackSlot. The variable and slot are kept in sync:
    /// - Before AddrOf: variable value is stored into the slot
    /// - After calls taking a &mut: slot value is loaded back into variable
    borrow_slots: HashMap<u32, cranelift_codegen::ir::StackSlot>,
    /// Trait method vtable map: (concrete_type, trait_name) -> [method_name, ...].
    mir_module_trait_methods: &'a HashMap<(String, String), Vec<String>>,
    /// True while translating an instruction whose IMMEDIATE successor in
    /// the same MIR block is a `kryos_exception_check` call (emitted by
    /// try/catch lowering right after every throwing call inside a try).
    /// The codegen's own post-call unwind safety net is skipped ONLY for
    /// such calls - the MIR check routes to the catch block instead. All
    /// other calls (including ones outside the try in the same function)
    /// keep the net, so a pending exception propagates immediately rather
    /// than being misattributed to a later unrelated try/catch.
    next_is_mir_exc_check: bool,
    /// Structs annotated with `@copy` - assignment deep-copies the struct.
    copy_structs: &'a HashSet<String>,
    /// Names of functions defined by the user (or imported user modules).
    /// Used to suppress builtin-name rewriting when a user fn shadows a
    /// builtin of the same name (e.g. user-defined `index_of(arr, target)`
    /// must not be routed to `kryos_builtin_index_of`).
    user_func_names: &'a HashSet<String>,
    /// Closures (by underlying function name) whose env allocation needs an
    /// extra lock-word slot -- LEDGER item 7b, mirrors the LLVM backend's
    /// `closure_needs_lock`. Consulted by `RValue::Closure` codegen (env
    /// alloc) below; the thunk-body loop that acquires/releases the lock
    /// lives in the module-level compile function, not here.
    closure_needs_lock: &'a HashSet<String>,
    /// `@copy` struct locals that solely own their value (see
    /// `kryos_mir::copy_own`): their scope-exit `Drop` really frees it.
    owned_copy_locals: HashSet<u32>,
    /// The function's one exception early-return block (Z15), created by the
    /// first pending-exception check and filled once by `translate_function`.
    /// Its body is the same at every check site, so emitting it per site grew
    /// a function quadratically (sites x droppable locals) until a ~1600-line
    /// `main` overflowed Cranelift's value numbering.
    exc_exit_block: Option<cranelift_codegen::ir::Block>,
    /// Z15: the stack slot mirroring each local the exception early-return
    /// block drops. The block loads them, so it takes no SSA block parameter
    /// per local (sites x locals jump arguments was still quadratic).
    exc_slots: HashMap<u32, cranelift_codegen::ir::StackSlot>,
}

/// Deep-copy an `@copy` struct value `val` into a freshly calloc'd block,
/// cloning heap-backed fields (arrays/strings/maps) so the copy owns its own
/// data and retaining ref-counted fields. Returns the new pointer. Caller
/// must have verified `sname` is in `struct_defs`.
fn emit_struct_deep_copy<M: Module>(
    sname: &str,
    val: cranelift_codegen::ir::Value,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
    visiting: &mut HashSet<String>,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    // Cycle guard: a struct/enum type graph can be (in)directly
    // self-referential (e.g. a recursive generic `List<T> { Cons(T,
    // List<T>) }`, whose Cons field is correctly typed `MirType::Enum`, not
    // erased). Without this, cloning such a value here recurses into this
    // Rust function (and/or `emit_enum_deep_copy`) once per TYPE-GRAPH
    // level with NO base case -- unconditional, unbounded compile-time
    // Rust recursion that overflows the COMPILER's own stack (verified via
    // KRYOS_TRACE instrumentation: a 2-node List<i64> clone triggered
    // 500k+ nested calls before the guard-page fault, caught by the SAME
    // kryos-rt fault handler linked into the compiler binary itself --
    // hence the misleading "kryos: stack overflow" message appearing to
    // come from a compiled PROGRAM when it was actually the COMPILER
    // crashing during codegen). If we're already in the middle of cloning
    // this exact type one level up the Rust call stack, we've hit a cycle:
    // fall back to sharing the raw pointer for this one occurrence (the
    // SAME safe pass-through non-recursive struct/enum fields already use
    // elsewhere in these two functions) instead of recursing again. This
    // bounds recursion by the number of DISTINCT types in a cycle, not by
    // runtime data depth, and only affects the (rare) case where a cycle
    // is actually present -- every existing non-recursive struct/enum
    // clone is unaffected.
    if !visiting.insert(sname.to_string()) {
        return Ok(val);
    }
    let result = emit_struct_deep_copy_inner(sname, val, builder, translator, module, visiting);
    visiting.remove(sname);
    result
}

fn emit_struct_deep_copy_inner<M: Module>(
    sname: &str,
    val: cranelift_codegen::ir::Value,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
    visiting: &mut HashSet<String>,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    let struct_def = translator
        .struct_defs
        .get(sname)
        .cloned()
        .expect("emit_struct_deep_copy: caller verified struct_defs membership");
    let layout = compute_struct_layout(&struct_def)?;
    let one_val = builder.ins().iconst(types::I64, 1);
    let size_val = builder.ins().iconst(types::I64, layout.total_size as i64);
    let calloc_ref = ensure_func_ref_with_args("kryos_calloc", builder, translator, module, 2)?;
    let alloc_call = builder.ins().call(calloc_ref, &[one_val, size_val]);
    let new_ptr = builder.inst_results(alloc_call)[0];

    for (field_name, offset, cl_ty) in &layout.field_offsets {
        let field_val = builder
            .ins()
            .load(*cl_ty, MemFlags::new(), val, *offset as i32);
        let field_mir_ty = struct_def
            .iter()
            .find(|(n, _)| n == field_name)
            .map(|(_, t)| t);
        let stored_val = match field_mir_ty {
            Some(MirType::Array(elem, _)) => {
                // kryos_array_dup, not a plain header clone: the copy shares
                // ELEMENT handles with the source, so each element needs its
                // own retain or the two arrays' element drops double-free it
                // (a plain clone of `[Token]` let one copy's drop consume the
                // owner count another copy still relied on). Same elem_kind
                // encoding as the struct-literal dup above and the LLVM backend.
                let elem_kind = array_dup_kind(elem.as_ref());
                let dup_ref =
                    ensure_func_ref_with_args("kryos_array_dup", builder, translator, module, 2)?;
                let k = builder.ins().iconst(types::I64, elem_kind);
                let call = builder.ins().call(dup_ref, &[field_val, k]);
                builder.inst_results(call)[0]
            }
            Some(MirType::Str) => {
                let clone_ref = ensure_func_ref_with_args(
                    "kryos_string_clone",
                    builder,
                    translator,
                    module,
                    1,
                )?;
                let call = builder.ins().call(clone_ref, &[field_val]);
                builder.inst_results(call)[0]
            }
            Some(MirType::Map { .. }) => {
                let clone_ref =
                    ensure_func_ref_with_args("kryos_map_clone", builder, translator, module, 1)?;
                let call = builder.ins().call(clone_ref, &[field_val]);
                builder.inst_results(call)[0]
            }
            // H21: share nested struct fields -- but ONLY when the inner
            // struct is itself `@copy`. This must mirror `emit_drop_for_value`'s
            // Struct-field arm exactly (search "@copy structs embedded in a
            // containing struct share field pointers with their original
            // source; skip recursive drop to avoid double-free"): that drop
            // side skips freeing a nested field ONLY when
            // `copy_structs.contains(inner_name)` -- for any NON-@copy nested
            // struct it unconditionally recurses into a REAL free of that
            // field's own malloc'd block. Cranelift represents EVERY struct,
            // nested or not, as its own separate malloc'd block (unlike LLVM,
            // which embeds a nested struct's bytes INLINE in the parent's
            // aggregate -- no separate block to double-free there). So on
            // Cranelift, sharing a NON-@copy nested struct field's pointer
            // double-frees that field's own block when BOTH the original and
            // this copy are later dropped -- regardless of whether the field
            // has any heap CONTENT (a nested `Inner { n: i64 }` with no
            // str/array/map field still crashes, exit 127, because its own
            // block is freed twice). A NON-@copy nested struct that
            // transitively owns heap (`Inner { tag: str }`) doubles-frees
            // both the block AND the str/array/map content the same way.
            // Recursing into `emit_struct_deep_copy` for any non-`@copy`
            // nested struct closes both: it allocates an independent block
            // AND clones/retains that struct's own heap fields (recursively,
            // for structs nested more than one level deep). An `@copy`
            // nested struct is left as a plain share: its drop is skipped
            // entirely by `emit_drop_for_value` (the deliberate "leak on
            // copy" @copy model, gotcha #23), so two copies safely sharing
            // one pointer is exactly what the drop side already assumes.
            Some(MirType::Struct(inner_name)) => {
                if translator.copy_structs.contains(inner_name) {
                    field_val
                } else {
                    emit_struct_deep_copy(inner_name, field_val, builder, translator, module, visiting)?
                }
            }
            // LEDGER "enum-in-struct array rebuild" wave: a Struct field
            // typed Enum had NO arm here at all (fell to `_ => field_val`,
            // a bare pointer share) -- unlike the MirType::Struct arm right
            // above it, which already recurses into a real deep copy for a
            // non-@copy nested struct. Enum boxes are calloc'd blocks with
            // the exact same shared-owner header word Struct boxes have
            // (kryos_struct_retain's own doc comment), so sharing the raw
            // pointer here left BOTH the source struct's field and this
            // deep-copied destination struct's field pointing at the SAME
            // enum box with zero compensating owner -- each side's later
            // independent drop then freed it once, and the common
            // rebuild-array-of-struct-with-enum-field pattern (`push(dest,
            // t)` where `t` holds an enum field) drops it twice:
            // `KRYOS-FREE-DIAG: double free`. Mirrors the Struct arm exactly
            // via the existing `emit_enum_deep_copy` sibling helper.
            Some(MirType::Enum(inner_name)) => {
                emit_enum_deep_copy(inner_name, field_val, builder, translator, module, visiting)?
            }
            // A tuple field (a refcounted KryosArray handle): the copy shares
            // it with its own reference; the struct drop's tuple release is
            // refcount-guarded, so each copy releases one.
            Some(MirType::Tuple(_)) => {
                let retain_ref =
                    ensure_func_ref_with_args("kryos_array_retain_opt", builder, translator, module, 1)?;
                builder.ins().call(retain_ref, &[field_val]);
                field_val
            }
            Some(MirType::Function { .. }) | Some(MirType::Shared(_)) | Some(MirType::DynTrait(_)) => {
                let retain_ref =
                    ensure_func_ref_with_args("kryos_arc_retain", builder, translator, module, 1)?;
                builder.ins().call(retain_ref, &[field_val]);
                field_val
            }
            _ => field_val,
        };
        builder
            .ins()
            .store(MemFlags::new(), stored_val, new_ptr, *offset as i32);
    }
    Ok(new_ptr)
}

/// Deep-copy an enum value so an alias created by array-index/field aliasing
/// (`push(dest, enum_index_or_field_read)`, directly or via one intermediate
/// `let s = arr[i]`) doesn't hand `dest` the SAME raw pointer the source
/// container still holds. Mirrors `emit_struct_deep_copy`: Cranelift
/// represents enums uniformly as raw malloc'd blocks with NO ref_count of
/// their own (`[tag, field0, field1, ...]`, all i64-slotted -- see
/// `RValue::EnumVariant`'s construction and `emit_drop_for_value`'s Enum
/// arm), so two arrays that end up pointing at the same block both free it
/// at teardown -> double-free (Cranelift-only exit 127, correct stdout up to
/// that point; LLVM is immune because reading an enum-typed array element
/// there is inherently a value copy).
///
/// Raw-copies every slot first (already correct on its own for scalar-only
/// variants), then runtime-dispatches on the tag to clone/retain any
/// heap-owning payload field for the ACTIVE variant only -- mirrors
/// `emit_drop_for_value`'s enum arm exactly, but clones instead of frees.
fn emit_enum_deep_copy<M: Module>(
    enum_name: &str,
    val: cranelift_codegen::ir::Value,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
    visiting: &mut HashSet<String>,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    // Cycle guard -- see the identical guard + doc comment on
    // `emit_struct_deep_copy` for the full rationale (verified root cause:
    // a self-referential monomorphized enum, e.g. `List<T> { Cons(T,
    // List<T>) }`, recurses this Rust function into itself with no base
    // case, overflowing the COMPILER's own stack during codegen).
    //
    // At runtime the nested value is a RECURSIVE reference (`Node(Tree, Tree)`
    // reaches `Tree` again): the copy cannot descend into it at compile time,
    // so it SHARES the nested box and takes its own owner of it. Returning the
    // bare pointer left the copy and the source both owning one box (a double
    // free once recursive enums became owned values).
    if !visiting.insert(enum_name.to_string()) {
        let retain_ref = ensure_func_ref_with_args("kryos_struct_retain", builder, translator, module, 1)?;
        builder.ins().call(retain_ref, &[val]);
        return Ok(val);
    }
    let result = emit_enum_deep_copy_inner(enum_name, val, builder, translator, module, visiting);
    visiting.remove(enum_name);
    result
}

fn emit_enum_deep_copy_inner<M: Module>(
    enum_name: &str,
    val: cranelift_codegen::ir::Value,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
    visiting: &mut HashSet<String>,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    let variants = translator
        .enum_defs
        .get(enum_name)
        .cloned()
        .expect("emit_enum_deep_copy: caller verified enum_defs membership");
    let max_fields = variants.iter().map(|v| v.fields.len()).max().unwrap_or(0);
    let total_size = (1 + max_fields) as u32 * 8;

    let one_val = builder.ins().iconst(types::I64, 1);
    let size_val = builder.ins().iconst(types::I64, total_size as i64);
    let calloc_ref = ensure_func_ref_with_args("kryos_calloc", builder, translator, module, 2)?;
    let alloc_call = builder.ins().call(calloc_ref, &[one_val, size_val]);
    let new_ptr = builder.inst_results(alloc_call)[0];

    // Raw-copy every 8-byte slot (tag + all payload slots): correct on its
    // own for scalar (i64/f64/bool) fields, and gives the tag-dispatch below
    // a starting value to overwrite for heap-owning fields.
    for i in 0..(1 + max_fields) {
        let offset = (i * 8) as i32;
        let slot = builder.ins().load(types::I64, MemFlags::new(), val, offset);
        builder.ins().store(MemFlags::new(), slot, new_ptr, offset);
    }

    let is_droppable_field = |f: &MirType| {
        matches!(
            f,
            MirType::Str
                | MirType::Array(_, _)
                | MirType::Map { .. }
                | MirType::Struct(_)
                | MirType::Function { .. }
                | MirType::Enum(_)
                | MirType::Shared(_)
        )
    };
    let has_droppable = variants
        .iter()
        .any(|v| v.fields.iter().any(is_droppable_field));

    if has_droppable {
        let tag = builder.ins().load(types::I64, MemFlags::new(), val, 0);
        let merge_block = builder.create_block();

        for (idx, variant) in variants.iter().enumerate() {
            let clone_fields: Vec<(usize, &MirType)> = variant
                .fields
                .iter()
                .enumerate()
                .filter(|(_, f)| is_droppable_field(f))
                .collect();
            if clone_fields.is_empty() {
                continue;
            }

            let variant_block = builder.create_block();
            let skip_block = builder.create_block();
            let tag_const = builder.ins().iconst(types::I64, idx as i64);
            let is_match = builder.ins().icmp(
                cranelift_codegen::ir::condcodes::IntCC::Equal,
                tag,
                tag_const,
            );
            builder
                .ins()
                .brif(is_match, variant_block, &[], skip_block, &[]);
            builder.seal_block(variant_block);
            builder.switch_to_block(variant_block);

            for (field_idx, field_ty) in &clone_fields {
                let offset = ((*field_idx + 1) * 8) as i32;
                // Slot already holds the raw-copied (aliased) pointer from
                // the block copy above; clone/retain it into an independent
                // instance and overwrite the new block's slot with that.
                let field_val = builder
                    .ins()
                    .load(types::I64, MemFlags::new(), new_ptr, offset);
                let cloned = match field_ty {
                    MirType::Str => {
                        let clone_ref = ensure_func_ref_with_args(
                            "kryos_string_clone",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        let call = builder.ins().call(clone_ref, &[field_val]);
                        builder.inst_results(call)[0]
                    }
                    MirType::Array(elem, _) => {
                        // kryos_array_dup, not a header clone: a clone
                        // SHARES the element handles without retaining them,
                        // so dropping the copy (an env lookup's deep copy of
                        // a closure) freed body elements the original still
                        // held -- the same latent double free the 10-06 wave
                        // fixed in the STRUCT deep copy. Masked until enum
                        // params stopped leaking their entry owner.
                        let elem_kind = array_dup_kind(elem.as_ref());
                        let dup_ref = ensure_func_ref_with_args(
                            "kryos_array_dup",
                            builder,
                            translator,
                            module,
                            2,
                        )?;
                        let k = builder.ins().iconst(types::I64, elem_kind);
                        let call = builder.ins().call(dup_ref, &[field_val, k]);
                        builder.inst_results(call)[0]
                    }
                    MirType::Map { .. } => {
                        let clone_ref = ensure_func_ref_with_args(
                            "kryos_map_clone",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        let call = builder.ins().call(clone_ref, &[field_val]);
                        builder.inst_results(call)[0]
                    }
                    MirType::Function { .. } | MirType::Shared(_) => {
                        let retain_ref = ensure_func_ref_with_args(
                            "kryos_arc_retain",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        builder.ins().call(retain_ref, &[field_val]);
                        field_val
                    }
                    // Nested @copy struct field: shared, not cloned (mirrors
                    // emit_struct_deep_copy's own H21 rule for nested Struct
                    // fields).
                    // The copy SHARES the struct payload's box: give it its own
                    // owner (every struct drop path checks it). A raw share
                    // let the copy and the source both free the box
                    // (`let mut w = w0` of a W { v: E.A(S) } double-freed S).
                    MirType::Struct(_) => {
                        let retain_ref = ensure_func_ref_with_args(
                            "kryos_struct_retain",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        builder.ins().call(retain_ref, &[field_val]);
                        field_val
                    }
                    MirType::Enum(ref inner_name) => {
                        emit_enum_deep_copy(inner_name, field_val, builder, translator, module, visiting)?
                    }
                    _ => field_val,
                };
                builder
                    .ins()
                    .store(MemFlags::new(), cloned, new_ptr, offset);
            }
            builder.ins().jump(merge_block, &[]);
            builder.seal_block(skip_block);
            builder.switch_to_block(skip_block);
        }
        builder.ins().jump(merge_block, &[]);
        builder.seal_block(merge_block);
        builder.switch_to_block(merge_block);
    }

    Ok(new_ptr)
}

/// Translate a MIR function body into Cranelift IR instructions.
pub fn translate_function<M: Module>(
    mir_func: &MirFunction,
    builder: &mut FunctionBuilder,
    func_ids: &HashMap<String, FuncId>,
    module: &mut M,
    struct_defs: &HashMap<String, Vec<(String, MirType)>>,
    enum_defs: &HashMap<String, Vec<EnumVariantDef>>,
    string_counter: &mut u32,
    string_constants: &mut HashMap<String, DataId>,
    trait_vtables: &HashMap<(String, String), Vec<String>>,
    // v1.4: integer `+ - *`, negation and shifts always trap on overflow
    // (`emit_checked_int_op`), so this option no longer changes the code.
    _checked_arithmetic: bool,
    copy_structs: &HashSet<String>,
    user_func_names: &HashSet<String>,
    closure_needs_lock: &HashSet<String>,
) -> Result<(), CodegenError> {

    let mut translator = FuncTranslator {
        mir_func,
        variables: HashMap::new(),
        blocks: HashMap::new(),
        func_refs: HashMap::new(),
        func_ids,
        string_counter,
        string_constants,
        struct_defs,
        enum_defs,
        borrow_slots: HashMap::new(),
        mir_module_trait_methods: trait_vtables,
        next_is_mir_exc_check: false,
        copy_structs,
        user_func_names,
        closure_needs_lock,
        owned_copy_locals: kryos_mir::copy_own::owned_copy_locals(mir_func, copy_structs, struct_defs),
        exc_exit_block: None,
        exc_slots: HashMap::new(),
    };

    // Create Cranelift blocks for each MIR basic block.
    for bb in &mir_func.blocks {
        let cl_block = builder.create_block();
        translator.blocks.insert(bb.id.0, cl_block);
    }

    // Declare variables (locals).
    for (idx, local) in mir_func.locals.iter().enumerate() {
        let var = Variable::from_u32(idx as u32);
        let cl_ty = mir_type_to_cl_or_i64(&local.ty)?;
        builder.declare_var(var, cl_ty);
        translator.variables.insert(local.id.0, var);
    }

    // The MIR tail-call optimization pass rewrites a self-tail-call into
    // `Goto(bb0)`, turning the entry block (bb0) into a loop header. Cranelift
    // forbids the function entry block from having predecessors, so when such a
    // back-edge exists we bind params + init locals in a dedicated setup block
    // that falls through to bb0 (mirrors the LLVM backend's separate `entry:`
    // block). With no back-edge, bb0 stays the entry block exactly as before.
    let bb0_block = translator.blocks[&0];
    let entry_id = mir_func.blocks[0].id.0;
    let has_back_edge_to_entry = mir_func.blocks.iter().skip(1).any(|b| match &b.terminator {
        Terminator::Goto(t) => t.0 == entry_id,
        Terminator::Branch {
            then_block,
            else_block,
            ..
        } => then_block.0 == entry_id || else_block.0 == entry_id,
        _ => false,
    });
    let entry_block = if has_back_edge_to_entry {
        builder.create_block()
    } else {
        bb0_block
    };
    builder.append_block_params_for_function_params(entry_block);
    builder.switch_to_block(entry_block);

    // Bind function parameters to their local variables.
    // Step 45: retain Array / Str / Map parameter values so the function's
    // own reference (matched by drop at scope exit) is balanced against
    // the caller's reference. Without this, every function call drops the
    // arg without a matching retain, leaving rc imbalance.
    for (i, param) in mir_func.params.iter().enumerate() {
        let val = builder.block_params(entry_block)[i];
        // A parameter is a BORROW: the caller holds the reference and drops
        // it (see `consume_call_args`). This used to retain Str/Array/Map
        // params here, claiming the retain was "matched by drop at scope
        // exit" -- nothing matched it, because `emit_named_scope_drops`
        // deliberately skips params, so every call with a heap argument
        // bumped the count for good and the value could never reach rc 0.
        // The LLVM backend never emitted this retain; the two backends now
        // agree. Params cannot be reassigned (E0302), so no interior release
        // observes the missing count, and `let mut copy = param` still
        // retains through `emit_param_source_retain`.
        let retain_fn: Option<&str> = None;
        let final_val = if let Some(fname) = retain_fn {
            let f = ensure_func_ref_with_args(fname, builder, &mut translator, module, 1)?;
            let c = builder.ins().call(f, &[val]);
            builder.inst_results(c)[0]
        } else if let MirType::Struct(sname) = &param.ty {
            // All-scalar @copy struct params: the JIT passes the caller's
            // heap pointer, so a field mutation inside the callee would alias
            // the caller's value (pass-by-reference) - while the LLVM AOT
            // backend passes byval (a copy). Copy at entry so both backends
            // agree on pass-by-value semantics (gotcha #23).
            //
            // Restricted to structs with no heap-backed fields: heap-bearing
            // @copy structs keep the share-on-clone model (and the self-host
            // parser threads `Parser { tokens: [Token], .. }` through every
            // p_* call - copying it at entry clones the token array millions
            // of times and OOMs stage-1). Non-@copy structs (e.g. the
            // self-host LowerCtx) intentionally keep aliasing.
            let all_scalar = translator.struct_defs.get(sname).is_some_and(|def| {
                def.iter().all(|(_, t)| {
                    !matches!(
                        t,
                        MirType::Array(_, _)
                            | MirType::Str
                            | MirType::Map { .. }
                            | MirType::Struct(_)
                            | MirType::Enum(_)
                            | MirType::Function { .. }
                            | MirType::Shared(_)
                            | MirType::DynTrait(_)
                    )
                })
            });
            if all_scalar && translator.copy_structs.contains(sname) {
                emit_struct_deep_copy(sname, val, builder, &mut translator, module, &mut HashSet::new())?
            } else {
                val
            }
        } else {
            val
        };
        let var = translator.variables[&param.local.0];
        builder.def_var(var, final_val);
    }

    // Initialize non-parameter locals to zero.
    let param_ids: std::collections::HashSet<u32> =
        mir_func.params.iter().map(|p| p.local.0).collect();
    for local in &mir_func.locals {
        if !param_ids.contains(&local.id.0) {
            let cl_ty = mir_type_to_cl_or_i64(&local.ty)?;
            let zero = if is_float_type(cl_ty) {
                if cl_ty == types::F32 {
                    builder.ins().f32const(0.0)
                } else {
                    builder.ins().f64const(0.0)
                }
            } else {
                builder.ins().iconst(cl_ty, 0)
            };
            let var = translator.variables[&local.id.0];
            builder.def_var(var, zero);
        }
    }
    let has_exc_checks = mir_func.blocks.iter().any(|bb| {
        bb.instructions.iter().any(|i| matches!(i, Instruction::Assign { value, .. } if call_needs_exc_check(value)))
    });
    if has_exc_checks {
        for (id, _) in exception_cleanup_locals(&translator) {
            let slot = builder.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                8,
                3,
            ));
            // An owned parameter (round 64) is live from entry: its owner is
            // taken before any call. Every other cleanup local starts dead.
            let init = if param_ids.contains(&id) {
                builder.use_var(translator.variables[&id])
            } else {
                builder.ins().iconst(types::I64, 0)
            };
            builder.ins().stack_store(init, slot, 0);
            translator.exc_slots.insert(id, slot);
        }
    }

    // Ownership round U: every address-taken local gets its borrow slot up
    // front, holding the local's entry value, so each definition of it in any
    // block (in whatever order blocks are translated) keeps the slot current.
    for bb in &mir_func.blocks {
        for instr in &bb.instructions {
            if let Instruction::Assign { value: RValue::AddrOf { local, .. }, .. } = instr {
                if translator.borrow_slots.contains_key(&local.0) {
                    continue;
                }
                let Some(&var) = translator.variables.get(&local.0) else { continue };
                let cl_ty = mir_func
                    .locals
                    .iter()
                    .find(|l| l.id == *local)
                    .and_then(|l| mir_type_to_cl(&l.ty).ok().flatten())
                    .unwrap_or(types::I64);
                let slot_size = if cl_ty == types::I128 { 16 } else { 8 };
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    slot_size,
                    0,
                ));
                let cur = builder.use_var(var);
                builder.ins().stack_store(cur, slot, 0);
                translator.borrow_slots.insert(local.0, slot);
            }
        }
    }

    // Emit trace_enter at the start of the function for stack trace support.
    emit_trace_enter(mir_func, builder, &mut translator, module)?;

    // If params/locals were set up in a separate block (because bb0 is a TCO
    // loop header), fall through into bb0 now and switch to it, so bb0's body
    // and the tail-call back-edges that target it live in a block that is
    // allowed to have predecessors.
    if has_back_edge_to_entry {
        builder.ins().jump(bb0_block, &[]);
        builder.switch_to_block(bb0_block);
    }

    // Translate the entry block's instructions (we already switched to it).
    translate_block_body(&mir_func.blocks[0], builder, &mut translator, module)?;

    // Translate remaining blocks.
    for bb in mir_func.blocks.iter().skip(1) {
        let cl_block = translator.blocks[&bb.id.0];
        builder.switch_to_block(cl_block);
        translate_block_body(bb, builder, &mut translator, module)?;
        check_value_limit(&builder.func.dfg, &mir_func.name)?;
    }
    if let Some(b) = translator.exc_exit_block {
        emit_exception_exit_block(b, builder, &mut translator, module)?;
    }

    Ok(())
}

/// Translate a single basic block's instructions and terminator.
fn translate_block_body<M: Module>(
    bb: &BasicBlock,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<(), CodegenError> {
    for (i, instr) in bb.instructions.iter().enumerate() {
        translator.next_is_mir_exc_check = bb
            .instructions
            .get(i + 1)
            .map(is_mir_exc_check)
            .unwrap_or(false);
        translate_instruction(instr, builder, translator, module)?;
    }
    translator.next_is_mir_exc_check = false;
    translate_terminator(&bb.terminator, builder, translator, module)?;
    Ok(())
}

/// True for the `kryos_exception_check` flag call that try/catch lowering
/// emits immediately after every throwing call inside a try block.
fn is_mir_exc_check(inst: &Instruction) -> bool {
    matches!(inst, Instruction::Assign { value: RValue::Call { func, .. }, .. }
        if func == "kryos_exception_check")
}

// ---------------------------------------------------------------------------
// Instruction translation
// ---------------------------------------------------------------------------

#[allow(clippy::collapsible_match)]
fn translate_instruction<M: Module>(
    instr: &Instruction,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<(), CodegenError> {
    match instr {
        Instruction::Assign { dest, value } => {
            let mut val = translate_rvalue(value, builder, translator, module, Some(*dest))?;
            // A map read of a struct/enum value that found nothing returns 0;
            // hand out the runtime's zero box instead of a null box the next
            // field read dereferences (`m["missing"].name` segfaulted).
            if let RValue::Call { func, .. } = value {
                if func == "kryos_map_get" || func == "kryos_map_get_str" {
                    let agg = translator
                        .mir_func
                        .locals
                        .iter()
                        .find(|l| l.id == *dest)
                        .is_some_and(|l| matches!(l.ty, MirType::Struct(_) | MirType::Enum(_)));
                    if let (true, Some(v)) = (agg, val) {
                        let f = ensure_func_ref_with_args(
                            "kryos_box_or_zero",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        let c = builder.ins().call(f, &[v]);
                        val = Some(builder.inst_results(c)[0]);
                    }
                }
            }
            let mut deferred_mirror = None;
            if let Some(val) = val {
                let var = translator.variables.get(&dest.0).copied().ok_or_else(|| {
                    CodegenError::Internal(format!("undefined local _{}", dest.0))
                })?;

                // Coerce the value to the declared variable type if they differ
                // (e.g. a call returning I32 assigned to a Void/I64 temp).
                let dest_ty = mir_type_to_cl_or_i64(
                    &translator
                        .mir_func
                        .locals
                        .iter()
                        .find(|l| l.id == *dest)
                        .map(|l| l.ty.clone())
                        .unwrap_or(MirType::I64),
                )?;
                let val_ty = builder.func.dfg.value_type(val);
                let coerced = if val_ty != dest_ty {
                    if is_float_type(dest_ty) && is_float_type(val_ty) {
                        // Float width change (f64 value into an f32 local --
                        // e.g. an f32-adapted literal -- or vice versa). The
                        // int-width branches below would ireduce/sextend a
                        // FLOAT value: a verifier error.
                        if dest_ty.bits() < val_ty.bits() {
                            builder.ins().fdemote(dest_ty, val)
                        } else {
                            builder.ins().fpromote(dest_ty, val)
                        }
                    } else if is_float_type(dest_ty) && !is_float_type(val_ty) {
                        // Int -> float: bitcast to reinterpret bits as float.
                        // Runtime builtins like kryos_builtin_float return f64
                        // bits packed into an i64 at the C ABI level.
                        builder.ins().bitcast(dest_ty, MemFlags::new(), val)
                    } else if !is_float_type(dest_ty) && is_float_type(val_ty) {
                        // Float -> int: bitcast to pack float bits into an int.
                        builder.ins().bitcast(dest_ty, MemFlags::new(), val)
                    } else if val_ty.bits() < dest_ty.bits() {
                        builder.ins().sextend(dest_ty, val)
                    } else if val_ty.bits() > dest_ty.bits() {
                        builder.ins().ireduce(dest_ty, val)
                    } else {
                        val
                    }
                } else {
                    val
                };
                builder.def_var(var, coerced);
                // Round 65 (V65-2): when this call gets the post-call check
                // below, the dest's cleanup slot is filled only on its
                // continue path, as on LLVM: a callee that threw returned
                // 0, and the exception exit must still release what the
                // slot held before (`s = f(..)` with `s` already owning).
                if translator.next_is_mir_exc_check || !call_needs_exc_check(value) {
                    mirror_exc_slot(builder, translator, dest.0, coerced);
                } else {
                    deferred_mirror = Some(coerced);
                }
            }

            // After a function call, reload all borrowed locals from their
            // persistent stack slots, since the callee may have mutated them
            // through a &mut reference.
            if matches!(value, RValue::Call { .. } | RValue::CallIndirect { .. }) {
                for (&local_id, &slot) in &translator.borrow_slots {
                    if let Some(&var) = translator.variables.get(&local_id) {
                        let cl_ty = translator
                            .mir_func
                            .locals
                            .iter()
                            .find(|l| l.id.0 == local_id)
                            .and_then(|l| mir_type_to_cl(&l.ty).ok().flatten())
                            .unwrap_or(types::I64);
                        let reloaded = builder.ins().stack_load(cl_ty, slot, 0);
                        builder.def_var(var, reloaded);
                        mirror_exc_slot(builder, translator, local_id, reloaded);
                    }
                }
            }

            // Check the thread-local exception state after every user
            // function call.  If an exception is pending, return immediately
            // to propagate the unwind toward the nearest try/catch up the
            // call stack.  Skipped only when the MIR already placed its own
            // check right after this call (throwing call inside a try) - 
            // that check routes to the catch block instead of returning.
            if !translator.next_is_mir_exc_check {
                // `assert_eq` is only skipped when it matches the true
                // builtin intrinsic's own arity (exactly 2 args, dispatched
                // below as `kryos_builtin_assert_eq`, which aborts and never
                // returns). Any other arg count -- e.g. `std::test`'s 3-arg
                // `assert_eq(actual, expected, msg)` -- is a real function
                // call that can throw and return normally, so it must still
                // get the post-call check. See the matching comment on
                // `is_unwind_source` in kryos-mir/src/lower.rs.
                let should_check = call_needs_exc_check(value);
                if should_check {
                    let check_ref = ensure_func_ref_with_args(
                        "kryos_exception_check",
                        builder,
                        translator,
                        module,
                        0,
                    )?;
                    let check_call = builder.ins().call(check_ref, &[]);
                    let has_exc = builder.inst_results(check_call)[0];

                    let zero = builder.ins().iconst(types::I64, 0);
                    let is_pending = builder.ins().icmp(IntCC::NotEqual, has_exc, zero);

                    let exc_return_block = match translator.exc_exit_block {
                        Some(b) => b,
                        None => {
                            let b = builder.create_block();
                            translator.exc_exit_block = Some(b);
                            b
                        }
                    };
                    let continue_block = builder.create_block();
                    // Round 64: the unnamed statement temps owned at this call
                    // (MIR's `exception_call_temps`) are released on this
                    // call's own path into the shared exit block, which drops
                    // named locals only.
                    let temps: Vec<(u32, MirType)> = translator
                        .mir_func
                        .attributes
                        .exception_call_temps
                        .iter()
                        .find(|(d, _)| *d == dest.0)
                        .map(|(_, t)| t.clone())
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|id| {
                            translator
                                .mir_func
                                .locals
                                .iter()
                                .find(|l| l.id.0 == id)
                                .map(|l| (id, l.ty.clone()))
                        })
                        .filter(|(id, ty)| {
                            translator.variables.contains_key(id)
                                && kryos_mir::ir::exception_cleanup_kind(ty, true)
                        })
                        .collect();
                    let pending_target = if temps.is_empty() {
                        exc_return_block
                    } else {
                        builder.create_block()
                    };

                    builder
                        .ins()
                        .brif(is_pending, pending_target, &[], continue_block, &[]);

                    if !temps.is_empty() {
                        builder.switch_to_block(pending_target);
                        builder.seal_block(pending_target);
                        for (id, ty) in temps.iter().rev() {
                            let val = builder.use_var(translator.variables[id]);
                            let zero = builder.ins().iconst(types::I64, 0);
                            let nonnull = builder.ins().icmp(IntCC::NotEqual, val, zero);
                            let do_drop = builder.create_block();
                            let after = builder.create_block();
                            builder.ins().brif(nonnull, do_drop, &[], after, &[]);
                            builder.switch_to_block(do_drop);
                            builder.seal_block(do_drop);
                            emit_drop_for_value(val, ty, builder, translator, module)?;
                            builder.ins().jump(after, &[]);
                            builder.switch_to_block(after);
                            builder.seal_block(after);
                        }
                        builder.ins().jump(exc_return_block, &[]);
                    }

                    // Continue normal execution.
                    builder.switch_to_block(continue_block);
                    builder.seal_block(continue_block);
                    if let Some(v) = deferred_mirror.take() {
                        mirror_exc_slot(builder, translator, dest.0, v);
                    }
                }
            }
        }
        Instruction::ArcRetain { ptr } => {
            let func_ref = ensure_func_ref("kryos_arc_retain", builder, translator, module)?;
            let val = builder.use_var(translator.variables[&ptr.0]);
            builder.ins().call(func_ref, &[val]);
        }
        Instruction::ArcRelease { ptr } => {
            let func_ref = ensure_func_ref("kryos_arc_release", builder, translator, module)?;
            let val = builder.use_var(translator.variables[&ptr.0]);
            builder.ins().call(func_ref, &[val]);
        }
        Instruction::Drop { local } => {
            let local_ty = translator
                .mir_func
                .locals
                .iter()
                .find(|l| l.id == *local)
                .map(|l| l.ty.clone());

            if let Some(ref ty) = local_ty {
                if let Some(&var) = translator.variables.get(&local.0) {
                    let val = builder.use_var(var);
                    match ty {
                        kryos_mir::ir::MirType::Str => {
                            let free_ref = ensure_func_ref_with_args(
                                "kryos_string_free",
                                builder,
                                translator,
                                module,
                                1,
                            )?;
                            builder.ins().call(free_ref, &[val]);
                        }
                        kryos_mir::ir::MirType::Function { .. }
                        | kryos_mir::ir::MirType::Shared(_)
                        | kryos_mir::ir::MirType::DynTrait(_) => {
                            // ARC-managed; release our reference. (A trait
                            // object's last release runs `kryos_dyn_drop`,
                            // which releases the data it owns.)
                            let release_ref = ensure_func_ref_with_args(
                                "kryos_arc_release",
                                builder,
                                translator,
                                module,
                                1,
                            )?;
                            builder.ins().call(release_ref, &[val]);
                        }
                        kryos_mir::ir::MirType::Struct(ref sname) => {
                            // @copy structs: SKIP the drop, matching the LLVM
                            // backend (codegen.rs Drop lowering + the no-op
                            // __kryos_drop_<copy> helper). @copy copies share
                            // field pointers on both backends -- a returned
                            // MirType aliases the callee's/checker's storage;
                            // real-dropping any copy frees fields every other
                            // owner still references (the 1215 over-free class
                            // in the merged self-host compile: fn-exit drops of
                            // ctx_operand_ty results in lower_binop). The
                            // "retain fields at every copy" invariant this
                            // drop relied on does not hold at return/array/map
                            // boundaries, and enforcing it at MIR level
                            // miscompiles the JIT's value model. Cost of the
                            // skip: bounded leak-on-copy -- identical to the
                            // LLVM backend's long-standing model, and header
                            // churn is absorbed by the type-stable pools.
                            if !translator.copy_structs.contains(sname) {
                                emit_drop_for_value(val, ty, builder, translator, module)?;
                            } else if translator.owned_copy_locals.contains(&local.0) {
                                // The sole owner of its value (copy_own): a
                                // copy is a deep copy, so nothing else points
                                // at this box or its str fields.
                                emit_drop_for_value(val, ty, builder, translator, module)?;
                                let zero = builder.ins().iconst(types::I64, 0);
                                builder.def_var(var, zero);
                                mirror_exc_slot(builder, translator, local.0, zero);
                            }
                        }
                        kryos_mir::ir::MirType::Enum(_) => {
                            // Runtime variant-aware Drop: dispatch on tag to
                            // free heap-owning payload fields.
                            emit_drop_for_value(val, ty, builder, translator, module)?;
                        }
                        kryos_mir::ir::MirType::Array(_, _) => {
                            // Drop array elements, then free the array.
                            emit_drop_for_value(val, ty, builder, translator, module)?;
                        }
                        kryos_mir::ir::MirType::Map { .. } => {
                            // `emit_drop_for_value` already handles Map (calls
                            // kryos_map_free) but this outer match never routed
                            // to it -- a map-typed local's Drop silently did
                            // NOTHING on Cranelift (fell into the `_ => {}`
                            // catch-all below), so its header+entries buffer
                            // was never freed at all on this backend regardless
                            // of MIR-level drop-insertion correctness.
                            emit_drop_for_value(val, ty, builder, translator, module)?;
                        }
                        kryos_mir::ir::MirType::Tuple(_) => {
                            emit_drop_for_value(val, ty, builder, translator, module)?;
                        }
                        _ => {}
                    }
                    // G3-N8: the local is dead and its value released; the
                    // exception exit block must not release it again. Its
                    // cleanup slot (only present in a function with exception
                    // checks) still held the freed pointer, so a block-scoped
                    // local dropped at its scope end was freed twice by a
                    // later throw. Normal-path SSA values are untouched.
                    if translator.exc_slots.contains_key(&local.0) {
                        let zero = builder.ins().iconst(types::I64, 0);
                        mirror_exc_slot(builder, translator, local.0, zero);
                    }
                }
            }
        }
        Instruction::DropIfNe { old, new, ty, retained_by_store, .. } => {
            // Guarded drop for an overwritten container slot / struct field
            // holding a Struct/Enum value (LEDGER item 49). `old` is a
            // plain I64 local holding the raw handle read back before the
            // store; only Struct/Enum `ty` does anything -- other types
            // are a defensive no-op (never emitted by lower.rs today).
            // Also a replaced TUPLE array element, and a replaced array of
            // tuples (type-directed like the rest; both are plain handles).
            // A replaced map too (lower.rs `type_array_releases`): its typed
            // drop releases the keys and values the untyped release left.
            if matches!(ty, MirType::Struct(_) | MirType::Enum(_) | MirType::Map { .. })
                || kryos_mir::ir::tuple_array_elem_releasable(ty)
                || matches!(ty, MirType::Array(e, _) if kryos_mir::ir::array_overwrite_elem_releasable(e))
            {
                if let Some(&old_var) = translator.variables.get(&old.0) {
                    let old_val = builder.use_var(old_var);
                    let new_val = translate_operand(new, builder, translator, module)?;
                    // Reconcile widths defensively -- both should already be
                    // I64 (Struct/Enum handles are always plain pointers at
                    // the MIR operand level; see operand_cranelift_type),
                    // but a mismatched class would trip the verifier on icmp.
                    let old_cty = builder.func.dfg.value_type(old_val);
                    let new_cty = builder.func.dfg.value_type(new_val);
                    let (old_val, new_val) = if old_cty != new_cty {
                        if old_cty.bits() < new_cty.bits() {
                            (builder.ins().sextend(new_cty, old_val), new_val)
                        } else if new_cty.bits() < old_cty.bits() {
                            (old_val, builder.ins().sextend(old_cty, new_val))
                        } else {
                            (old_val, new_val)
                        }
                    } else {
                        (old_val, new_val)
                    };
                    let ne = builder.ins().icmp(IntCC::NotEqual, old_val, new_val);
                    let drop_block = builder.create_block();
                    let after_block = builder.create_block();
                    builder.ins().brif(ne, drop_block, &[], after_block, &[]);
                    builder.seal_block(drop_block);
                    builder.switch_to_block(drop_block);
                    if *retained_by_store {
                        // Cranelift's `kryos_array_set`/`kryos_map_insert(_str)`
                        // codegen unconditionally retains a Struct/Enum 3rd
                        // argument (LEDGER item 44 WAVE 1's compensating
                        // fix), which nothing else ever balances for an
                        // unnamed/inline enum RHS -- see the field's own doc
                        // comment on `Instruction::DropIfNe`. The retain adds
                        // AT MOST one extra unit (nothing else retains a
                        // Struct/Enum value reaching this exact position),
                        // and the SLOT'S VERY FIRST occupant (the array/map's
                        // own initializer, never routed through
                        // kryos_array_set/kryos_map_insert) carries NO extra
                        // unit at all -- so the two histories can leave `old`
                        // at either refcount, and a fixed "call the full drop
                        // twice" is wrong for the un-retained history (it
                        // double-frees an already-recycled box, caught live
                        // by KRYOS_FREE_DIAG). Neutralize whichever extra
                        // unit MIGHT be there with one explicit
                        // `kryos_struct_release_shared` call (a same-history
                        // no-op when there wasn't one -- it only decrements
                        // when the count is already >0), THEN do exactly one
                        // normal drop: by the time that runs, `old` is
                        // provably back to sole ownership either way, so a
                        // single `emit_drop_for_value` is correct for BOTH
                        // histories.
                        let release_shared_ref = ensure_func_ref_with_args(
                            "kryos_struct_release_shared", builder, translator, module, 1,
                        )?;
                        builder.ins().call(release_shared_ref, &[old_val]);
                    }
                    emit_drop_for_value(old_val, ty, builder, translator, module)?;
                    builder.ins().jump(after_block, &[]);
                    builder.seal_block(after_block);
                    builder.switch_to_block(after_block);
                }
            }
        }
        Instruction::StoreField {
            object,
            field,
            value,
        } => {
            // Store a value into a struct field at its computed offset.
            let ptr = translate_operand(object, builder, translator, module)?;
            let val = translate_operand(value, builder, translator, module)?;

            // Tuple field assignment (`t.0 = v`): tuples are a KryosArray at
            // runtime (see RValue::Tuple and the tuple field-READ path), so the
            // write must go through kryos_array_set by numeric index. The
            // struct-layout path below doesn't recognize MirType::Tuple and fell
            // to the offset-0 fallback, silently discarding the write on JIT
            // (AOT was correct) -- a real JIT/AOT divergence on `let mut t`.
            let tuple_idx = match object {
                Operand::Local(id) => translator
                    .mir_func
                    .locals
                    .iter()
                    .find(|l| l.id == *id)
                    .and_then(|l| match &l.ty {
                        MirType::Tuple(_) => field.parse::<i64>().ok(),
                        // `arr[i].0 = v` / `m[k].0 = v`: the element read is
                        // typed Ptr(Tuple) and is the same tuple handle (the
                        // store fell to the offset-0 path and was lost).
                        MirType::Ptr(inner) if matches!(inner.as_ref(), MirType::Tuple(_)) => {
                            field.parse::<i64>().ok()
                        }
                        _ => None,
                    }),
                _ => None,
            };
            if let Some(idx) = tuple_idx {
                let val_ty = builder.func.dfg.value_type(val);
                let val_i64 = if is_float_type(val_ty) {
                    builder.ins().bitcast(types::I64, MemFlags::new(), val)
                } else if val_ty.is_int() && val_ty.bits() < 64 {
                    builder.ins().sextend(types::I64, val)
                } else {
                    val
                };
                let idx_val = builder.ins().iconst(types::I64, idx);
                let set_ref =
                    ensure_func_ref_with_args("kryos_array_set", builder, translator, module, 3)?;
                builder.ins().call(set_ref, &[ptr, idx_val, val_i64]);
                return Ok(());
            }

            // Determine the struct type from the object operand.
            // Also handle Ptr(Struct(name)) - a heap box pointer to a struct
            // (e.g. an array element returned by kryos_array_get).
            let struct_name = match object {
                Operand::Local(id) => translator
                    .mir_func
                    .locals
                    .iter()
                    .find(|l| l.id == *id)
                    .and_then(|l| match &l.ty {
                        MirType::Struct(name) => Some(name.clone()),
                        MirType::Ptr(inner) => match inner.as_ref() {
                            MirType::Struct(name) => Some(name.clone()),
                            _ => None,
                        },
                        _ => None,
                    }),
                _ => None,
            };

            if let Some(name) = struct_name {
                if let Some(struct_def) = translator.struct_defs.get(&name) {
                    let layout = compute_struct_layout(struct_def)?;
                    if let Some((_, offset, cl_ty)) =
                        layout.field_offsets.iter().find(|(n, _, _)| n == field)
                    {
                        // Coerce value to the field's Cranelift type if needed.
                        let val_ty = builder.func.dfg.value_type(val);
                        let coerced = if val_ty != *cl_ty {
                            if is_float_type(val_ty) && !is_float_type(*cl_ty) {
                                builder.ins().bitcast(*cl_ty, MemFlags::new(), val)
                            } else if !is_float_type(val_ty) && is_float_type(*cl_ty) {
                                builder.ins().bitcast(*cl_ty, MemFlags::new(), val)
                            } else if val_ty.bits() < cl_ty.bits() {
                                builder.ins().sextend(*cl_ty, val)
                            } else if val_ty.bits() > cl_ty.bits() {
                                builder.ins().ireduce(*cl_ty, val)
                            } else {
                                val
                            }
                        } else {
                            val
                        };
                        builder
                            .ins()
                            .store(MemFlags::new(), coerced, ptr, *offset as i32);
                    } else {
                        eprintln!(
                            "warning: StoreField '{}' not found in struct '{}'",
                            field, name
                        );
                    }
                } else {
                    eprintln!("warning: StoreField struct '{}' not in struct_defs", name);
                }
            } else {
                // Fallback: store at offset 0 (useful for dynamic/untyped stores).
                eprintln!(
                    "warning: StoreField '{}' on unknown struct type — storing at offset 0",
                    field
                );
                builder.ins().store(MemFlags::new(), val, ptr, 0);
            }
        }
        Instruction::StoreDeref { ptr, value } => {
            // Store a value through a reference/pointer.
            let ptr_val = translate_operand(ptr, builder, translator, module)?;
            let val = translate_operand(value, builder, translator, module)?;
            builder.ins().store(MemFlags::new(), val, ptr_val, 0);
            // Round 29: the pointer may be an address-taken local's borrow slot
            // (`r = &mut v; if c { *r = 7 }`). Its SSA variable was reloaded only
            // after calls, so a later `v` read the stale value. Reload every
            // borrowed local from its slot, as after a call.
            let borrowed: Vec<(u32, cranelift_codegen::ir::StackSlot)> =
                translator.borrow_slots.iter().map(|(&id, &slot)| (id, slot)).collect();
            for (local_id, slot) in borrowed {
                if let Some(&var) = translator.variables.get(&local_id) {
                    let cl_ty = translator
                        .mir_func
                        .locals
                        .iter()
                        .find(|l| l.id.0 == local_id)
                        .and_then(|l| mir_type_to_cl(&l.ty).ok().flatten())
                        .unwrap_or(types::I64);
                    let reloaded = builder.ins().stack_load(cl_ty, slot, 0);
                    builder.def_var(var, reloaded);
                    mirror_exc_slot(builder, translator, local_id, reloaded);
                }
            }
        }
        Instruction::Nop => {}
        Instruction::DebugLine(line) => {
            // Source-level debugger hook: notify the runtime debug controller
            // of the line about to execute. Only ever present when the `kryos
            // dap` path instrumented lowering, so normal builds emit nothing.
            let dbg_ref = ensure_func_ref_void("kryos_dbg_line", builder, translator, module, 1)?;
            let line_val = builder.ins().iconst(types::I64, *line as i64);
            builder.ins().call(dbg_ref, &[line_val]);
        }
        Instruction::Spawn { func, args } => {
            // Get the function reference and its address as i64.
            let func_ref =
                ensure_func_ref_with_args(func, builder, translator, module, args.len())?;
            let fn_ptr = builder.ins().func_addr(types::I64, func_ref);

            // Cooperative tasks (generated by `coop_spawn`, prefixed
            // `__coopspawn_`) route to the cooperative executor so that
            // `await` / `coop_yield` inside them interleave with other tasks,
            // instead of `kryos_spawn`'s truly-parallel OS thread.
            // G4 round 30: a cooperative task (`coop_spawn`, `__coopspawn_`)
            // takes its captures exactly like an OS-thread spawn (the LLVM
            // backend already did): it runs inside `coop_run`, after the
            // spawning function may have returned and freed its locals, so a
            // str / array / map handed over raw was read (and written) after
            // free on this backend only.
            let spawn_target = if func.starts_with("__coopspawn_") {
                "kryos_coop_spawn"
            } else {
                "kryos_spawn"
            };

            if args.is_empty() {
                // Zero args: kryos_spawn(fn_ptr, null, 0)
                let null_ptr = builder.ins().iconst(types::I64, 0);
                let zero = builder.ins().iconst(types::I64, 0);
                let spawn_ref =
                    ensure_func_ref_with_args(spawn_target, builder, translator, module, 3)?;
                builder.ins().call(spawn_ref, &[fn_ptr, null_ptr, zero]);
            } else {
                // Pack args into a stack slot: [arg0, arg1, ...]
                let slot_size = (args.len() * 8) as u32;
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    slot_size,
                    0,
                ));
                let args_ptr = builder.ins().stack_addr(types::I64, slot, 0);

                for (i, arg_op) in args.iter().enumerate() {
                    let val = translate_operand(arg_op, builder, translator, module)?;
                    // Clone heap-typed args so the spawned thread owns its copies.
                    let arg_ty = match arg_op {
                        Operand::Local(id) => translator
                            .mir_func
                            .locals
                            .iter()
                            .find(|l| l.id == *id)
                            .map(|l| l.ty.clone()),
                        _ => None,
                    };
                    let store_val = match arg_ty.as_ref() {
                        Some(MirType::Str) => {
                            let f = ensure_func_ref_with_args(
                                "kryos_string_clone",
                                builder,
                                translator,
                                module,
                                1,
                            )?;
                            let c = builder.ins().call(f, &[val]);
                            builder.inst_results(c)[0]
                        }
                        Some(MirType::Array(elem, _)) => {
                            // Deep dup (elements cloned per kind), not a bare
                            // header clone: the parent's elem-typed release of
                            // its own array could otherwise free element
                            // strings/arrays the spawned OS thread still reads.
                            // `kryos_array_dup`'s own encoding (1 = str/array/map
                            // header, 4 = struct box). G4 round 7: this used 2 for an
                            // array element (an ARC-box retain on an array header)
                            // and 3 for a map element (no retain at all).
                            let elem_kind: i64 = array_dup_kind(elem.as_ref());
                            let f = ensure_func_ref_with_args(
                                "kryos_array_dup",
                                builder,
                                translator,
                                module,
                                2,
                            )?;
                            let k = builder.ins().iconst(types::I64, elem_kind);
                            let c = builder.ins().call(f, &[val, k]);
                            builder.inst_results(c)[0]
                        }
                        // 1.4.1: an unnamed map argument of a spawn-block
                        // wrapper is the thread snapshot MIR just made for it
                        // (deep, owned by nobody else); the parent releases its
                        // reference after the spawn, so the thread takes one.
                        // A second, shallow snapshot here shared the deep one's
                        // value boxes, which both maps then freed.
                        Some(MirType::Map { .. })
                            if func.starts_with("__spawn_")
                                && matches!(arg_op, Operand::Local(id) if translator
                                    .mir_func
                                    .locals
                                    .iter()
                                    .any(|l| l.id == *id && l.name.is_none())) =>
                        {
                            let f = ensure_func_ref_with_args("kryos_map_clone", builder, translator, module, 1)?;
                            let c = builder.ins().call(f, &[val]);
                            builder.inst_results(c)[0]
                        }
                        Some(MirType::Map { key, value }) => {
                            // A real SNAPSHOT, not kryos_map_clone (which is a
                            // retain -- a SHARED handle). A map shared with an
                            // OS thread violated the documented spawn contract
                            // ("assignments inside the block do not mutate the
                            // parent": a spawned `m[k] = v` WAS visible to the
                            // parent while array/struct captures were not) and
                            // raced the non-atomic bucket table across threads.
                            let kind_of = |t: &MirType| -> i64 {
                                match t {
                                    MirType::Str => 1,
                                    MirType::Array(_, _) => 2,
                                    MirType::Map { .. } => 3,
                                    // A dup of an array of STRUCTS is a header clone that
                                    // shares the element boxes, so the copy must add an
                                    // owner or the source's element-free releases boxes the
                                    // copy still points at.
                                    MirType::Struct(_) => 4,
                                    MirType::Function { .. } | MirType::Shared(_) => 5,
                                    _ => 0,
                                }
                            };
                            let kk =
                                builder.ins().iconst(types::I64, kind_of(key.as_ref()));
                            let vk =
                                builder.ins().iconst(types::I64, kind_of(value.as_ref()));
                            let f = ensure_func_ref_with_args(
                                "kryos_map_snapshot",
                                builder,
                                translator,
                                module,
                                3,
                            )?;
                            let c = builder.ins().call(f, &[val, kk, vk]);
                            builder.inst_results(c)[0]
                        }
                        Some(MirType::Function { .. }) | Some(MirType::Shared(_)) => {
                            let f = ensure_func_ref_with_args(
                                "kryos_arc_retain",
                                builder,
                                translator,
                                module,
                                1,
                            )?;
                            builder.ins().call(f, &[val]);
                            val
                        }
                        // A STRUCT capture passed its raw shared pointer: the
                        // spawned thread aliased the spawning frame's struct
                        // (and its heap fields), so a per-iteration capture
                        // (`let wgc = wg` then `spawn { .. wgc .. }`, the
                        // canonical WaitGroup idiom) was freed by the loop's
                        // scope-end drop before the thread ran -- corrupt
                        // array headers / segfaults at 10+ threads. Deep-copy
                        // into a fresh block (heap fields cloned, nested
                        // structs shared -- so an AtomicInt inside keeps its
                        // shared cell) so the THREAD owns its capture.
                        Some(MirType::Struct(sname))
                            if translator.struct_defs.contains_key(sname.as_str()) =>
                        {
                            let sname = sname.clone();
                            let mut visiting = HashSet::new();
                            emit_struct_deep_copy(
                                &sname,
                                val,
                                builder,
                                translator,
                                module,
                                &mut visiting,
                            )?
                        }
                        // An ENUM capture is ALWAYS a heap pointer on this
                        // backend (kryos_calloc'd by RValue::EnumVariant), so
                        // an unhandled Enum arm here fell through to `_ =>
                        // val`: the raw shared pointer, no clone. MIR still
                        // treats the arg as borrowed by `spawn` and runs its
                        // normal scope-end `drop(_N)` right after -- which
                        // freed the box while the spawned OS thread could
                        // still be about to read it. Because the freed
                        // allocation is immediately reused by the NEXT loop
                        // iteration's same-size `kryos_calloc`, every closure
                        // that lost the race read whichever iteration's value
                        // last occupied that address (observed as all four
                        // threads printing the FINAL iteration's value,
                        // `30 30 30 30`, with a `10`/`20` occasionally
                        // sneaking in if a thread ran before the reuse).
                        // Deep-copy into a fresh box (mirrors the Struct arm
                        // above and the LLVM backend's Enum handling) so the
                        // THREAD owns an independent copy.
                        Some(MirType::Enum(ename))
                            if translator.enum_defs.contains_key(ename.as_str()) =>
                        {
                            let ename = ename.clone();
                            let mut visiting = HashSet::new();
                            emit_enum_deep_copy(
                                &ename,
                                val,
                                builder,
                                translator,
                                module,
                                &mut visiting,
                            )?
                        }
                        // A tuple (a refcounted array handle; a thread
                        // snapshot or a float box built for this spawn): the
                        // thread takes its own reference, released by the
                        // wrapper when it returns, so the spawning frame can
                        // release its own (1.4.1).
                        Some(MirType::Tuple(_)) => {
                            let f = ensure_func_ref_with_args(
                                "kryos_array_retain_opt",
                                builder,
                                translator,
                                module,
                                1,
                            )?;
                            builder.ins().call(f, &[val]);
                            val
                        }
                        _ => val,
                    };
                    builder
                        .ins()
                        .store(MemFlags::trusted(), store_val, args_ptr, (i * 8) as i32);
                }

                let count = builder.ins().iconst(types::I64, args.len() as i64);
                let spawn_ref =
                    ensure_func_ref_with_args(spawn_target, builder, translator, module, 3)?;
                builder.ins().call(spawn_ref, &[fn_ptr, args_ptr, count]);
            }
        }
        Instruction::Send { channel, value } => {
            let ch_val = builder.use_var(translator.variables[&channel.0]);
            let v_val = builder.use_var(translator.variables[&value.0]);

            // Clone heap-typed values before sending to prevent double-free.
            // The runtime copies the raw i64; without cloning, both sender
            // and receiver hold the same pointer and both will free it.
            let val_ty = translator
                .mir_func
                .locals
                .iter()
                .find(|l| l.id == *value)
                .map(|l| l.ty.clone());

            let send_val = match val_ty.as_ref() {
                Some(MirType::Str) => {
                    let f = ensure_func_ref_with_args(
                        "kryos_string_clone",
                        builder,
                        translator,
                        module,
                        1,
                    )?;
                    let c = builder.ins().call(f, &[v_val]);
                    builder.inst_results(c)[0]
                }
                // An array of tuples: the receiver's copy owns its own
                // reference to each tuple.
                Some(MirType::Array(elem, _)) if kryos_mir::ir::tuple_array_elem_releasable(elem) => {
                    let f = ensure_func_ref_with_args(
                        "kryos_array_dup",
                        builder,
                        translator,
                        module,
                        2,
                    )?;
                    let k = builder.ins().iconst(types::I64, array_dup_kind(elem));
                    let c = builder.ins().call(f, &[v_val, k]);
                    builder.inst_results(c)[0]
                }
                Some(MirType::Array(_, _)) => {
                    let f = ensure_func_ref_with_args(
                        "kryos_array_clone",
                        builder,
                        translator,
                        module,
                        1,
                    )?;
                    let c = builder.ins().call(f, &[v_val]);
                    builder.inst_results(c)[0]
                }
                Some(MirType::Map { .. }) => {
                    let f = ensure_func_ref_with_args(
                        "kryos_map_clone",
                        builder,
                        translator,
                        module,
                        1,
                    )?;
                    let c = builder.ins().call(f, &[v_val]);
                    builder.inst_results(c)[0]
                }
                Some(MirType::Function { .. }) | Some(MirType::Shared(_)) => {
                    let f = ensure_func_ref_with_args(
                        "kryos_arc_retain",
                        builder,
                        translator,
                        module,
                        1,
                    )?;
                    builder.ins().call(f, &[v_val]);
                    v_val
                }
                _ => v_val,
            };

            let send_ref =
                ensure_func_ref_with_args("kryos_chan_send_i64", builder, translator, module, 2)?;
            builder.ins().call(send_ref, &[ch_val, send_val]);
        }
        Instruction::Receive { dest, channel } => {
            let ch_val = builder.use_var(translator.variables[&channel.0]);
            let recv_ref =
                ensure_func_ref_with_args("kryos_chan_recv_i64", builder, translator, module, 1)?;
            let call = builder.ins().call(recv_ref, &[ch_val]);
            let result = builder.inst_results(call)[0];
            let var = translator.variables[&dest.0];
            builder.def_var(var, result);
            mirror_exc_slot(builder, translator, dest.0, result);
        }
        Instruction::ActorSpawn {
            dest,
            dispatch_fn,
            state,
        } => {
            // Get dispatch function pointer as i64.
            let func_ref = ensure_func_ref_with_args(dispatch_fn, builder, translator, module, 1)?;
            let fn_ptr = builder.ins().func_addr(types::I64, func_ref);
            let state_val = translate_operand(state, builder, translator, module)?;
            // Call kryos_actor_spawn_i64(fn_ptr, state).
            let spawn_ref =
                ensure_func_ref_with_args("kryos_actor_spawn_i64", builder, translator, module, 2)?;
            let call = builder.ins().call(spawn_ref, &[fn_ptr, state_val]);
            let result = builder.inst_results(call)[0];
            let var = translator.variables[&dest.0];
            builder.def_var(var, result);
            mirror_exc_slot(builder, translator, dest.0, result);
        }
        Instruction::ActorSend {
            actor,
            handler_tag,
            args,
        } => {
            let actor_val = builder.use_var(translator.variables[&actor.0]);
            // Lock to prevent message interleaving.
            let lock_ref =
                ensure_func_ref_with_args("kryos_actor_lock_i64", builder, translator, module, 1)?;
            builder.ins().call(lock_ref, &[actor_val]);
            // Send handler tag.
            let tag_val = builder.ins().iconst(types::I64, *handler_tag as i64);
            let send_ref =
                ensure_func_ref_with_args("kryos_actor_send_i64", builder, translator, module, 2)?;
            builder.ins().call(send_ref, &[actor_val, tag_val]);
            // Send each argument (clone heap-typed values to prevent double-free).
            for arg in args {
                let val = translate_operand(arg, builder, translator, module)?;
                let arg_ty = match arg {
                    Operand::Local(id) => translator
                        .mir_func
                        .locals
                        .iter()
                        .find(|l| l.id == *id)
                        .map(|l| l.ty.clone()),
                    _ => None,
                };
                let send_val = match arg_ty.as_ref() {
                    Some(MirType::Str) => {
                        let f = ensure_func_ref_with_args(
                            "kryos_string_clone",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        let c = builder.ins().call(f, &[val]);
                        builder.inst_results(c)[0]
                    }
                    Some(MirType::Array(elem, _)) if kryos_mir::ir::tuple_array_elem_releasable(elem) => {
                        let f = ensure_func_ref_with_args(
                            "kryos_array_dup",
                            builder,
                            translator,
                            module,
                            2,
                        )?;
                        let k = builder.ins().iconst(types::I64, array_dup_kind(elem));
                        let c = builder.ins().call(f, &[val, k]);
                        builder.inst_results(c)[0]
                    }
                    // 1.4.1 round 11 (finding 5): the message's array takes
                    // its own reference to every element, so the sender may
                    // release its snapshot (a shallow clone shared them).
                    Some(MirType::Array(elem, _)) => {
                        let f = ensure_func_ref_with_args(
                            "kryos_array_dup",
                            builder,
                            translator,
                            module,
                            2,
                        )?;
                        let k = builder.ins().iconst(types::I64, array_dup_kind(elem));
                        let c = builder.ins().call(f, &[val, k]);
                        builder.inst_results(c)[0]
                    }
                    Some(MirType::Map { .. }) => {
                        let f = ensure_func_ref_with_args(
                            "kryos_map_clone",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        let c = builder.ins().call(f, &[val]);
                        builder.inst_results(c)[0]
                    }
                    Some(MirType::Function { .. }) | Some(MirType::Shared(_)) => {
                        let f = ensure_func_ref_with_args(
                            "kryos_arc_retain",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        builder.ins().call(f, &[val]);
                        val
                    }
                    _ => val,
                };
                // The mailbox carries raw i64 slots; an f64 message argument
                // (literal or local) must be bit-reinterpreted, not passed as
                // f64 into the i64-signature send (verifier error).
                // V39-6: a `bool` (i8) or narrower integer is widened likewise
                // (a `true` literal reached the send as i8: verifier error).
                let vt = builder.func.dfg.value_type(send_val);
                let send_val = if vt == types::F64 {
                    builder.ins().bitcast(types::I64, MemFlags::new(), send_val)
                } else if vt == types::F32 {
                    let w = builder.ins().bitcast(types::I32, MemFlags::new(), send_val);
                    builder.ins().uextend(types::I64, w)
                } else if vt.is_int() && vt.bits() < 64 {
                    // V40-3: widen by the value's signedness. An unannotated
                    // handler parameter reached through a generic is a full
                    // i64 and reads the slot as is (`i8` -100 printed 156).
                    if matches!(arg_ty, Some(MirType::I8 | MirType::I16 | MirType::I32)) {
                        builder.ins().sextend(types::I64, send_val)
                    } else {
                        builder.ins().uextend(types::I64, send_val)
                    }
                } else {
                    send_val
                };
                builder.ins().call(send_ref, &[actor_val, send_val]);
            }
            // Unlock.
            let unlock_ref = ensure_func_ref_with_args(
                "kryos_actor_unlock_i64",
                builder,
                translator,
                module,
                1,
            )?;
            builder.ins().call(unlock_ref, &[actor_val]);
        }
        Instruction::ActorStateLoad {
            dest,
            state_ptr,
            field_offset,
        } => {
            // Load from state_ptr + field_offset * 8. State slots are 8 bytes;
            // load with the DEST's type so an f64 field reinterprets the slot
            // as f64 (an I64 load fed `iadd` on f64 operands - verifier error).
            let ptr_val = builder.use_var(translator.variables[&state_ptr.0]);
            let offset_bytes = (*field_offset as i32) * 8;
            let dest_is_f64 = translator
                .mir_func
                .locals
                .iter()
                .find(|l| l.id == *dest)
                .is_some_and(|l| matches!(l.ty, MirType::F64));
            let load_ty = if dest_is_f64 { types::F64 } else { types::I64 };
            let loaded = builder
                .ins()
                .load(load_ty, MemFlags::new(), ptr_val, offset_bytes);
            let var = translator.variables[&dest.0];
            builder.def_var(var, loaded);
            mirror_exc_slot(builder, translator, dest.0, loaded);
        }
        Instruction::ActorStateStore {
            state_ptr,
            field_offset,
            value,
        } => {
            // Store value to state_ptr + field_offset * 8.
            let ptr_val = builder.use_var(translator.variables[&state_ptr.0]);
            let val = translate_operand(value, builder, translator, module)?;
            let offset_bytes = (*field_offset as i32) * 8;
            builder
                .ins()
                .store(MemFlags::new(), val, ptr_val, offset_bytes);
        }
    }
    Ok(())
}

/// Coerce an operand to a KryosString handle. If the operand is already a
/// string, return it directly. Otherwise, convert via the appropriate runtime
/// function (int -> kryos_builtin_to_string, float -> kryos_f64_to_string,
/// bool -> kryos_bool_to_string).
fn coerce_to_string<M: Module>(
    operand: &Operand,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    if is_string_operand(operand, &translator.mir_func.locals) {
        return translate_operand(operand, builder, translator, module);
    }
    let mut val = translate_operand(operand, builder, translator, module)?;
    let to_str_fn = if is_bool_operand(operand, &translator.mir_func.locals) {
        let val_ty = builder.func.dfg.value_type(val);
        if val_ty.is_int() && val_ty.bits() < 64 {
            val = builder.ins().sextend(types::I64, val);
        }
        "kryos_bool_to_string"
    } else if is_float_operand(operand, &translator.mir_func.locals) {
        "kryos_f64_to_string"
    } else {
        let unsigned = is_unsigned_operand(operand, &translator.mir_func.locals);
        let val_ty = builder.func.dfg.value_type(val);
        if val_ty.is_int() && val_ty.bits() < 64 {
            // Unsigned narrow ints must ZERO-extend (sextend would print
            // u8 200 as -56).
            val = if unsigned {
                builder.ins().uextend(types::I64, val)
            } else {
                builder.ins().sextend(types::I64, val)
            };
        }
        // A 64-bit unsigned value must print its true unsigned decimal, not
        // the signed reinterpretation (u64::MAX -> 18446744073709551615, not
        // -1). Narrow unsigned types are already zero-extended above, so the
        // unsigned formatter is correct for them too.
        if unsigned {
            "kryos_u64_to_string"
        } else {
            "kryos_builtin_to_string"
        }
    };
    if to_str_fn == "kryos_f64_to_string" {
        val = promote_f32_to_f64(val, builder);
    }
    let to_str_ref = ensure_func_ref_with_args(to_str_fn, builder, translator, module, 1)?;
    let call = builder.ins().call(to_str_ref, &[val]);
    Ok(builder.inst_results(call)[0])
}

/// The `kryos_f64_to_string` runtime fn (and every other f64-signature runtime
/// helper) expects an f64 argument. A value that is statically `f32` (e.g.
/// `let g: f32 = 1.5 as f32`) must be widened with `fpromote` first, or the
/// Cranelift verifier rejects the call ("arg 0 has type f32, expected f64") --
/// a hard JIT codegen crash on code the LLVM/AOT backend compiles fine. No-op
/// for values already f64.
fn promote_f32_to_f64(
    val: cranelift_codegen::ir::Value,
    builder: &mut FunctionBuilder,
) -> cranelift_codegen::ir::Value {
    if builder.func.dfg.value_type(val) == types::F32 {
        builder.ins().fpromote(types::F64, val)
    } else {
        val
    }
}

// ---------------------------------------------------------------------------
// RValue translation
// ---------------------------------------------------------------------------

fn translate_rvalue<M: Module>(
    rvalue: &RValue,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
    dest: Option<LocalId>,
) -> Result<Option<cranelift_codegen::ir::Value>, CodegenError> {
    match rvalue {
        RValue::Use(operand) => {
            let val = translate_operand(operand, builder, translator, module)?;

            // If the source is a @copy struct, deep-copy: malloc + field copy.
            if let Operand::Local(id) = operand {
                let struct_name = translator
                    .mir_func
                    .locals
                    .iter()
                    .find(|l| l.id == *id)
                    .and_then(|l| match &l.ty {
                        MirType::Struct(name) => Some(name.clone()),
                        _ => None,
                    });
                if let Some(ref sname) = struct_name {
                    if translator.copy_structs.contains(sname)
                        && translator.struct_defs.contains_key(sname)
                    {
                        let new_ptr = emit_struct_deep_copy(
                            sname,
                            val,
                            builder,
                            translator,
                            module,
                            &mut HashSet::new(),
                        )?;
                        return Ok(Some(new_ptr));
                    }
                }
            }

            Ok(Some(val))
        }

        RValue::ConstInt(n) => {
            // Determine target type from dest local, default to I64.
            let cl_ty = dest
                .and_then(|d| {
                    translator
                        .mir_func
                        .locals
                        .iter()
                        .find(|l| l.id == d)
                        .and_then(|l| mir_type_to_cl(&l.ty).ok().flatten())
                })
                .unwrap_or(types::I64);
            let val = builder.ins().iconst(cl_ty, *n);
            Ok(Some(val))
        }

        RValue::ConstFloat(n) => {
            let cl_ty = dest
                .and_then(|d| {
                    translator
                        .mir_func
                        .locals
                        .iter()
                        .find(|l| l.id == d)
                        .and_then(|l| mir_type_to_cl(&l.ty).ok().flatten())
                })
                .unwrap_or(types::F64);
            let val = if cl_ty == types::F32 {
                builder.ins().f32const(*n as f32)
            } else {
                builder.ins().f64const(*n)
            };
            Ok(Some(val))
        }

        RValue::ConstBool(b) => {
            let val = builder.ins().iconst(types::I8, *b as i64);
            Ok(Some(val))
        }

        RValue::ConstString(s) => {
            // Immortal static header, interned by content -- see
            // `emit_string_literal`'s doc comment (leak fix: this used to
            // call kryos_string_new fresh on every evaluation).
            let handle = emit_string_literal(s, builder, translator, module)?;
            Ok(Some(handle))
        }

        RValue::ConstNone => {
            let val = builder.ins().iconst(types::I64, 0);
            Ok(Some(val))
        }

        RValue::BinOp { op, left, right } => {
            let mut lhs = translate_operand(left, builder, translator, module)?;
            let mut rhs = translate_operand(right, builder, translator, module)?;
            let lhs_bits0 = builder.func.dfg.value_type(lhs).bits();
            let rhs_bits0 = builder.func.dfg.value_type(rhs).bits();
            let lhs_ty = type_of_operand_hint(left, &translator.mir_func.locals);
            let rhs_ty = type_of_operand_hint(right, &translator.mir_func.locals);
            let is_float = is_float_type(lhs_ty);
            // Unsigned if either operand is an unsigned integer type. Drives
            // udiv/urem, unsigned comparison, logical shift-right, and
            // zero-extension below - signed ops on a u64 above i64::MAX give
            // silently wrong results.
            let is_unsigned = is_unsigned_operand(left, &translator.mir_func.locals)
                || is_unsigned_operand(right, &translator.mir_func.locals);

            // Coerce integer operands to the same width before the operation.
            // Each operand extends per ITS OWN signedness: an unsigned narrow
            // value ZERO-extends, a signed one SIGN-extends. Using the combined
            // `is_unsigned` flag (true if EITHER operand is unsigned) zero-
            // extended a SIGNED narrow operand in a mixed pair -- `i8(-5) +
            // u16(1000)` widened -5's byte pattern to 251 and gave 1251 instead
            // of 995 (silent miscompile). The narrower operand is the only one
            // that gets extended (the wider already spans the result width).
            let lhs_unsigned = is_unsigned_operand(left, &translator.mir_func.locals);
            let rhs_unsigned = is_unsigned_operand(right, &translator.mir_func.locals);
            if !is_float && !is_float_type(rhs_ty) {
                let lhs_actual = builder.func.dfg.value_type(lhs);
                let rhs_actual = builder.func.dfg.value_type(rhs);
                if lhs_actual != rhs_actual {
                    if lhs_actual.bits() < rhs_actual.bits() {
                        lhs = if lhs_unsigned {
                            builder.ins().uextend(rhs_actual, lhs)
                        } else {
                            builder.ins().sextend(rhs_actual, lhs)
                        };
                    } else {
                        rhs = if rhs_unsigned {
                            builder.ins().uextend(lhs_actual, rhs)
                        } else {
                            builder.ins().sextend(lhs_actual, rhs)
                        };
                    }
                }
            }

            // Reconcile the ACTUAL Cranelift value class (int vs float)
            // against `is_float`, the dispatch decision derived purely from
            // the left operand's MIR type hint. The hint can be stale for a
            // generic method's erased return: a multi-param generic method
            // whose receiver is itself the result of ANOTHER generic method
            // call that permutes type params (e.g. `swap(self: Pair<A,B>)
            // -> Pair<B,A>`) keeps its declared return as the pre-generic
            // placeholder (i64) even when the concrete field is f64 -- so
            // `pair.get_first() == 2.5` hints the call i64 while the RHS
            // literal is genuinely f64. Cranelift's verifier is strict about
            // matching operand classes for icmp/fcmp (unlike the LLVM
            // backend, whose `coerce_value` already bitcasts every mismatched
            // binop operand pair the same way), so bitcast whichever actual
            // value disagrees with `is_float` to match. This is a raw bit
            // reinterpretation -- not a numeric convert -- consistent with
            // the erased-slot representation used throughout the generic
            // value model, and only ever fires on a class mismatch that
            // would otherwise trip the verifier, so it cannot change the
            // result of an already-well-typed comparison.
            for v in [&mut lhs, &mut rhs] {
                let actual = builder.func.dfg.value_type(*v);
                if actual.is_float() != is_float && actual.bits() == 64 {
                    let target = if is_float { types::F64 } else { types::I64 };
                    *v = builder.ins().bitcast(target, MemFlags::new(), *v);
                }
            }

            // String operations: dispatch to runtime instead of integer ops.
            let is_string = is_string_operand(left, &translator.mir_func.locals)
                || is_string_operand(right, &translator.mir_func.locals);

            if is_string && *op == MirBinOp::Add {
                let concat_ref = ensure_func_ref_with_args(
                    "kryos_string_concat",
                    builder,
                    translator,
                    module,
                    2,
                )?;
                let call = builder.ins().call(concat_ref, &[lhs, rhs]);
                return Ok(Some(builder.inst_results(call)[0]));
            }

            if is_string && (*op == MirBinOp::Eq || *op == MirBinOp::Neq) {
                let eq_ref =
                    ensure_func_ref_with_args("kryos_string_eq", builder, translator, module, 2)?;
                let call = builder.ins().call(eq_ref, &[lhs, rhs]);
                let raw = builder.inst_results(call)[0];
                // kryos_string_eq returns Rust `bool` (1 byte). The declared
                // ABI return type depends on the pipeline: AOT declares i8,
                // JIT declares i64. Normalize to a single-byte boolean so
                // subsequent bitwise ops don't mix widths.
                let raw_ty = builder.func.dfg.value_type(raw);
                let eq_val = if raw_ty == types::I8 {
                    raw
                } else {
                    let masked = builder.ins().band_imm(raw, 1);
                    builder.ins().ireduce(types::I8, masked)
                };
                if *op == MirBinOp::Neq {
                    // Invert the boolean: xor with 1 (both i8).
                    let one = builder.ins().iconst(types::I8, 1);
                    let neq = builder.ins().bxor(eq_val, one);
                    return Ok(Some(neq));
                }
                return Ok(Some(eq_val));
            }

            if is_string
                && matches!(
                    *op,
                    MirBinOp::Lt | MirBinOp::Gt | MirBinOp::LtEq | MirBinOp::GtEq
                )
            {
                let cmp_ref = ensure_func_ref_with_args(
                    "kryos_string_compare",
                    builder,
                    translator,
                    module,
                    2,
                )?;
                let call = builder.ins().call(cmp_ref, &[lhs, rhs]);
                let cmp_val = builder.inst_results(call)[0];
                let zero = builder.ins().iconst(types::I64, 0);
                let icc = match *op {
                    MirBinOp::Lt => IntCC::SignedLessThan,
                    MirBinOp::Gt => IntCC::SignedGreaterThan,
                    MirBinOp::LtEq => IntCC::SignedLessThanOrEqual,
                    MirBinOp::GtEq => IntCC::SignedGreaterThanOrEqual,
                    _ => unreachable!(),
                };
                return Ok(Some(builder.ins().icmp(icc, cmp_val, zero)));
            }

            // Power: dispatch to runtime (kryos_ipow for int, kryos_fpow for float).
            if *op == MirBinOp::Pow {
                let (fn_name, needs_f64_sig) = if is_float {
                    ("kryos_fpow", true)
                } else {
                    ("kryos_ipow", false)
                };
                if needs_f64_sig {
                    let func_ref = ensure_func_ref_f64(fn_name, builder, translator, module, 2)?;
                    let call = builder.ins().call(func_ref, &[lhs, rhs]);
                    return Ok(Some(builder.inst_results(call)[0]));
                } else {
                    let func_ref =
                        ensure_func_ref_with_args(fn_name, builder, translator, module, 2)?;
                    let call = builder.ins().call(func_ref, &[lhs, rhs]);
                    return Ok(Some(builder.inst_results(call)[0]));
                }
            }

            // Float modulo: call runtime kryos_fmod.
            if *op == MirBinOp::Mod && is_float {
                let func_ref = ensure_func_ref_f64("kryos_fmod", builder, translator, module, 2)?;
                let call = builder.ins().call(func_ref, &[lhs, rhs]);
                return Ok(Some(builder.inst_results(call)[0]));
            }

            // Integer division/modulo: emit a runtime check before the actual
            // div/rem instruction, which otherwise raises a hardware exception
            // (silent crash) on the trap cases. Signed division has TWO trap
            // cases (zero divisor AND `MIN / -1`); UNSIGNED division only
            // traps on a zero divisor - the MIN/-1 overflow is a signed
            // concept, and applying the signed guard to unsigned operands
            // would falsely trap legitimate divisions like 2^63 / (2^64-1).
            if !is_float && (*op == MirBinOp::Div || *op == MirBinOp::Mod) {
                if is_unsigned {
                    let check_ref = ensure_func_ref_with_args(
                        "kryos_check_div_zero_i64",
                        builder,
                        translator,
                        module,
                        1,
                    )?;
                    let rhs_ty = builder.func.dfg.value_type(rhs);
                    let rhs_wide = if rhs_ty.is_int() && rhs_ty.bits() < 64 {
                        builder.ins().uextend(types::I64, rhs)
                    } else {
                        rhs
                    };
                    builder.ins().call(check_ref, &[rhs_wide]);
                } else {
                    let check_ref = ensure_func_ref_with_args(
                        "kryos_check_sdiv_i64",
                        builder,
                        translator,
                        module,
                        3,
                    )?;
                    // Widen operands to i64 for the runtime check (all-i64
                    // ABI); pass the operand width so the check uses the
                    // right MIN.
                    let lhs_ty = builder.func.dfg.value_type(lhs);
                    let lhs_wide = if lhs_ty.is_int() && lhs_ty.bits() < 64 {
                        builder.ins().sextend(types::I64, lhs)
                    } else {
                        lhs
                    };
                    let rhs_ty = builder.func.dfg.value_type(rhs);
                    let rhs_wide = if rhs_ty.is_int() && rhs_ty.bits() < 64 {
                        builder.ins().sextend(types::I64, rhs)
                    } else {
                        rhs
                    };
                    let bits = builder
                        .ins()
                        .iconst(types::I64, i64::from(lhs_ty.bits().min(64)));
                    builder.ins().call(check_ref, &[lhs_wide, rhs_wide, bits]);
                }
            }

            if !is_float
                && !is_string
                && matches!(op, MirBinOp::Add | MirBinOp::Sub | MirBinOp::Mul | MirBinOp::Shl | MirBinOp::Shr)
            {
                // v1.4 decision 2: integer `+ - *` trap on overflow and a shift by
                // the width or more traps, at the type the result is held in.
                let lhs_unsigned_k = is_unsigned_operand(left, &translator.mir_func.locals);
                let rhs_unsigned_k = is_unsigned_operand(right, &translator.mir_func.locals);
                let op_unsigned = if lhs_bits0 > rhs_bits0 {
                    lhs_unsigned_k
                } else if rhs_bits0 > lhs_bits0 {
                    rhs_unsigned_k
                } else {
                    lhs_unsigned_k || rhs_unsigned_k
                };
                let dest_shape = dest
                    .and_then(|d| translator.mir_func.locals.iter().find(|l| l.id == d))
                    .and_then(|l| mir_int_shape_cl(&l.ty));
                // Two constants carry no signedness of their own: the slot's decides
                // (`9223372036854775808 + 7` into a u64).
                let op_unsigned = match dest_shape {
                    Some((_, du)) if matches!(left, Operand::Constant(_)) && matches!(right, Operand::Constant(_)) => du,
                    _ => op_unsigned,
                };
                let val = emit_checked_int_op(
                    *op, lhs, rhs, lhs_bits0, op_unsigned, dest_shape, builder, translator, module,
                )?;
                return Ok(Some(val));
            }

            let val = translate_binop(*op, lhs, rhs, is_float, is_unsigned, builder, false)?;
            Ok(Some(val))
        }

        RValue::UnOp { op, operand } => {
            let val = translate_operand(operand, builder, translator, module)?;
            let val_ty = type_of_operand_hint(operand, &translator.mir_func.locals);
            let is_float = is_float_type(val_ty);

            if *op == MirUnOp::Neg && !is_float && builder.func.dfg.value_type(val).is_int() {
                // v1.4 decision 2: negating MIN of a signed type, or any nonzero
                // unsigned value, traps.
                let vt = builder.func.dfg.value_type(val);
                let unsigned = is_unsigned_operand(operand, &translator.mir_func.locals);
                let bits = vt.bits();
                let bad = if unsigned {
                    builder.ins().icmp_imm(IntCC::NotEqual, val, 0)
                } else {
                    let min = if bits >= 64 { i64::MIN } else { -(1i64 << (bits - 1)) };
                    builder.ins().icmp_imm(IntCC::Equal, val, min)
                };
                emit_overflow_trap_if(bad, 3, i64::from(bits), unsigned, builder, translator, module)?;
            }
            let result = translate_unop(*op, val, is_float, val_ty, builder)?;
            Ok(Some(result))
        }

        RValue::Call { func, args } if func == kryos_mir::ir::STRUCT_SHARE_FN => {
            // Every Cranelift struct value is a kryos_calloc box, and every
            // struct drop path consults the owner count, so one more owner is
            // one box retain. A tuple is a KryosArray: one more reference on
            // it (its Drop releases the elements only at the last one).
            let is_tuple = matches!(&args[0], Operand::Local(id)
                if translator.mir_func.locals.iter().any(|l| l.id == *id && matches!(l.ty, MirType::Tuple(_))));
            let val = translate_operand(&args[0], builder, translator, module)?;
            let retain_fn = if is_tuple { "kryos_array_retain_opt" } else { "kryos_struct_retain" };
            let retain_ref = ensure_func_ref_with_args(retain_fn, builder, translator, module, 1)?;
            builder.ins().call(retain_ref, &[val]);
            Ok(Some(builder.ins().iconst(types::I64, 0)))
        }

        RValue::Call { func, args } => {
            let remapped_args = remap_tuple_dup_kind(func, args);
            let args = remapped_args.as_ref().unwrap_or(args);
            // Handle print/println/eprintln specially: all string values are
            // KryosString handles (even constants), and non-string values must
            // be converted to KryosString before printing.
            if matches!(func.as_str(), "println" | "print" | "eprintln") {
                let print_fn = match func.as_str() {
                    "println" => "kryos_println_str",
                    "print" => "kryos_print_str",
                    _ => "kryos_eprintln_str",
                };
                let print_ref =
                    ensure_func_ref_with_args(print_fn, builder, translator, module, 1)?;

                if args.is_empty() {
                    // println() with no args: pass null handle → prints newline.
                    let zero = builder.ins().iconst(types::I64, 0);
                    builder.ins().call(print_ref, &[zero]);
                } else if is_string_operand(&args[0], &translator.mir_func.locals) {
                    // String arg: already a KryosString handle.
                    let val = translate_operand(&args[0], builder, translator, module)?;
                    builder.ins().call(print_ref, &[val]);
                } else {
                    // Non-string arg: convert to string using type-specific runtime.
                    let mut val = translate_operand(&args[0], builder, translator, module)?;
                    let val_ty = builder.func.dfg.value_type(val);

                    let to_str_fn = if is_bool_operand(&args[0], &translator.mir_func.locals) {
                        // Widen i8 bool to i64 for kryos_bool_to_string.
                        if val_ty.is_int() && val_ty.bits() < 64 {
                            val = builder.ins().sextend(types::I64, val);
                        }
                        "kryos_bool_to_string"
                    } else if is_float_operand(&args[0], &translator.mir_func.locals) {
                        // f32 must be widened to f64 for the f64-sig formatter.
                        val = promote_f32_to_f64(val, builder);
                        "kryos_f64_to_string"
                    } else {
                        // Integer: widen to i64 for the string formatter. Unsigned
                        // narrow ints zero-extend (sextend would print u8 200 as
                        // -56); a 64-bit unsigned value additionally uses the
                        // unsigned formatter so u64::MAX prints 18446744073709551615,
                        // not -1 (matches the explicit to_string() path + the AOT
                        // backend).
                        let is_unsigned =
                            is_unsigned_operand(&args[0], &translator.mir_func.locals);
                        if val_ty.is_int() && val_ty.bits() < 64 {
                            val = if is_unsigned {
                                builder.ins().uextend(types::I64, val)
                            } else {
                                builder.ins().sextend(types::I64, val)
                            };
                        }
                        if is_unsigned {
                            "kryos_u64_to_string"
                        } else {
                            "kryos_builtin_to_string"
                        }
                    };

                    let to_str_ref =
                        ensure_func_ref_with_args(to_str_fn, builder, translator, module, 1)?;
                    let call = builder.ins().call(to_str_ref, &[val]);
                    let handle = builder.inst_results(call)[0];
                    builder.ins().call(print_ref, &[handle]);
                    // The formatted text is this call's own temporary
                    // (1.4.1: `println(n)` leaked one string per call).
                    let free_ref =
                        ensure_func_ref_with_args("kryos_string_free", builder, translator, module, 1)?;
                    builder.ins().call(free_ref, &[handle]);
                }
                return Ok(None);
            }

            // Synthetic marker inserted by MIR lowering for `push(dest_arr,
            // struct_index_or_field_read)`: Cranelift represents structs
            // uniformly as raw heap pointers (unlike LLVM, which loads a
            // struct-typed array element as an SSA aggregate VALUE -- an
            // inherent copy), so handing the raw pointer straight to push
            // would alias the SAME heap block between the source container
            // (still holding it) and the new destination array; both sides'
            // scope-end drops then free it once each -> double-free (exit
            // 127 at teardown, correct stdout up to that point). Deep-copy
            // (malloc + field copy, cloning/retaining heap-owning subfields)
            // so the destination array owns an independent instance, mirroring
            // the by-value semantics LLVM gets for free. Falls back to the
            // raw pointer if the struct has no known layout (defensive; the
            // MIR lowering only emits this call for a real Struct(name) type
            // present in struct_defs, so this should not trigger).
            if func == "__kryos_struct_index_clone" && args.len() == 1 {
                let val = translate_operand(&args[0], builder, translator, module)?;
                let sname = dest
                    .and_then(|d| translator.mir_func.locals.iter().find(|l| l.id == d))
                    .and_then(|l| match &l.ty {
                        MirType::Struct(n) => Some(n.clone()),
                        _ => None,
                    });
                if let Some(sname) = sname {
                    if translator.struct_defs.contains_key(&sname) {
                        let new_ptr = emit_struct_deep_copy(
                            &sname,
                            val,
                            builder,
                            translator,
                            module,
                            &mut HashSet::new(),
                        )?;
                        return Ok(Some(new_ptr));
                    }
                }
                return Ok(Some(val));
            }

            // Enum analog of the marker above -- see kryos-mir/src/lower.rs
            // (same push-arg gate, extended to MirType::Enum) and
            // `emit_enum_deep_copy`'s doc comment for the full rationale.
            if func == "__kryos_enum_index_clone" && args.len() == 1 {
                let val = translate_operand(&args[0], builder, translator, module)?;
                let ename = dest
                    .and_then(|d| translator.mir_func.locals.iter().find(|l| l.id == d))
                    .and_then(|l| match &l.ty {
                        MirType::Enum(n) => Some(n.clone()),
                        _ => None,
                    });
                if let Some(ename) = ename {
                    if translator.enum_defs.contains_key(&ename) {
                        let new_ptr = emit_enum_deep_copy(
                            &ename,
                            val,
                            builder,
                            translator,
                            module,
                            &mut HashSet::new(),
                        )?;
                        return Ok(Some(new_ptr));
                    }
                }
                return Ok(Some(val));
            }

            // Handle sleep() specially: convert f64 arg to bits (i64).
            if func == "sleep" && args.len() == 1 {
                // `sleep(ms: i64)` -- the type checker declares an i64
                // millisecond argument (floats are rejected). Route to
                // kryos_sleep_ms directly. (The old path sent the i64 to
                // kryos_sleep, which reinterpreted the bits as f64 SECONDS,
                // so sleep(100) slept ~0ms -- a real footgun.)
                let val = translate_operand(&args[0], builder, translator, module)?;
                let sleep_ref =
                    ensure_func_ref_with_args("kryos_sleep_ms", builder, translator, module, 1)?;
                builder.ins().call(sleep_ref, &[val]);
                return Ok(None);
            }

            // sleep_ms(millis: i64) - pass i64 directly.
            if func == "sleep_ms" && args.len() == 1 {
                let val = translate_operand(&args[0], builder, translator, module)?;
                let sleep_ref =
                    ensure_func_ref_with_args("kryos_sleep_ms", builder, translator, module, 1)?;
                builder.ins().call(sleep_ref, &[val]);
                return Ok(None);
            }

            // Cooperative async executor surface. These map 1:1 onto the
            // kryos_coop_* runtime entry points (kryos-rt::executor).
            if func == "coop_yield" && args.is_empty() {
                let r = ensure_func_ref_with_args("kryos_coop_yield", builder, translator, module, 0)?;
                builder.ins().call(r, &[]);
                return Ok(None);
            }
            if func == "coop_run" && args.is_empty() {
                let r = ensure_func_ref_with_args("kryos_coop_run", builder, translator, module, 0)?;
                builder.ins().call(r, &[]);
                return Ok(None);
            }
            if func == "coop_reset" && args.is_empty() {
                let r = ensure_func_ref_with_args("kryos_coop_reset", builder, translator, module, 0)?;
                builder.ins().call(r, &[]);
                return Ok(None);
            }
            if func == "coop_record" && args.len() == 1 {
                let val = translate_operand(&args[0], builder, translator, module)?;
                let r = ensure_func_ref_with_args("kryos_coop_record", builder, translator, module, 1)?;
                builder.ins().call(r, &[val]);
                return Ok(None);
            }
            if func == "coop_order" && args.is_empty() {
                let r = ensure_func_ref_with_args("kryos_coop_order", builder, translator, module, 0)?;
                let call = builder.ins().call(r, &[]);
                return Ok(Some(builder.inst_results(call)[0]));
            }

            // A user-defined function shadows any same-named builtin, INCLUDING
            // these early math fast-paths (they fire before the builtin-map
            // guard below). Without this, `fn sin(x) { 999 }` / `fn abs(n)` was
            // silently unreachable -- the native-instruction / runtime-call
            // fast-path ran instead of the user body (both backends).
            let user_shadows_early = translator.user_func_names.contains(func.as_str());

            // Handle math builtins that map to native Cranelift f64 instructions.
            // sqrt, floor, ceil use Cranelift's native instructions directly;
            // abs dispatches to fabs for floats or integer negation for ints.
            if !user_shadows_early
                && matches!(func.as_str(), "sqrt" | "floor" | "ceil" | "round" | "abs")
                && args.len() == 1
            {
                let val = translate_operand(&args[0], builder, translator, module)?;
                let val_ty = builder.func.dfg.value_type(val);

                if is_float_type(val_ty) {
                    let result = match func.as_str() {
                        "sqrt" => builder.ins().sqrt(val),
                        "floor" => builder.ins().floor(val),
                        "ceil" => builder.ins().ceil(val),
                        "round" => builder.ins().nearest(val),
                        "abs" => builder.ins().fabs(val),
                        _ => unreachable!(),
                    };
                    return Ok(Some(result));
                } else if func == "abs" {
                    // Integer abs: if val < 0 then -val else val. An unsigned value is its
                    // own magnitude; the minimum of a signed type traps (v1.4 decision 2).
                    if is_unsigned_operand(&args[0], &translator.mir_func.locals) {
                        // zero-extended to the i64 result (a sign extension made u8 200 -56)
                        let v = if val_ty.bits() < 64 { builder.ins().uextend(types::I64, val) } else { val };
                        return Ok(Some(v));
                    }
                    let bits = val_ty.bits();
                    let min = if bits >= 64 { i64::MIN } else { -(1i64 << (bits - 1)) };
                    let bad = builder.ins().icmp_imm(IntCC::Equal, val, min);
                    emit_overflow_trap_if(bad, 6, i64::from(bits), false, builder, translator, module)?;
                    let zero = builder.ins().iconst(val_ty, 0);
                    let neg = builder.ins().ineg(val);
                    let is_neg = builder.ins().icmp(IntCC::SignedLessThan, val, zero);
                    let result = builder.ins().select(is_neg, neg, val);
                    return Ok(Some(result));
                }
                // For non-float sqrt/floor/ceil, fall through (should be
                // a type error, but let the generic path handle it).
            }

            // Handle min/max builtins using Cranelift comparison + select.
            if matches!(func.as_str(), "min" | "max") && args.len() == 2 {
                let a = translate_operand(&args[0], builder, translator, module)?;
                let b = translate_operand(&args[1], builder, translator, module)?;
                let a_ty = builder.func.dfg.value_type(a);
                if is_float_type(a_ty) {
                    // NaN-avoiding, symmetric minNum/maxNum (matches
                    // f64::min/max, LLVM's llvm.minnum/maxnum, and the
                    // runtime helpers): return the non-NaN operand when one
                    // is NaN. Cranelift's fmin/fmax PROPAGATE NaN (IEEE
                    // minimum/maximum), and the old fcmp+select was
                    // order-dependent (min(5,NaN)=NaN but min(NaN,5)=5), so
                    // build it explicitly.
                    let a_nan = builder.ins().fcmp(FloatCC::Unordered, a, a);
                    let b_nan = builder.ins().fcmp(FloatCC::Unordered, b, b);
                    let cmp = if func == "min" {
                        FloatCC::LessThan
                    } else {
                        FloatCC::GreaterThan
                    };
                    let pick_a = builder.ins().fcmp(cmp, a, b);
                    let base = builder.ins().select(pick_a, a, b);
                    // If b is NaN, the result is a; if a is NaN, the result is b.
                    let r1 = builder.ins().select(b_nan, a, base);
                    let result = builder.ins().select(a_nan, b, r1);
                    return Ok(Some(result));
                } else {
                    // `u64` operands compare unsigned (the 64-bit slot is the same
                    // register as an `i64`'s, so only the MIR type tells them apart).
                    let unsigned = args.iter().any(|x| {
                        matches!(mir_operand_type(x, &translator.mir_func.locals), Some(kryos_mir::ir::MirType::U64))
                    });
                    let cmp = match (func == "min", unsigned) {
                        (true, false) => IntCC::SignedLessThan,
                        (false, false) => IntCC::SignedGreaterThan,
                        (true, true) => IntCC::UnsignedLessThan,
                        (false, true) => IntCC::UnsignedGreaterThan,
                    };
                    let cond = builder.ins().icmp(cmp, a, b);
                    let result = builder.ins().select(cond, a, b);
                    return Ok(Some(result));
                }
            }

            // Handle f64→f64 math builtins (sin, cos, tan, log, log2, log10)
            // via runtime calls with proper f64 signatures.
            if !user_shadows_early
                && matches!(
                    func.as_str(),
                    "sin" | "cos" | "tan" | "log" | "log2" | "log10"
                )
                && args.len() == 1
            {
                let val = translate_operand(&args[0], builder, translator, module)?;
                let rt_name = format!("kryos_builtin_{func}");
                let func_ref = ensure_func_ref_f64_f64(&rt_name, builder, translator, module)?;
                let call_inst = builder.ins().call(func_ref, &[val]);
                return Ok(Some(builder.inst_results(call_inst)[0]));
            }

            // Handle int() and float() conversions using Cranelift native instructions.
            if func == "int" && args.len() == 1 {
                if is_string_operand(&args[0], &translator.mir_func.locals) {
                    // int(str) - PARSE, don't numerically convert: the
                    // identity path below returned the string's heap
                    // POINTER as the integer (mirrors float(str) below).
                    let val = translate_operand(&args[0], builder, translator, module)?;
                    let parse_int_ref = ensure_func_ref_with_args(
                        "kryos_builtin_parse_int",
                        builder,
                        translator,
                        module,
                        1,
                    )?;
                    let call = builder.ins().call(parse_int_ref, &[val]);
                    return Ok(Some(builder.inst_results(call)[0]));
                }
                let val = translate_operand(&args[0], builder, translator, module)?;
                let val_ty = builder.func.dfg.value_type(val);
                if is_float_type(val_ty) {
                    // f64 → i64: truncate toward zero, saturating on out-of-range
                    // (bare fcvt_to_sint traps; _sat matches the cast path and the
                    // LLVM saturating intrinsic).
                    let result = builder.ins().fcvt_to_sint_sat(types::I64, val);
                    return Ok(Some(result));
                }
                // Already an integer - identity.
                return Ok(Some(val));
            }
            if func == "float" && args.len() == 1 {
                if is_string_operand(&args[0], &translator.mir_func.locals) {
                    // float(str) - parse string as f64 via kryos_builtin_parse_float.
                    // That function returns the f64 bits packed as i64; the assignment
                    // site will bitcast to F64.
                    let val = translate_operand(&args[0], builder, translator, module)?;
                    let parse_float_ref = ensure_func_ref_with_args(
                        "kryos_builtin_parse_float",
                        builder,
                        translator,
                        module,
                        1,
                    )?;
                    let call = builder.ins().call(parse_float_ref, &[val]);
                    return Ok(Some(builder.inst_results(call)[0]));
                }
                let val = translate_operand(&args[0], builder, translator, module)?;
                let val_ty = builder.func.dfg.value_type(val);
                if is_float_type(val_ty) {
                    // Already float - identity.
                    return Ok(Some(val));
                }
                // i64 → f64: convert
                let result = builder.ins().fcvt_from_sint(types::F64, val);
                return Ok(Some(result));
            }

            // Handle to_string() with type dispatch: str → pass-through,
            // float → kryos_f64_to_string, bool → kryos_bool_to_string,
            // int → kryos_builtin_to_string.
            if func == "to_string" && args.len() == 1 {
                // If the argument is already a string, just return it as-is.
                // Without this check, string pointers fall through to
                // kryos_builtin_to_string which formats the pointer address
                // as an integer (e.g. "2353427280336" instead of "hello").
                if is_string_operand(&args[0], &translator.mir_func.locals) {
                    let val = translate_operand(&args[0], builder, translator, module)?;
                    return Ok(Some(val));
                }
                let val = translate_operand(&args[0], builder, translator, module)?;
                // Check the actual SSA value type in addition to the MIR local
                // type. When a function returns f64 (e.g. json_to_float) and the
                // MIR local isn't propagated as F64, is_float_operand returns
                // false but the SSA value is still typed as f64 -- calling
                // kryos_builtin_to_string (i64 sig) then fails the Cranelift
                // verifier. Detect the SSA type here as a safety net.
                let val_ssa_ty = builder.func.dfg.value_type(val);
                if is_float_operand(&args[0], &translator.mir_func.locals) || val_ssa_ty.is_float() {
                    let f64_ref = ensure_func_ref_with_args(
                        "kryos_f64_to_string",
                        builder,
                        translator,
                        module,
                        1,
                    )?;
                    let fval = promote_f32_to_f64(val, builder);
                    let call = builder.ins().call(f64_ref, &[fval]);
                    return Ok(Some(builder.inst_results(call)[0]));
                } else if is_bool_operand(&args[0], &translator.mir_func.locals) {
                    let mut v = val;
                    let val_ty = builder.func.dfg.value_type(v);
                    if val_ty.is_int() && val_ty.bits() < 64 {
                        v = builder.ins().sextend(types::I64, v);
                    }
                    let bool_ref = ensure_func_ref_with_args(
                        "kryos_bool_to_string",
                        builder,
                        translator,
                        module,
                        1,
                    )?;
                    let call = builder.ins().call(bool_ref, &[v]);
                    return Ok(Some(builder.inst_results(call)[0]));
                } else if is_unsigned_operand(&args[0], &translator.mir_func.locals) {
                    // Unsigned narrow ints ZERO-extend here - the generic
                    // fall-through widens call args with sextend, which
                    // would print u8 200 as -56. A 64-bit unsigned value must
                    // additionally use the UNSIGNED formatter so u64::MAX
                    // prints 18446744073709551615, not -1.
                    let mut v = val;
                    let val_ty = builder.func.dfg.value_type(v);
                    if val_ty.is_int() && val_ty.bits() < 64 {
                        v = builder.ins().uextend(types::I64, v);
                    }
                    let int_ref = ensure_func_ref_with_args(
                        "kryos_u64_to_string",
                        builder,
                        translator,
                        module,
                        1,
                    )?;
                    let call = builder.ins().call(int_ref, &[v]);
                    return Ok(Some(builder.inst_results(call)[0]));
                }
                // Fall through to generic int to_string below.
            }

            // Handle type_of() with compile-time type dispatch.
            // Resolve the type name entirely at compile time for ALL MIR types
            // to avoid Cranelift verifier errors from type mismatches (e.g. passing
            // f64 or i8 to a runtime function expecting i64).
            if func == "type_of" && args.len() == 1 {
                let s = mir_type_name_of_operand(&args[0], &translator.mir_func.locals);

                // Emit the argument for side effects (unused), then return a
                // string constant with the type name. Immortal/interned --
                // see `emit_string_literal`'s doc comment.
                let _ = translate_operand(&args[0], builder, translator, module)?;
                let handle = emit_string_literal(s, builder, translator, module)?;
                return Ok(Some(handle));
            }

            // LEDGER item 2c: a user-defined (or stdlib-imported, e.g. `use
            // std::test::{assert}`) function named `assert`/`assert_eq`/
            // `panic` must shadow the hardcoded intrinsic below, matching
            // every other builtin's shadow rule (`user_shadows_early` is
            // already computed above for sin/cos/abs/...). These three
            // special-case blocks used to dispatch UNCONDITIONALLY, straight
            // past `user_shadows_builtin` (computed further below, AFTER
            // these blocks already returned), so `std::test::assert` (a real
            // 2-arg fn meant to `throw`, catchable) was PERMANENTLY
            // UNREACHABLE: every call silently ran `kryos_builtin_assert`
            // (process::abort(), never returns) instead.
            let user_shadows_assert_family = translator.user_func_names.contains(func.as_str());

            // Handle assert() with optional message and bool condition support.
            // The runtime function expects (i64, i64) where the second arg is a
            // string message. Support single-arg calls with a default message,
            // and extend bool (i8) conditions to i64.
            if func == "assert" && !args.is_empty() && !user_shadows_assert_family {
                let mut condition = translate_operand(&args[0], builder, translator, module)?;

                // Coerce the condition to i64 for the runtime assert function.
                let cond_ty = builder.func.dfg.value_type(condition);
                if is_float_type(cond_ty) {
                    // Float condition: treat non-zero as truthy (fcmp ne 0.0).
                    let zero = builder.ins().f64const(0.0);
                    let cmp = builder.ins().fcmp(FloatCC::NotEqual, condition, zero);
                    // bint is i8 (0 or 1); extend to i64.
                    condition = builder.ins().uextend(types::I64, cmp);
                } else if cond_ty.is_int() && cond_ty.bits() < 64 {
                    // Bool (i8) or other small int: sign-extend to i64.
                    condition = builder.ins().sextend(types::I64, condition);
                }

                // Get or create the message argument.
                let message = if args.len() >= 2 {
                    translate_operand(&args[1], builder, translator, module)?
                } else {
                    // Create a default "assertion failed" message. Immortal/
                    // interned -- see `emit_string_literal`'s doc comment.
                    emit_string_literal("assertion failed", builder, translator, module)?
                };

                let assert_ref = ensure_func_ref_with_args(
                    "kryos_builtin_assert",
                    builder,
                    translator,
                    module,
                    2,
                )?;
                builder.ins().call(assert_ref, &[condition, message]);
                return Ok(None);
            }

            // assert_eq(left, right) - stringify both args using the same
            // type-aware to_string lowering used for `{x}` interpolation,
            // then forward the two KryosString handles to the runtime.
            // The runtime compares the strings and prints a diff on failure.
            if func == "assert_eq" && args.len() == 2 && !user_shadows_assert_family {
                let mut handles: Vec<cranelift_codegen::ir::Value> = Vec::with_capacity(2);
                // Strings this call allocates (a non-str argument's text) are
                // freed after it; they leaked one or two per assert.
                let mut owned: Vec<usize> = Vec::new();
                for arg in args.iter() {
                    if is_string_operand(arg, &translator.mir_func.locals) {
                        let val = translate_operand(arg, builder, translator, module)?;
                        handles.push(val);
                        continue;
                    }
                    owned.push(handles.len());
                    let val = translate_operand(arg, builder, translator, module)?;
                    if is_float_operand(arg, &translator.mir_func.locals) {
                        let f64_ref = ensure_func_ref_with_args(
                            "kryos_f64_to_string",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        let fval = promote_f32_to_f64(val, builder);
                        let call = builder.ins().call(f64_ref, &[fval]);
                        handles.push(builder.inst_results(call)[0]);
                    } else if is_bool_operand(arg, &translator.mir_func.locals) {
                        let mut v = val;
                        let val_ty = builder.func.dfg.value_type(v);
                        if val_ty.is_int() && val_ty.bits() < 64 {
                            v = builder.ins().sextend(types::I64, v);
                        }
                        let bool_ref = ensure_func_ref_with_args(
                            "kryos_bool_to_string",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        let call = builder.ins().call(bool_ref, &[v]);
                        handles.push(builder.inst_results(call)[0]);
                    } else {
                        // Default: stringify as i64.
                        let mut v = val;
                        let val_ty = builder.func.dfg.value_type(v);
                        if val_ty.is_int() && val_ty.bits() < 64 {
                            v = builder.ins().sextend(types::I64, v);
                        }
                        let i_ref = ensure_func_ref_with_args(
                            "kryos_i64_to_string",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        let call = builder.ins().call(i_ref, &[v]);
                        handles.push(builder.inst_results(call)[0]);
                    }
                }
                let assert_eq_ref = ensure_func_ref_with_args(
                    "kryos_builtin_assert_eq",
                    builder,
                    translator,
                    module,
                    2,
                )?;
                builder.ins().call(assert_eq_ref, &handles);
                if !owned.is_empty() {
                    let free_ref =
                        ensure_func_ref_with_args("kryos_string_free", builder, translator, module, 1)?;
                    for i in owned {
                        builder.ins().call(free_ref, &[handles[i]]);
                    }
                }
                return Ok(None);
            }

            // panic(msg: str) - abort the process with a user message.
            // Lowering: forward the single string argument to
            // kryos_builtin_panic, which never returns at runtime.
            if func == "panic" && !args.is_empty() && !user_shadows_assert_family {
                let message = translate_operand(&args[0], builder, translator, module)?;
                let panic_ref = ensure_func_ref_with_args(
                    "kryos_builtin_panic",
                    builder,
                    translator,
                    module,
                    1,
                )?;
                builder.ins().call(panic_ref, &[message]);
                return Ok(None);
            }

            // If the user has defined a function with this exact name, the
            // user definition shadows any builtin of the same name. Skip the
            // builtin map entirely and dispatch directly to the user function
            // (which is already registered in func_ids under its plain name).
            //
            // Without this guard, e.g. `fn index_of(arr: [str], target: str)`
            // would silently be routed to `kryos_builtin_index_of(s, sub)`
            // because the builtin map below unconditionally rewrites the
            // function name.
            let user_shadows_builtin = translator.user_func_names.contains(func.as_str());

            // Map Kryos builtin names to their runtime function names.
            let (runtime_name, runtime_arg_count) = if user_shadows_builtin {
                (func.as_str(), args.len())
            } else { match func.as_str() {
                "chan" => ("kryos_chan_new_i64", 0usize),
                "send" => ("kryos_chan_send_i64", 2),
                "recv" => ("kryos_chan_recv_i64", 1),
                "chan_try_recv" => ("kryos_chan_try_recv_status_i64", 1),
                "chan_last_recv" => ("kryos_chan_last_recv_i64", 0),
                // close_chan was mapped only in the LLVM backend, so
                // `std::chan::close` failed to link on `kryos run`/Cranelift
                // ("unresolved external symbol close_chan") while working on AOT.
                "close_chan" => ("kryos_chan_close_i64", 1),
                "chan_is_closed" => ("kryos_chan_is_closed_i64", 1),
                "file_read" => ("kryos_builtin_file_read", 1),
                "file_write" => ("kryos_builtin_file_write", 2),
                // Legacy aliases (LLVM codegen uses these too)
                "read_file" => ("kryos_builtin_file_read", 1),
                "write_file" => ("kryos_builtin_file_write", 2),
                "env_get" => ("kryos_builtin_env_get", 1),
                "time_now" => ("kryos_builtin_time_now", 0),
                "parse_int" => ("kryos_builtin_parse_int", 1),
                "parse_float" => ("kryos_builtin_parse_float", 1),
                "type_of" => ("kryos_builtin_type_of", 1),
                "char_code" => ("kryos_builtin_char_code", 1),
                "char_from" => ("kryos_builtin_char_from", 1),
                "substr" => ("kryos_builtin_substr", 3),
                "contains" => ("kryos_builtin_contains", 2),
                "starts_with" => ("kryos_builtin_starts_with", 2),
                "ends_with" => ("kryos_builtin_ends_with", 2),
                "trim" => ("kryos_builtin_trim", 1),
                "to_upper" => ("kryos_builtin_to_upper", 1),
                "to_lower" => ("kryos_builtin_to_lower", 1),
                "replace" => ("kryos_builtin_replace", 3),
                "split" => ("kryos_builtin_split", 2),
                "join" => ("kryos_builtin_join", 2),
                "push" => ("kryos_builtin_push", 2),
                "pop" => ("kryos_builtin_pop", 1),
                "int" => ("kryos_builtin_int", 1),
                "float" => ("kryos_builtin_float", 1),
                "buf_new" => ("kryos_buf_new", 1),
                "buf_write_byte" => ("kryos_buf_write_byte", 2),
                "buf_write_i16_le" => ("kryos_buf_write_i16_le", 2),
                "buf_write_i32_le" => ("kryos_buf_write_i32_le", 2),
                "buf_write_i64_le" => ("kryos_buf_write_i64_le", 2),
                "buf_write_bytes" => ("kryos_buf_write_bytes", 3),
                "buf_write_str" => ("kryos_buf_write_str", 2),
                "buf_write_zeros" => ("kryos_buf_write_zeros", 2),
                "buf_len" => ("kryos_buf_len", 1),
                "buf_str" => ("kryos_buf_contents_to_str", 1),
                "buf_get_byte" => ("kryos_buf_get_byte", 2),
                "buf_set_byte" => ("kryos_buf_set_byte", 3),
                "buf_patch_i32_le" => ("kryos_buf_patch_i32_le", 3),
                "buf_patch_i64_le" => ("kryos_buf_patch_i64_le", 3),
                "buf_write_to_file" => ("kryos_buf_write_to_file", 2),
                "buf_free" => ("kryos_buf_free", 1),
                "exit" => ("kryos_builtin_exit", 1),
                "abort" => ("kryos_builtin_abort", 0),
                "args" => ("kryos_builtin_args", 0),
                "map_has" => ("kryos_map_has", 2),
                "map_has_str" => ("kryos_map_has_str", 2),
                "map_delete" => ("kryos_map_delete", 2),
                "map_delete_str" => ("kryos_map_delete_str", 2),
                "map_keys" => ("kryos_map_keys", 1),
                "map_keys_str" => ("kryos_map_keys_str", 1),
                "read_line" => ("kryos_builtin_read_line", 0),
                "file_exists" => ("kryos_builtin_file_exists", 1),
                "file_size" => ("kryos_builtin_file_size", 1),
                "create_dir" => ("kryos_builtin_create_dir", 1),
                "trim_start" => ("kryos_builtin_trim_start", 1),
                "trim_end" => ("kryos_builtin_trim_end", 1),
                "index_of" => ("kryos_builtin_index_of", 2),
                // sort([str]) / sort([f64]) need content-aware comparators:
                // the raw i64 sort orders strings by heap address and puts
                // negative floats (sign-bit-set bit patterns) in reverse.
                "sort" if args.len() == 1 => {
                    match array_elem_type(&args[0], &translator.mir_func.locals) {
                        Some(kryos_mir::ir::MirType::Str) => ("kryos_builtin_sort_str", 1),
                        Some(kryos_mir::ir::MirType::F64)
                        | Some(kryos_mir::ir::MirType::F32) => ("kryos_builtin_sort_f64", 1),
                        Some(kryos_mir::ir::MirType::U64) => ("kryos_builtin_sort_u64", 1),
                        _ => ("kryos_builtin_sort", 1),
                    }
                }
                "sort" => ("kryos_builtin_sort", 1),
                "reverse" => ("kryos_builtin_reverse", 1),
                "append_file" => ("kryos_builtin_file_append", 2),
                "abs" => ("kryos_builtin_abs", 1),
                "abs_f" => ("kryos_builtin_abs_f", 1),
                "sqrt" => ("kryos_builtin_sqrt", 1),
                "floor" => ("kryos_builtin_floor", 1),
                "ceil" => ("kryos_builtin_ceil", 1),
                "pow" => ("kryos_builtin_pow", 2),
                "min" => ("kryos_builtin_min", 2),
                "max" => ("kryos_builtin_max", 2),
                "min_f" => ("kryos_builtin_min_f", 2),
                "max_f" => ("kryos_builtin_max_f", 2),
                "http_get" => ("kryos_builtin_http_get", 1),
                "tcp_connect" => ("kryos_tcp_connect_ks", 2),
                "tcp_listen" => ("kryos_tcp_bind_ks", 2),
                "tcp_accept" => ("kryos_tcp_accept", 1),
                "tcp_send" => ("kryos_tcp_send_ks", 2),
                "tcp_recv" => ("kryos_tcp_recv_ks", 2),
                "tcp_close" => ("kryos_socket_close_ks", 1),
                "tcp_set_nonblocking" => ("kryos_tcp_set_nonblocking", 2),
                "tcp_try_accept" => ("kryos_tcp_try_accept", 1),
                "tcp_try_recv" => ("kryos_tcp_try_recv_ks", 2),
                // TLS server (Gap A)
                "tls_server_config" => ("kryos_tls_server_config_ks", 2),
                "tls_accept" => ("kryos_tls_accept", 2),
                "tls_send" => ("kryos_tls_send_ks", 2),
                "tls_recv" => ("kryos_tls_recv_ks", 2),
                "tls_close" => ("kryos_tls_close_ks", 1),
                // Unix domain sockets (v2.0)
                "uds_connect" => ("kryos_uds_connect_ks", 1),
                "uds_bind" => ("kryos_uds_bind_ks", 1),
                "uds_accept" => ("kryos_uds_accept", 1),
                "uds_send" => ("kryos_uds_send_ks", 2),
                "uds_recv" => ("kryos_uds_recv_ks", 2),
                "uds_close" => ("kryos_uds_close", 1),
                // WebSocket helpers (RFC 6455) (v2.0)
                "ws_accept_key" => ("kryos_ws_accept_key_ks", 1),
                "ws_encode_text" => ("kryos_ws_encode_text_ks", 1),
                "ws_encode_binary" => ("kryos_ws_encode_binary_ks", 1),
                "ws_encode_close" => ("kryos_ws_encode_close", 1),
                "ws_encode_ping" => ("kryos_ws_encode_ping_ks", 1),
                "ws_encode_pong" => ("kryos_ws_encode_pong_ks", 1),
                "ws_unmask" => ("kryos_ws_unmask_ks", 4),
                "ws_read_frame" => ("kryos_ws_read_frame_ks", 1),
                // PostgreSQL (Gap B)
                "pg_connect" => ("kryos_pg_connect_ks", 1),
                "pg_exec" => ("kryos_pg_exec_ks", 2),
                "pg_query" => ("kryos_pg_query_ks", 2),
                "pg_close" => ("kryos_pg_close_ks", 1),
                "sleep_ms" => ("kryos_sleep_ms", 1),
                // JSON (handles are i64; all string args are i64 KryosString handles).
                "json_parse" => ("kryos_json_parse", 1),
                "json_stringify" => ("kryos_json_stringify", 1),
                "json_object" => ("kryos_json_object", 2),
                "json_array" => ("kryos_json_array", 1),
                "json_string" => ("kryos_json_string", 1),
                "json_number" => ("kryos_json_number", 1),
                "json_bool" => ("kryos_json_bool", 1),
                "json_null" => ("kryos_json_null", 0),
                "json_get" => ("kryos_json_get", 2),
                "json_get_index" => ("kryos_json_get_index", 2),
                "json_to_str" => ("kryos_json_to_str", 1),
                "json_to_int" => ("kryos_json_to_int", 1),
                "json_to_float" => ("kryos_json_to_float", 1),
                "json_is_null" => ("kryos_json_is_null", 1),
                "json_length" => ("kryos_json_length", 1),
                "json_type" => ("kryos_json_type", 1),
                // Crypto / hashing
                "sha256" => ("kryos_sha256_ks", 1),
                "hmac_sha256" => ("kryos_hmac_sha256_ks", 2),
                "ed25519_generate" => ("kryos_ed25519_generate_ks", 0),
                "ed25519_public" => ("kryos_ed25519_public_ks", 1),
                "ed25519_sign" => ("kryos_ed25519_sign_ks", 2),
                "ed25519_verify" => ("kryos_ed25519_verify_ks", 3),
                "pbkdf2_sha256" => ("kryos_pbkdf2_sha256_ks", 3),
                "hex_to_base64url" => ("kryos_hex_to_b64url_ks", 1),
                "base64url_to_hex" => ("kryos_b64url_to_hex_ks", 1),
                "sha512" => ("kryos_sha512_ks", 1),
                "random_bytes" => ("kryos_random_bytes_ks", 1),
                "sha1_hex" => ("kryos_sha1_hex_ks", 1),
                "sha1_base64" => ("kryos_sha1_base64_ks", 1),
                "base64_encode" => ("kryos_base64_encode_ks", 1),
                "base64_decode" => ("kryos_base64_decode_ks", 1),
                "chr" => ("kryos_chr_ks", 1),
                "byte_at" => ("kryos_byte_at_ks", 2),
                // Time
                "time_now_secs" => ("kryos_time_now_secs", 0),
                "time_now_millis" | "time_millis" => ("kryos_time_now_millis", 0),
                // Mutex
                "mutex_new" => ("kryos_mutex_new", 0),
                "mutex_lock" => ("kryos_mutex_lock", 1),
                "mutex_unlock" => ("kryos_mutex_unlock", 1),
                "mutex_drop" => ("kryos_mutex_drop", 1),
                // Regex
                "regex_new" => ("kryos_regex_new_ks", 1),
                "regex_match" => ("kryos_regex_is_match_ks", 2),
                "regex_find" => ("kryos_regex_find_ks", 2),
                "regex_find_pos" => ("kryos_regex_find_pos_ks", 3),
                "regex_find_end" => ("kryos_regex_find_end_ks", 3),
                "regex_replace_all" => ("kryos_regex_replace_all_ks", 3),
                "regex_drop" => ("kryos_regex_drop_ks", 1),
                // HTTP/HTTPS request
                "http_request" => ("kryos_http_request_ks", 5),
                "https_get" => ("kryos_https_get_ks", 1),
                // HTTP/2 client (Gap C)
                "http2_get" => ("kryos_http2_get_ks", 1),
                "http2_post" => ("kryos_http2_post_ks", 2),
                "http2_request" => ("kryos_http2_request_ks", 4),
                // WASM v0.4 web builtins (native fallbacks).
                "dom_set_text" => ("kryos_dom_set_text_ks", 2),
                "dom_get_value" => ("kryos_dom_get_value_ks", 1),
                "alert" => ("kryos_alert_ks", 1),
                "canvas_fill_rect" => ("kryos_canvas_fill_rect_ks", 6),
                "canvas_clear" => ("kryos_canvas_clear_ks", 1),
                "fetch_text" => ("kryos_fetch_text_ks", 1),
                // Overflow-aware integer arithmetic.
                _ => (func.as_str(), args.len()),
            } };

            // Translate argument operands first
            let mut arg_vals: Vec<cranelift_codegen::ir::Value> = args
                .iter()
                .map(|a| translate_operand(a, builder, translator, module))
                .collect::<Result<_, _>>()?;

            // Use appropriate function reference based on the builtin type
            let func_ref = match func.as_str() {
                // f64 → f64 single-arg functions
                "abs_f" | "sqrt" | "floor" | "ceil" => {
                    ensure_func_ref_f64_f64(runtime_name, builder, translator, module)?
                }
                // f64, f64 → f64 two-arg functions
                "pow" | "min_f" | "max_f" => {
                    ensure_func_ref_f64_f64_f64(runtime_name, builder, translator, module)?
                }
                // f64 → i64 single-arg functions (JSON node constructor for
                // numbers). The f64 arg must be passed in the float register
                // class, so we declare a real (F64) -> I64 signature instead
                // of the default all-i64 one.
                "json_number" => {
                    ensure_func_ref_f64_i64(runtime_name, builder, translator, module)?
                }
                // i64 → f64 single-arg functions (JSON node accessor that
                // returns an actual float value).
                "json_to_float" => {
                    ensure_func_ref_i64_f64(runtime_name, builder, translator, module)?
                }
                // All other functions: standard i64-based
                _ => ensure_func_ref_with_args(
                    runtime_name,
                    builder,
                    translator,
                    module,
                    runtime_arg_count,
                )?,
            };

            // Widen arguments to match the callee's expected parameter types.
            // This handles cases like passing an i32 to a function expecting i64.
            let sig = builder.func.dfg.ext_funcs[func_ref].signature;
            let param_types: Vec<Type> = builder.func.dfg.signatures[sig]
                .params
                .iter()
                .map(|p| p.value_type)
                .collect();
            for (i, arg) in arg_vals.iter_mut().enumerate() {
                if let Some(&expected_ty) = param_types.get(i) {
                    let actual_ty = builder.func.dfg.value_type(*arg);
                    if actual_ty != expected_ty {
                        if is_float_type(actual_ty) && !is_float_type(expected_ty) {
                            // Float → int: bitcast to preserve bits (e.g. f64 stored as i64).
                            *arg = builder.ins().bitcast(expected_ty, MemFlags::new(), *arg);
                        } else if !is_float_type(actual_ty) && is_float_type(expected_ty) {
                            // Int → float: bitcast to interpret bits as float.
                            *arg = builder.ins().bitcast(expected_ty, MemFlags::new(), *arg);
                        } else if !is_float_type(actual_ty) && !is_float_type(expected_ty) {
                            if actual_ty.bits() < expected_ty.bits() {
                                *arg = builder.ins().sextend(expected_ty, *arg);
                            } else if actual_ty.bits() > expected_ty.bits() {
                                *arg = builder.ins().ireduce(expected_ty, *arg);
                            }
                        }
                    }
                }
            }

            let call_inst = builder.ins().call(func_ref, &arg_vals);
            let result0: Option<cranelift_codegen::ir::Value> =
                builder.inst_results(call_inst).first().copied();

            // Cranelift-only compensating retain for `m[k] = v` / `arr[i] = v`
            // (IndexAssign lowers to a plain kryos_map_insert(_str)/
            // kryos_array_set call, no dedicated MIR instruction) when `v` is
            // Struct/Enum-typed. `kryos-mir::lower.rs`'s `retain_for_ty` (the
            // shared, backend-agnostic helper that would normally emit this)
            // only covers Str/Array/Map -- Struct/Enum was never included
            // because the value-typed local `v` still gets its own ordinary
            // scope-end Drop (IndexAssign is not one of the enum-constructor-
            // argument sites `suppress_enum_field_arg_drops` covers), so the
            // map/array entry's copy of the same box went unretained. LEDGER
            // item 44 WAVE 1 (t10/closure-counter): `set!`'s `frame[name] =
            // val` under-retained the freshly-computed `Value.Int`, freed by
            // `val`'s own drop while the frame's entry still pointed at it --
            // the next read was a UAF (br_table-on-garbage-tag SIGILL, or a
            // silent wrong "unbound symbol" depending on allocator timing).
            //
            // Scoped to Cranelift codegen ONLY, not `kryos-mir` (which both
            // backends share) or LLVM: Cranelift always represents a Struct/
            // Enum value as a real heap pointer by this point (confirmed by
            // reading RValue::EnumVariant construction -- always
            // `kryos_calloc`'d), so `arg_vals[2]` here is safe to retain
            // directly. LLVM does NOT always box a Struct/Enum value this
            // early (it may still be an SSA aggregate `{i64, i64, ...}`) --
            // routing the same fix through shared MIR made LLVM try to call
            // `kryos_struct_retain` on an aggregate value and fail to codegen
            // (`use of undefined value '@kryos_struct_retain'`, aggregate
            // type mismatch), and LLVM's own AOT gate was ALREADY clean for
            // this exact case before this fix, confirming AOT does not need
            // it. A prior session's attempt to add Enum coverage directly to
            // `retain_for_ty` (the shared function) also regressed JIT t1/t2
            // ("unbound symbol") by double-counting against
            // `suppress_enum_field_arg_drops`'s existing drop-suppression at
            // OTHER `retain_for_ty` call sites -- this fix avoids that by
            // living entirely outside `retain_for_ty` and firing only for
            // these 3 specific runtime call names.
            if matches!(
                func.as_str(),
                "kryos_map_insert_str" | "kryos_map_insert" | "kryos_array_set"
            ) && args.len() == 3
            {
                if let Operand::Local(vid) = &args[2] {
                    let vty = translator
                        .mir_func
                        .locals
                        .iter()
                        .find(|l| l.id == *vid)
                        .map(|l| l.ty.clone());
                    // A shareable struct is shared by MIR before this store
                    // (and its overwrite releases once), so no compensating
                    // retain here -- only enums and enum-bearing structs keep it.
                    // Keyed on what MIR actually DID (a share of this local in
                    // this function), not a re-derived type rule: only MIR
                    // knows which struct names are actor handles.
                    let mir_shared = matches!(&vty, Some(MirType::Struct(_) | MirType::Enum(_)))
                        && translator.mir_func.blocks.iter().any(|b| {
                            b.instructions.iter().any(|i| {
                                matches!(i, Instruction::Assign { value: RValue::Call { func, args }, .. }
                                    if func == kryos_mir::ir::STRUCT_SHARE_FN
                                        && matches!(args.first(), Some(Operand::Local(l)) if l == vid))
                            })
                        });
                    let is_struct_or_enum =
                        matches!(vty, Some(MirType::Struct(_)) | Some(MirType::Enum(_)));
                    if is_struct_or_enum && !mir_shared {
                        let retain_ref = ensure_func_ref_with_args(
                            "kryos_struct_retain",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        builder.ins().call(retain_ref, &[arg_vals[2]]);
                    }
                }
            }

            match result0 {
                None => Ok(None),
                Some(v) => Ok(Some(v)),
            }
        }

        RValue::CallIndirect { callee, args } => {
            // Indirect call via env-based calling convention.
            // The callee is an env pointer: [thunk_fn_ptr, cap0, cap1, ...]
            // Load the thunk function pointer from env[0], then call
            // thunk(env, user_arg0, user_arg1, ...).
            let env_ptr = translate_operand(callee, builder, translator, module)?;
            // A function value read from a missing map key or an empty
            // `[fn]` pop is 0: panic cleanly instead of jumping through null
            // (G4 round 9).
            {
                let is_null = builder.ins().icmp_imm(IntCC::Equal, env_ptr, 0);
                let trap_block = builder.create_block();
                let ok_block = builder.create_block();
                builder.set_cold_block(trap_block);
                builder.ins().brif(is_null, trap_block, &[], ok_block, &[]);
                builder.switch_to_block(trap_block);
                builder.seal_block(trap_block);
                let panic_ref = ensure_func_ref_with_args("kryos_null_fn_panic", builder, translator, module, 0)?;
                builder.ins().call(panic_ref, &[]);
                builder.ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(2));
                builder.switch_to_block(ok_block);
                builder.seal_block(ok_block);
            }
            let fn_ptr = builder.ins().load(types::I64, MemFlags::new(), env_ptr, 0);

            // Build argument values: [env_ptr, user_args...]
            let mut arg_vals: Vec<cranelift_codegen::ir::Value> = vec![env_ptr];
            for arg in args.iter() {
                let val = translate_operand(arg, builder, translator, module)?;
                arg_vals.push(val);
            }

            // Coerce all arguments to i64 for the uniform closure ABI: widen
            // small ints, and bit-cast floats (f64/f32) to integer bits. The
            // env-thunk bit-casts them back to the real param type. Without the
            // float case, passing an f64 arg into the all-i64 indirect-call
            // signature failed the Cranelift verifier.
            for arg in arg_vals.iter_mut() {
                let ty = builder.func.dfg.value_type(*arg);
                if ty.is_int() && ty.bits() < 64 {
                    *arg = builder.ins().sextend(types::I64, *arg);
                } else if is_float_type(ty) {
                    *arg = builder.ins().bitcast(types::I64, MemFlags::new(), *arg);
                }
            }

            // Build an all-i64 signature: (env, user_args...) -> i64.
            let call_conv = module.isa().default_call_conv();
            let mut sig = Signature::new(call_conv);
            for _ in 0..arg_vals.len() {
                sig.params.push(AbiParam::new(types::I64));
            }
            sig.returns.push(AbiParam::new(types::I64));
            let sig_ref = builder.import_signature(sig);

            let call_inst = builder.ins().call_indirect(sig_ref, fn_ptr, &arg_vals);
            let results = builder.inst_results(call_inst);
            if results.is_empty() {
                Ok(None)
            } else {
                Ok(Some(results[0]))
            }
        }

        RValue::Array(elems) => {
            // Create a KryosArray via runtime API for consistency with
            // runtime functions (args, push, len, kryos_array_get).
            let elem_size_val = builder.ins().iconst(types::I64, 8);
            let cap_val = builder.ins().iconst(types::I64, elems.len().max(1) as i64);
            let new_ref =
                ensure_func_ref_with_args("kryos_array_new", builder, translator, module, 2)?;
            let call = builder.ins().call(new_ref, &[elem_size_val, cap_val]);
            let arr_ptr = builder.inst_results(call)[0];

            // Push each element.
            let push_ref =
                ensure_func_ref_with_args("kryos_array_push", builder, translator, module, 2)?;
            for elem in elems.iter() {
                let val = translate_operand(elem, builder, translator, module)?;
                // Widen or bitcast value to i64 for the push function.
                let val_ty = builder.func.dfg.value_type(val);
                let val_i64 = if is_float_type(val_ty) {
                    builder.ins().bitcast(types::I64, MemFlags::new(), val)
                } else if val_ty.is_int() && val_ty.bits() < 64 {
                    builder.ins().sextend(types::I64, val)
                } else {
                    val
                };
                builder.ins().call(push_ref, &[arr_ptr, val_i64]);
            }

            Ok(Some(arr_ptr))
        }

        RValue::Tuple(elems) => {
            // Use KryosArray for tuples (same runtime representation as arrays).
            let elem_size_val = builder.ins().iconst(types::I64, 8);
            let cap_val = builder.ins().iconst(types::I64, elems.len().max(1) as i64);
            let new_ref =
                ensure_func_ref_with_args("kryos_array_new", builder, translator, module, 2)?;
            let call = builder.ins().call(new_ref, &[elem_size_val, cap_val]);
            let arr_ptr = builder.inst_results(call)[0];

            let push_ref =
                ensure_func_ref_with_args("kryos_array_push", builder, translator, module, 2)?;
            for elem in elems.iter() {
                let val = translate_operand(elem, builder, translator, module)?;
                let val_ty = builder.func.dfg.value_type(val);
                let val_i64 = if is_float_type(val_ty) {
                    builder.ins().bitcast(types::I64, MemFlags::new(), val)
                } else if val_ty.is_int() && val_ty.bits() < 64 {
                    builder.ins().sextend(types::I64, val)
                } else {
                    val
                };
                builder.ins().call(push_ref, &[arr_ptr, val_i64]);
            }

            Ok(Some(arr_ptr))
        }

        RValue::Struct { name, fields } => {
            // Look up the struct definition to compute its memory layout.
            if let Some(struct_def) = translator.struct_defs.get(name).cloned() {
                let layout = compute_struct_layout(&struct_def)?;
                let is_copy = translator.copy_structs.contains(name);

                // Heap-allocate the struct via calloc (zero-initialized) so
                // fields not explicitly set in the struct literal are null.
                // This is critical for @copy structs: emit_deep_copy_struct
                // calls kryos_array_clone/kryos_string_clone on every field,
                // and both functions require either a valid pointer or null (0).
                // malloc leaves unset fields as garbage → heap corruption.
                let one_val = builder.ins().iconst(types::I64, 1);
                let size_val = builder.ins().iconst(types::I64, layout.total_size as i64);
                let calloc_ref =
                    ensure_func_ref_with_args("kryos_calloc", builder, translator, module, 2)?;
                let call = builder.ins().call(calloc_ref, &[one_val, size_val]);
                let ptr = builder.inst_results(call)[0];

                // Store each field value at its computed offset.
                // For @copy structs, clone heap-allocated fields (arrays,
                // strings) so the new struct owns its own copies and is
                // safe to drop independently.
                for (field_name, operand) in fields {
                    if let Some((_, offset, cl_ty)) = layout
                        .field_offsets
                        .iter()
                        .find(|(n, _, _)| n == field_name)
                    {
                        let val = translate_operand(operand, builder, translator, module)?;
                        let stored_val = if is_copy {
                            let field_mir_ty = struct_def
                                .iter()
                                .find(|(n, _)| n == field_name)
                                .map(|(_, t)| t);
                            match field_mir_ty {
                                Some(MirType::Array(_inner_ty, _)) => {
                                    // SHARE all array fields (retain) at @copy construction.
                                    // Per-element [str] deep clone here is O(N) per construction
                                    // and O(N^2) across bootstrap-sized builds (the self-host
                                    // builds millions of MIR/AST @copy nodes). Array<Struct> is
                                    // already shared (H8); Array<Str> now matches. Consistent
                                    // with leak-on-free; a fresh struct header is still allocated.
                                    let retain_ref = ensure_func_ref_with_args(
                                        "kryos_array_retain",
                                        builder,
                                        translator,
                                        module,
                                        1,
                                    )?;
                                    let c = builder.ins().call(retain_ref, &[val]);
                                    builder.inst_results(c)[0]
                                }
                                Some(MirType::Str) => {
                                    // CLONE, do not share. Sharing was safe only
                                    // while the caller never freed the value it
                                    // passed in. Now that a user function borrows
                                    // its heap arguments (see the escape walk in
                                    // kryos-mir), the caller DOES drop a computed
                                    // temp after the call, so a shared pointer
                                    // left the field dangling: `make_copy(200,
                                    // "copy-" + to_string(7))` read back garbage
                                    // on the JIT while the LLVM backend, which
                                    // already clones str fields at construction,
                                    // was correct. One memcpy per str field at
                                    // construction; unlike the array arm this is
                                    // not O(N) per element, so it does not have
                                    // the quadratic bootstrap cost that made
                                    // arrays share.
                                    let clone_ref = ensure_func_ref_with_args(
                                        "kryos_string_clone",
                                        builder,
                                        translator,
                                        module,
                                        1,
                                    )?;
                                    let c = builder.ins().call(clone_ref, &[val]);
                                    builder.inst_results(c)[0]
                                }
                                Some(MirType::Struct(_inner_name)) => {
                                    // H21: share nested @copy struct fields at @copy
                                    // construction site. Matches emit_deep_copy_struct
                                    // pattern; eliminates remaining recursive calloc.
                                    val
                                }
                                Some(MirType::Function { .. }) | Some(MirType::Shared(_)) => {
                                    let retain_ref = ensure_func_ref_with_args(
                                        "kryos_arc_retain",
                                        builder,
                                        translator,
                                        module,
                                        1,
                                    )?;
                                    builder.ins().call(retain_ref, &[val]);
                                    val
                                }
                                _ => val,
                            }
                        } else {
                            // Non-copy struct: give the new struct INDEPENDENT
                            // heap fields.
                            //
                            // Arrays must be CLONED, not retained. The runtime's
                            // kryos_array_push mutates in place with no
                            // copy-on-write, so a retained (shared) buffer let a
                            // later `copy.vals = push(copy.vals, ..)` grow the
                            // SOURCE's array too: `Node { vals: n.vals }` then
                            // push made len(orig.vals) change under the caller -- a
                            // JIT-only aliasing bug (the LLVM backend already
                            // clones array fields at struct-literal construction;
                            // both backends now agree on value semantics).
                            //
                            // For strings (which are not ref-counted), clone so each
                            // struct field owns an independent allocation. Otherwise
                            // aliased sources (e.g. `let o = ident(p); Box{a: p, b: o}`
                            // where `ident` returns its argument) put the same pointer
                            // in two fields and double-free on drop.
                            //
                            // (Maps intentionally stay SHARED handles on both
                            // backends -- the documented capture-by-shared-handle
                            // boundary.)
                            let field_mir_ty = struct_def
                                .iter()
                                .find(|(n, _)| n == field_name)
                                .map(|(_, t)| t);
                            match field_mir_ty {
                                Some(MirType::Array(elem, _)) => {
                                    // Deep dup, not a bare header clone: a
                                    // header clone shares ELEMENT handles, and
                                    // the source local's own release (elem-typed)
                                    // then frees the strings/arrays the new
                                    // struct's field still references (dangling
                                    // reads -- conf_nested_arrays' Row{cells}
                                    // caught this). kryos_array_dup clones
                                    // elements per kind; elem_kind=0 degenerates
                                    // to the plain header clone for scalars.
                                    // elem_kind MUST match kryos_array_dup's own encoding
                                    // (kryos-rt/src/array.rs): 1 = generic refcounted
                                    // container (Str/Array/Map all share the ref_count
                                    // field at header offset 24, bumped uniformly), 4 =
                                    // arc-boxed Struct/Enum (kryos_struct_retain), 0 =
                                    // scalar/no-op. This must mirror the LLVM backend's
                                    // already-correct convention (kryos-codegen-llvm's
                                    // RValue::EnumVariant arm) exactly -- a PREVIOUS
                                    // version of this match used a different (FREE-side,
                                    // not DUP-side) numbering, Str=1/Array=2/Map=3/
                                    // Struct=4, under which elem_kind=3 (Map) silently
                                    // fell through every branch of kryos_array_dup's
                                    // if/else-if chain -- no retain, no error -- because
                                    // that function has no elem_kind==3 case at all.
                                    // LEDGER item 44 WAVE 1: this under-retained ANY
                                    // Array-of-Map struct field (e.g. a captured env
                                    // chain), causing the underlying map to be freed one
                                    // reference early and its header recycled/wiped
                                    // before a later legitimate read.
                                    let elem_kind = array_dup_kind(elem.as_ref());
                                    let dup_ref = ensure_func_ref_with_args(
                                        "kryos_array_dup",
                                        builder,
                                        translator,
                                        module,
                                        2,
                                    )?;
                                    let k = builder.ins().iconst(types::I64, elem_kind);
                                    let c = builder.ins().call(dup_ref, &[val, k]);
                                    builder.inst_results(c)[0]
                                }
                                Some(MirType::Str) => {
                                    let clone_ref = ensure_func_ref_with_args(
                                        "kryos_string_clone",
                                        builder,
                                        translator,
                                        module,
                                        1,
                                    )?;
                                    let c = builder.ins().call(clone_ref, &[val]);
                                    builder.inst_results(c)[0]
                                }
                                // LEDGER "enum-in-struct array rebuild" wave: a
                                // Struct/Enum-typed field had NO arm here either
                                // (fell to `_ => val`, a bare pointer share) --
                                // reading an Enum/Struct field out of a shared
                                // source (e.g. `Task { priority: t.priority }`
                                // where `t` is a shared array-element alias, see
                                // gotcha #23/item 15) and storing it straight
                                // into a freshly-constructed sibling struct's own
                                // field left BOTH structs' fields pointing at the
                                // SAME enum/struct box with zero compensating
                                // owner. Each side's later independent drop then
                                // freed it once -> `KRYOS-FREE-DIAG: double
                                // free` the moment both the source and the
                                // rebuilt struct outlive the loop iteration.
                                // kryos_struct_retain (a cheap owner-count bump,
                                // not a deep copy) matches the existing
                                // convention this same construction path already
                                // uses for an Array-of-Struct/Enum ELEMENT a few
                                // lines above (elem_kind=4) -- Struct/Enum boxes
                                // are refcounted shared handles by design
                                // (CLAUDE.md gotcha #23), not values needing a
                                // full clone.
                                Some(MirType::Struct(_)) | Some(MirType::Enum(_)) => {
                                    let retain_ref = ensure_func_ref_with_args(
                                        "kryos_struct_retain",
                                        builder,
                                        translator,
                                        module,
                                        1,
                                    )?;
                                    let c = builder.ins().call(retain_ref, &[val]);
                                    builder.inst_results(c)[0]
                                }
                                _ => val,
                            }
                        };
                        // Coerce stored_val to the field's Cranelift type before
                        // storing. translate_operand emits Constant::Int as I64
                        // regardless of dest field width, so a narrow field (i32,
                        // i16, i8, bool) would receive an 8-byte store into a
                        // 4/2/1-byte slot - overrunning past the calloc'd struct
                        // and corrupting adjacent heap. This mirrors the coercion
                        // already done in Instruction::StoreField and Instruction::Assign.
                        let val_ty = builder.func.dfg.value_type(stored_val);
                        let coerced = if val_ty != *cl_ty {
                            if is_float_type(val_ty) && !is_float_type(*cl_ty) {
                                builder.ins().bitcast(*cl_ty, MemFlags::new(), stored_val)
                            } else if !is_float_type(val_ty) && is_float_type(*cl_ty) {
                                builder.ins().bitcast(*cl_ty, MemFlags::new(), stored_val)
                            } else if val_ty.bits() < cl_ty.bits() {
                                builder.ins().sextend(*cl_ty, stored_val)
                            } else if val_ty.bits() > cl_ty.bits() {
                                builder.ins().ireduce(*cl_ty, stored_val)
                            } else {
                                stored_val
                            }
                        } else {
                            stored_val
                        };
                        builder
                            .ins()
                            .store(MemFlags::new(), coerced, ptr, *offset as i32);
                    }
                }

                Ok(Some(ptr))
            } else {
                // Unknown struct - fall back to a zero pointer.
                let val = builder.ins().iconst(types::I64, 0);
                Ok(Some(val))
            }
        }

        RValue::Field { object, field } => {
            let ptr = translate_operand(object, builder, translator, module)?;

            // Determine the struct type name from the object operand's local type.
            let struct_name = match object {
                Operand::Local(id) => translator
                    .mir_func
                    .locals
                    .iter()
                    .find(|l| l.id == *id)
                    .and_then(|l| match &l.ty {
                        MirType::Struct(name) => Some(name.clone()),
                        _ => None,
                    }),
                _ => None,
            };

            if let Some(name) = struct_name {
                if let Some(struct_def) = translator.struct_defs.get(&name).cloned() {
                    let layout = compute_struct_layout(&struct_def)?;
                    if let Some((_, offset, cl_ty)) =
                        layout.field_offsets.iter().find(|(n, _, _)| n == field)
                    {
                        let val = builder
                            .ins()
                            .load(*cl_ty, MemFlags::new(), ptr, *offset as i32);
                        // If the field is a @copy struct, deep-copy it so
                        // the extracted value is independent from the parent.
                        // Without this, dropping the parent would free the
                        // shared heap data (arrays, strings) still aliased
                        // by the extracted field value.
                        let field_mir_ty = struct_def
                            .iter()
                            .find(|(n, _)| n == field)
                            .map(|(_, t)| t.clone());
                        if let Some(MirType::Struct(ref inner_name)) = field_mir_ty {
                            if translator.copy_structs.contains(inner_name) {
                                if let Some(inner_def) =
                                    translator.struct_defs.get(inner_name).cloned()
                                {
                                    let copied = emit_deep_copy_struct(
                                        val, &inner_def, builder, translator, module,
                                    )?;
                                    return Ok(Some(copied));
                                }
                            }
                        }
                        // Step 44 (post-merge polish): retain Array / Str / Map
                        // field reads from a struct. The local that holds the
                        // result has its own logical reference (matched by a
                        // *_free call at scope exit). Safe with pure-no-op
                        // *_free in kryos-rt because over-retain just keeps
                        // bookkeeping accurate; never causes deallocation.
                        let retain_fn = match field_mir_ty {
                            Some(MirType::Array(_, _)) => Some("kryos_array_retain"),
                            Some(MirType::Str) => Some("kryos_string_retain"),
                            Some(MirType::Map { .. }) => Some("kryos_map_retain"),
                            _ => None,
                        };
                        if let Some(fname) = retain_fn {
                            let f = ensure_func_ref_with_args(
                                fname, builder, translator, module, 1,
                            )?;
                            let c = builder.ins().call(f, &[val]);
                            return Ok(Some(builder.inst_results(c)[0]));
                        }
                        return Ok(Some(val));
                    }
                }
            }

            // Tuple field access: tuples are stored as KryosArray at runtime.
            // Field names are "0", "1", "2", ... - parse as integer index.
            let tuple_idx = match object {
                Operand::Local(id) => translator
                    .mir_func
                    .locals
                    .iter()
                    .find(|l| l.id == *id)
                    .and_then(|l| match &l.ty {
                        MirType::Tuple(_) => field.parse::<i64>().ok(),
                        _ => None,
                    }),
                _ => None,
            };
            if let Some(idx) = tuple_idx {
                let idx_val = builder.ins().iconst(types::I64, idx);
                let get_ref =
                    ensure_func_ref_with_args("kryos_array_get", builder, translator, module, 2)?;
                let call = builder.ins().call(get_ref, &[ptr, idx_val]);
                let elem = builder.inst_results(call)[0];
                return Ok(Some(elem));
            }

            // Heuristic: when the object's type is opaque (e.g. MirType::I64 from
            // a map index whose element type wasn't propagated), scan all known
            // struct definitions for one that contains the requested field.
            // For ambiguous cases (field name shared across multiple structs),
            // scan the entire function body for ALL field accesses on the same
            // local and use the combined set to uniquely identify the struct.
            if let Operand::Local(obj_id) = object {
                let obj_id = *obj_id;

                // Collect all field names accessed on this local across the function.
                let mut accessed_fields: Vec<String> = vec![field.clone()];
                for bb in &translator.mir_func.blocks {
                    for instr in &bb.instructions {
                        if let Instruction::Assign {
                            value:
                                RValue::Field {
                                    object: Operand::Local(id),
                                    field: f,
                                },
                            ..
                        } = instr
                        {
                            if *id == obj_id && f != field {
                                accessed_fields.push(f.clone());
                            }
                        }
                    }
                }
                accessed_fields.sort();
                accessed_fields.dedup();

                // Find structs that have ALL the accessed field names.
                let mut candidates: Vec<(String, Vec<(String, MirType)>)> = translator
                    .struct_defs
                    .iter()
                    .filter(|(_, fields)| {
                        accessed_fields
                            .iter()
                            .all(|f| fields.iter().any(|(n, _)| n == f))
                    })
                    .map(|(name, fields)| (name.clone(), fields.clone()))
                    .collect();

                if candidates.len() == 1 {
                    let (_, struct_def) = candidates.remove(0);
                    let layout = compute_struct_layout(&struct_def)?;
                    if let Some((_, offset, cl_ty)) =
                        layout.field_offsets.iter().find(|(n, _, _)| n == field)
                    {
                        let val = builder
                            .ins()
                            .load(*cl_ty, MemFlags::new(), ptr, *offset as i32);
                        return Ok(Some(val));
                    }
                }
            }

            // No struct definition could be resolved for this field access.
            // Previously this returned a typed ZERO with only a stderr warning:
            // a silent miscompile that fed wrong data into the program. It is
            // unreachable for well-typed programs (the conformance/examples
            // gates exercise every field-access shape), so failing loudly here
            // converts a latent data-corruption landmine into a clear codegen
            // error that names the gap instead of masking it.
            Err(CodegenError::Internal(format!(
                "cannot resolve the struct type for field access `.{field}`: the \
                 object's static type did not propagate to a unique struct \
                 definition. This is a compiler bug (type/struct-propagation gap) \
                 -- please report it with a minimal reproducer."
            )))
        }

        RValue::Index { object, index } => {
            // Use the runtime kryos_array_get(arr, idx) function which
            // handles both KryosArray heap objects and bounds checking.
            let ptr = translate_operand(object, builder, translator, module)?;
            let idx_raw = translate_operand(index, builder, translator, module)?;
            // Widen index to i64 if it's i32 (e.g. struct field used as index).
            let idx_ty = builder.func.dfg.value_type(idx_raw);
            let idx = if idx_ty.is_int() && idx_ty.bits() < 64 {
                builder.ins().sextend(types::I64, idx_raw)
            } else {
                idx_raw
            };
            let get_ref =
                ensure_func_ref_with_args("kryos_array_get", builder, translator, module, 2)?;
            let call = builder.ins().call(get_ref, &[ptr, idx]);
            let raw_result = builder.inst_results(call)[0];

            // If the array element type is heap-owning, retain (or clone for
            // strings) so the reader becomes an additional owner. Without this,
            // reading a struct/enum/nested-array out of an array would share a
            // raw pointer with the array; when either side drops, the other
            // sees freed memory.
            let result = if let Operand::Local(id) = object {
                if let Some(local) = translator.mir_func.locals.iter().find(|l| l.id == *id) {
                    if let MirType::Array(elem_ty, _) = &local.ty {
                        match elem_ty.as_ref() {
                            MirType::Str => {
                                let clone_ref = ensure_func_ref_with_args(
                                    "kryos_string_clone",
                                    builder,
                                    translator,
                                    module,
                                    1,
                                )?;
                                let clone_call = builder.ins().call(clone_ref, &[raw_result]);
                                builder.inst_results(clone_call)[0]
                            }
                            MirType::Array(_, _) => {
                                let retain_ref = ensure_func_ref_with_args(
                                    "kryos_array_retain",
                                    builder,
                                    translator,
                                    module,
                                    1,
                                )?;
                                builder.ins().call(retain_ref, &[raw_result]);
                                raw_result
                            }
                            MirType::Map { .. } => {
                                // Map elements ARE ARC-refcounted (like Array/Str),
                                // unlike the malloc'd/free()'d struct-or-enum case
                                // this match's catch-all below is written for. This
                                // arm was missing entirely: a [map<K,V>] element read
                                // via Index fell through to the struct/enum
                                // alias-only `_` arm, so MIR's drop-insertion (which
                                // uniformly emits `drop(tmp)` = `kryos_map_release`
                                // for every heap-typed Index-read temp) decremented
                                // the map's real refcount with NO matching retain.
                                // One erroneous decrement per read; the Nth read
                                // after construction hit refcount 0 and freed the
                                // map out from under the array, so the NEXT read
                                // dereferenced freed memory -- a use-after-free
                                // segfault under repeated calls (`kryos run` only;
                                // LLVM/AOT's own field-read retain for Map already
                                // existed at RValue::Field, this Index path just
                                // never got the same treatment). Mirrors the
                                // existing `kryos_map_retain` call this file already
                                // uses for a struct FIELD read of Map type, a few
                                // hundred lines below.
                                let retain_ref = ensure_func_ref_with_args(
                                    "kryos_map_retain",
                                    builder,
                                    translator,
                                    module,
                                    1,
                                )?;
                                builder.ins().call(retain_ref, &[raw_result]);
                                raw_result
                            }
                            // A `shared` element read is an ALIAS (the LLVM backend never
                            // retained it): the shared-handle ownership pass retains it
                            // where the reader keeps it.
                            MirType::Function { .. } => {
                                let retain_ref = ensure_func_ref_with_args(
                                    "kryos_arc_retain",
                                    builder,
                                    translator,
                                    module,
                                    1,
                                )?;
                                builder.ins().call(retain_ref, &[raw_result]);
                                raw_result
                            }
                            // Struct/Enum elements are malloc'd and freed via
                            // free(), not ARC. Reading a pointer out of the
                            // array shares it with the array; the array's own
                            // drop only frees its elements when refcount==1,
                            // so views remain valid while the array lives.
                            // For independent copies, mark the struct @copy.
                            //
                            // NOTE: a plain Index read is intentionally left
                            // as an alias (no copy) here -- copying
                            // unconditionally on every read leaked one struct
                            // block per read that was never stored anywhere
                            // else (nothing in MIR's drop-tracking expects an
                            // Index-read temp to own fresh heap memory, so a
                            // codegen-only copy here is never freed). The
                            // double-free this comment used to describe
                            // (push(dest_arr, src_arr[i]) sharing
                            // src_arr[i]'s block with dest_arr) is fixed at
                            // the MIR level instead: `push`'s lowering
                            // (kryos-mir/src/lower.rs, FnCall arg lowering)
                            // detects a struct-typed Index/Field argument and
                            // inserts an explicit `__kryos_struct_index_clone`
                            // call (handled in this file's RValue::Call arm)
                            // between the read and the push, so only that
                            // specific aliasing-into-a-second-container shape
                            // pays for a copy -- ordinary reads (loop
                            // iteration, field access, printing) stay
                            // alias-only and leak-free.
                            _ => raw_result,
                        }
                    } else {
                        raw_result
                    }
                } else {
                    raw_result
                }
            } else {
                raw_result
            };

            Ok(Some(result))
        }

        RValue::ArcAlloc { inner } => {
            // shared <expr>: allocate ARC storage, store the value, return ptr.
            // 1. Evaluate the inner expression.
            let val = translate_operand(inner, builder, translator, module)?;
            // 2. Allocate 8 bytes (one i64 slot) via kryos_arc_alloc_i64(8).
            let func_ref = ensure_func_ref("kryos_arc_alloc", builder, translator, module)?;
            let size = builder.ins().iconst(types::I64, 8);
            let call_inst = builder.ins().call(func_ref, &[size]);
            let ptr = builder.inst_results(call_inst)[0];
            // 3. Store the inner value at the allocated pointer.
            builder.ins().store(MemFlags::new(), val, ptr, 0);
            // A struct/enum payload is a box the arc owns: register the drop
            // thunk that releases it with the last reference.
            let inner_ty = match inner {
                Operand::Local(id) => translator
                    .mir_func
                    .locals
                    .iter()
                    .find(|l| l.id == *id)
                    .map(|l| l.ty.clone()),
                _ => None,
            };
            if let Some(MirType::Struct(n) | MirType::Enum(n)) = inner_ty {
                let thunk = format!("__kryos_arc_drop_{n}");
                if translator.func_ids.contains_key(&thunk) {
                    let set_drop_ref = ensure_func_ref_with_args(
                        "kryos_arc_set_drop",
                        builder,
                        translator,
                        module,
                        2,
                    )?;
                    let thunk_ref =
                        ensure_func_ref_with_args(&thunk, builder, translator, module, 1)?;
                    let thunk_addr = builder.ins().func_addr(types::I64, thunk_ref);
                    builder.ins().call(set_drop_ref, &[ptr, thunk_addr]);
                }
            } else if let Some(thunk) = inner_ty
                .as_ref()
                .and_then(|t| {
                    kryos_mir::ir::arc_payload_drop_fn(t)
                        .map(str::to_string)
                        // An array / map payload whose elements own memory.
                        .or_else(|| kryos_mir::ir::arc_payload_typed_drop(t).filter(|n| translator.func_ids.contains_key(n)))
                })
                .filter(|_| {
                    let dest_name = dest.and_then(|d| translator.mir_func.locals.iter().find(|l| l.id == d)).and_then(|l| l.name.as_deref());
                    dest.is_some() && !kryos_mir::ir::arc_alloc_is_capture_box(dest_name)
                })
            {
                let thunk = thunk.as_str();
                // A str / array / map / closure payload: the arc owns that
                // handle and releases it with its last reference.
                let set_drop_ref =
                    ensure_func_ref_with_args("kryos_arc_set_drop", builder, translator, module, 2)?;
                let thunk_ref = ensure_func_ref_with_args(thunk, builder, translator, module, 1)?;
                let thunk_addr = builder.ins().func_addr(types::I64, thunk_ref);
                builder.ins().call(set_drop_ref, &[ptr, thunk_addr]);
            }
            Ok(Some(ptr))
        }

        RValue::EnumVariant {
            enum_name,
            variant_idx,
            fields,
        } => {
            // Enum layout: [tag: i64, field0: i64, field1: i64, ...]
            // All fields are stored as i64 (8 bytes each) for uniform layout.
            //
            // Heap-allocate via malloc so the pointer survives across function
            // returns (stack slots are invalidated when the frame is popped,
            // causing dangling-pointer crashes for returned enums).
            let max_fields = translator
                .enum_defs
                .get(enum_name.as_str())
                .map(|vs| vs.iter().map(|v| v.fields.len()).max().unwrap_or(0))
                .unwrap_or(0);
            let total_size = (1 + max_fields) as u32 * 8;

            // `kryos_calloc`, not libc malloc: the enum box carries the same
            // 16-byte header as a struct box, because `__kryos_drop_<Enum>`
            // runs the identical shared-owner preamble and free path.
            // calloc also zeroes the unused payload slots, so a drop helper
            // never sees a garbage pointer in a slot the active variant
            // does not use.
            let one_val = builder.ins().iconst(types::I64, 1);
            let size_val = builder.ins().iconst(types::I64, total_size as i64);
            let calloc_ref =
                ensure_func_ref_with_args("kryos_calloc", builder, translator, module, 2)?;
            let call = builder.ins().call(calloc_ref, &[one_val, size_val]);
            let ptr = builder.inst_results(call)[0];

            // Store tag at offset 0.
            let tag = builder.ins().iconst(types::I64, *variant_idx as i64);
            builder.ins().store(MemFlags::trusted(), tag, ptr, 0);

            // Give the new enum box an INDEPENDENT reference to any
            // heap-typed (str/array) payload field -- mirrors RValue::Struct's
            // non-@copy field handling above. Without this, a raw bit-copy
            // store left the new enum aliasing the SAME buffer as its source
            // operand (e.g. `Value.ListV(args)` where `args` is a
            // shared/borrowed `[Value]` array parameter) with no
            // compensating reference; a later independent drop of the
            // source local and of this enum's own field then double-freed
            // the same array (and, transitively, each of ITS enum-boxed
            // elements) -- LEDGER item 44. Array fields are deep-duped
            // (kryos_array_dup, same elem_kind encoding as the struct path
            // above, extended to Enum elements which share the struct box's
            // header layout and so also retain via kryos_struct_retain);
            // Str fields are cloned. Map-typed fields (and any field type
            // not covered here) intentionally stay a raw shared bit-copy,
            // matching the struct path's documented "maps stay shared"
            // policy.
            let variant_field_tys: Vec<MirType> = translator
                .enum_defs
                .get(enum_name.as_str())
                .and_then(|vs| vs.get(*variant_idx as usize))
                .map(|v| v.fields.clone())
                .unwrap_or_default();

            // Store payload fields at offsets 8, 16, 24, ...
            for (i, field_op) in fields.iter().enumerate() {
                let val = translate_operand(field_op, builder, translator, module)?;
                let field_ty = variant_field_tys.get(i);
                let stored_val = match field_ty {
                    Some(MirType::Array(elem, _)) => {
                        // elem_kind MUST match kryos_array_dup's own encoding (see the
                        // matching comment at the RValue::Struct non-@copy field-init
                        // site above) -- this match previously used the FREE-side
                        // numbering (Str=1/Array=2/Map=3/Struct+Enum=4) instead of
                        // kryos_array_dup's actual DUP-side one, so elem_kind=3 (Map)
                        // silently skipped every retain branch. LEDGER item 44 WAVE 1:
                        // this is the t10/closure-counter bug -- `Value.Closure`'s
                        // `env: [map<str, Value>]` field is exactly an Array-of-Map
                        // payload, under-retained on construction, freed one owner
                        // early, later read as an empty/wiped map ("unbound symbol").
                        let elem_kind = array_dup_kind(elem.as_ref());
                        let dup_ref = ensure_func_ref_with_args(
                            "kryos_array_dup",
                            builder,
                            translator,
                            module,
                            2,
                        )?;
                        let k = builder.ins().iconst(types::I64, elem_kind);
                        let c = builder.ins().call(dup_ref, &[val, k]);
                        builder.inst_results(c)[0]
                    }
                    Some(MirType::Str) => {
                        let clone_ref = ensure_func_ref_with_args(
                            "kryos_string_clone",
                            builder,
                            translator,
                            module,
                            1,
                        )?;
                        let c = builder.ins().call(clone_ref, &[val]);
                        builder.inst_results(c)[0]
                    }
                    _ => val,
                };
                let offset = ((i + 1) * 8) as i32;
                builder
                    .ins()
                    .store(MemFlags::trusted(), stored_val, ptr, offset);
            }

            Ok(Some(ptr))
        }

        RValue::EnumTag { operand } => {
            // Load the tag (i64) from offset 0 of the enum value pointer.
            let ptr = translate_operand(operand, builder, translator, module)?;
            let tag = builder.ins().load(types::I64, MemFlags::new(), ptr, 0);
            Ok(Some(tag))
        }

        RValue::EnumPayload {
            operand,
            enum_name,
            variant_idx,
            field_idx,
        } => {
            // Load the field value from offset (1 + field_idx) * 8.
            let ptr = translate_operand(operand, builder, translator, module)?;
            let offset = ((field_idx + 1) * 8) as i32;

            // Look up the actual field type from enum_defs so we load with
            // the correct Cranelift type (e.g. f64 instead of i64).
            let cl_ty = translator
                .enum_defs
                .get(enum_name.as_str())
                .and_then(|variants| variants.get(*variant_idx as usize))
                .and_then(|variant| variant.fields.get(*field_idx as usize))
                .map(|mir_ty| match mir_ty {
                    MirType::F64 => types::F64,
                    MirType::F32 => types::F32,
                    MirType::Bool => types::I8,
                    _ => types::I64,
                })
                .unwrap_or(types::I64);
            let val = builder.ins().load(cl_ty, MemFlags::new(), ptr, offset);
            // Str/Array payloads are a PURE bit-copy here (no retain): the
            // caller (MIR lowering) is responsible for retaining a payload it
            // wants the binding to independently own -- see `lower_match`'s
            // "match &field_type" retain block in kryos-mir/src/lower.rs,
            // which explicitly emits `kryos_string_retain_opt` /
            // `kryos_array_retain_opt` for str/array/map Ident-bound payloads
            // and pairs it with letting that binding's own scope-end Drop
            // fire. This function used to ALSO retain (via `kryos_string_clone`
            // / `kryos_array_retain`) unconditionally on every read, which
            // double-counted against that MIR-level retain: the payload
            // binding ended up with TWO extra references but only ONE extra
            // release (its own drop) plus the enum's own one-time field
            // free, so the string/array buffer was never fully released
            // (measured: a str-payload enum matched in a loop leaked ~400MB
            // over 3M iterations on this backend even after the MIR-level
            // fix, while the LLVM backend -- which never had this implicit
            // retain -- was already flat). The old comment here explained
            // this retain-on-read was added so `match p {...}; match p
            // {...}` (matching the same enum twice) wouldn't alias a zeroed
            // slot; that concern was about a REMOVED "zero the slot on
            // read" pseudo-move, not about needing a retain per se -- a
            // plain bit-copy (this function's current behavior, matching
            // the Struct/Enum arm below and LLVM's `extractvalue`) already
            // doesn't zero anything, so reading the same enum's payload
            // twice safely aliases the same buffer both times, exactly like
            // LLVM. Each MIR call site that needs the binding to survive
            // independently (lower_match's Ident-bind, `let`/reassignment
            // "share" rules, etc.) already retains explicitly where needed.
            // Every payload read is an ALIAS, as on the LLVM backend: the MIR
            // retains where a binding keeps it. A function payload used to be
            // retained here too, and nothing released that reference, so a
            // closure bound by `E.F(f) => ..` leaked with its captures on both
            // Cranelift backends (1.4.1, leak_closure_enum_payload).
            // Widen bools back to i64 for consistency with the rest of codegen.
            let val = if cl_ty == types::I8 {
                builder.ins().uextend(types::I64, val)
            } else {
                val
            };
            Ok(Some(val))
        }

        RValue::Cast { operand, ty } => {
            let val = translate_operand(operand, builder, translator, module)?;
            let src_ty = type_of_operand_hint(operand, &translator.mir_func.locals);
            let dest_ty = mir_type_to_cl(ty)?.unwrap_or(types::I64);
            let src_unsigned = is_unsigned_operand(operand, &translator.mir_func.locals);
            let dest_unsigned = is_unsigned_mir_type(ty);
            let result =
                translate_cast(val, src_ty, dest_ty, src_unsigned, dest_unsigned, builder)?;
            Ok(Some(result))
        }

        RValue::Closure {
            func_name,
            captures,
        } => {
            // Uniform env-based calling convention for ALL function values.
            // Layout: [thunk_fn_ptr, cap0, cap1, ...]
            // CallIndirect loads fn from env[0] and calls thunk(env, user_args...).
            // The thunk unpacks captures and calls the original function.

            let env_thunk_name = format!("{func_name}_env");
            let has_thunk = translator.func_ids.contains_key(&env_thunk_name);

            if has_thunk {
                // LEDGER item 7b: a mutating closure gets ONE extra i64
                // "lock word" slot at the end of the env (offset
                // `(1+captures.len())*8`), seeded 0 below and used by the
                // module-level thunk-body loop to serialize concurrent
                // calls to the SAME shared (spawn-retained) env -- see
                // `closure_needs_lock`'s doc comment.
                let needs_lock = translator.closure_needs_lock.contains(func_name.as_str());
                // Allocate env via ARC: [thunk_ptr, cap0, cap1, ...]
                let env_slots = 1 + captures.len() + if needs_lock { 1 } else { 0 };
                let env_size = (env_slots * 8) as i64;
                let size_val = builder.ins().iconst(types::I64, env_size);
                let arc_alloc_ref =
                    ensure_func_ref("kryos_arc_alloc", builder, translator, module)?;
                let call = builder.ins().call(arc_alloc_ref, &[size_val]);
                let ptr = builder.inst_results(call)[0];

                // Store thunk function pointer at offset 0.
                let thunk_ref = ensure_func_ref_with_args(
                    &env_thunk_name,
                    builder,
                    translator,
                    module,
                    1 + captures.len(),
                )?;
                let thunk_addr = builder.ins().func_addr(types::I64, thunk_ref);
                builder.ins().store(MemFlags::new(), thunk_addr, ptr, 0);

                // Store captures at offsets 8, 16, ...
                // Clone/retain heap-typed captures so the closure owns them
                // independently of the original local's lifetime.
                for (i, cap) in captures.iter().enumerate() {
                    let val = translate_operand(cap, builder, translator, module)?;
                    let offset = ((i + 1) * 8) as i32;

                    let cap_ty = match cap {
                        Operand::Local(id) => translator
                            .mir_func
                            .locals
                            .iter()
                            .find(|l| l.id == *id)
                            .map(|l| l.ty.clone()),
                        _ => None,
                    };

                    let store_val = match cap_ty.as_ref() {
                        Some(MirType::Str) => {
                            let f = ensure_func_ref_with_args(
                                "kryos_string_clone",
                                builder,
                                translator,
                                module,
                                1,
                            )?;
                            let c = builder.ins().call(f, &[val]);
                            builder.inst_results(c)[0]
                        }
                        // An array whose elements the array drop releases (str,
                        // array, map, struct, enum, closure, releasable tuple):
                        // the env owns its own reference to each element (the
                        // capturing scope drops its array and releases the ones
                        // it holds). A bare header clone left the env reading
                        // elements the scope-end drop had already freed.
                        Some(MirType::Array(elem, _)) if array_dup_kind(elem.as_ref()) != 0 => {
                            let f = ensure_func_ref_with_args(
                                "kryos_array_dup",
                                builder,
                                translator,
                                module,
                                2,
                            )?;
                            let k = builder.ins().iconst(types::I64, array_dup_kind(elem));
                            let c = builder.ins().call(f, &[val, k]);
                            builder.inst_results(c)[0]
                        }
                        Some(MirType::Array(_, _)) => {
                            let f = ensure_func_ref_with_args(
                                "kryos_array_clone",
                                builder,
                                translator,
                                module,
                                1,
                            )?;
                            let c = builder.ins().call(f, &[val]);
                            builder.inst_results(c)[0]
                        }
                        Some(MirType::Map { .. }) => {
                            let f = ensure_func_ref_with_args(
                                "kryos_map_clone",
                                builder,
                                translator,
                                module,
                                1,
                            )?;
                            let c = builder.ins().call(f, &[val]);
                            builder.inst_results(c)[0]
                        }
                        Some(MirType::Function { .. }) | Some(MirType::Shared(_)) => {
                            let f = ensure_func_ref_with_args(
                                "kryos_arc_retain",
                                builder,
                                translator,
                                module,
                                1,
                            )?;
                            builder.ins().call(f, &[val]);
                            val
                        }
                        // Struct/Enum captures: box into an INDEPENDENT
                        // calloc'd block (deep copy) rather than storing the
                        // raw shared pointer. Without this, a struct captured
                        // by more than one closure env that both reach
                        // teardown (e.g. a nested closure whose inner lambda
                        // also captures the outer's struct, or the map-value
                        // case in gotcha #11) has EVERY env's dropper call
                        // `free()` on the SAME block -- a double-free
                        // (Cranelift-only exit 127; the enclosing scope's own
                        // copy of the struct is a further independent alias).
                        // Mirrors the LLVM/AOT backend's `RValue::Closure`
                        // capture-store, which already `kryos_calloc`s a
                        // fresh copy for Struct/Enum/Tuple captures for
                        // exactly this reason -- this closes the same gap on
                        // the JIT side using the existing deep-copy helpers
                        // (`emit_struct_deep_copy`/`emit_enum_deep_copy`)
                        // already relied on elsewhere (@copy struct params,
                        // array/field-read aliasing) to avoid the identical
                        // double-free shape.
                        Some(MirType::Struct(sname))
                            if translator.struct_defs.contains_key(sname) =>
                        {
                            emit_struct_deep_copy(
                                sname,
                                val,
                                builder,
                                translator,
                                module,
                                &mut HashSet::new(),
                            )?
                        }
                        Some(MirType::Enum(ename)) if translator.enum_defs.contains_key(ename) => {
                            emit_enum_deep_copy(
                                ename,
                                val,
                                builder,
                                translator,
                                module,
                                &mut HashSet::new(),
                            )?
                        }
                        _ => val,
                    };

                    builder.ins().store(MemFlags::new(), store_val, ptr, offset);
                }

                // Seed the lock word (LEDGER item 7b) at the slot right
                // after the last capture -- 0 = unlocked, matching
                // `kryos_mutex_lock`'s `AtomicBool::new(false)` layout.
                // Lives inside this SAME env allocation, so it shares the
                // env's ARC lifetime; no separate alloc/drop needed.
                if needs_lock {
                    let lock_offset = ((1 + captures.len()) * 8) as i32;
                    let zero = builder.ins().iconst(types::I64, 0);
                    builder
                        .ins()
                        .store(MemFlags::new(), zero, ptr, lock_offset);
                }

                // Register a dropper function so captured heap values are freed
                // when the closure's ARC ref count reaches zero.
                let dropper_name = format!("{func_name}_drop");
                if translator.func_ids.contains_key(&dropper_name) {
                    let set_drop_ref = ensure_func_ref_with_args(
                        "kryos_arc_set_drop",
                        builder,
                        translator,
                        module,
                        2,
                    )?;
                    let dropper_ref =
                        ensure_func_ref_with_args(&dropper_name, builder, translator, module, 1)?;
                    let dropper_addr = builder.ins().func_addr(types::I64, dropper_ref);
                    builder.ins().call(set_drop_ref, &[ptr, dropper_addr]);
                }

                Ok(Some(ptr))
            } else {
                // No thunk generated - raw function pointer (built-in).
                let func_ref = ensure_func_ref_with_args(
                    func_name,
                    builder,
                    translator,
                    module,
                    captures.len(),
                )?;
                Ok(Some(builder.ins().func_addr(types::I64, func_ref)))
            }
        }

        RValue::Map(entries) => {
            // Create map via kryos_map_new, then insert each entry.
            let new_ref =
                ensure_func_ref_with_args("kryos_map_new", builder, translator, module, 0)?;
            let call = builder.ins().call(new_ref, &[]);
            let map_handle = builder.inst_results(call)[0];

            if !entries.is_empty() {
                // Use string-aware insert if keys are strings.
                let has_str_keys = entries
                    .first()
                    .map(|(k, _)| is_string_operand(k, &translator.mir_func.locals))
                    .unwrap_or(false);
                let insert_fn = if has_str_keys {
                    "kryos_map_insert_str"
                } else {
                    "kryos_map_insert"
                };
                let insert_ref =
                    ensure_func_ref_with_args(insert_fn, builder, translator, module, 3)?;
                for (k, v) in entries {
                    let mut key_val = translate_operand(k, builder, translator, module)?;
                    let mut val_val = translate_operand(v, builder, translator, module)?;
                    // The insert runtime takes i64 key/value slots: widen a
                    // char (i32) / small int and bit-cast a float, exactly as
                    // the `m[k] = v` call path does. Without this a char or
                    // float key (`{'a': 7}`, `{-1.5: 7}`) failed the verifier.
                    for slot in [&mut key_val, &mut val_val] {
                        let ty = builder.func.dfg.value_type(*slot);
                        if is_float_type(ty) {
                            *slot = builder.ins().bitcast(types::I64, MemFlags::new(), *slot);
                        } else if ty.is_int() && ty.bits() < 64 {
                            *slot = builder.ins().sextend(types::I64, *slot);
                        }
                    }
                    builder
                        .ins()
                        .call(insert_ref, &[map_handle, key_val, val_val]);
                }
            }

            Ok(Some(map_handle))
        }

        RValue::StringConcat(parts) => {
            if parts.is_empty() {
                let val = builder.ins().iconst(types::I64, 0);
                Ok(Some(val))
            } else if parts.len() == 1 {
                let val = coerce_to_string(&parts[0], builder, translator, module)?;
                // A single STR part (`"{s.name}"`) is the operand's own handle;
                // the concat result is an owned temp that gets its own drop,
                // so it needs its own reference or the string is freed twice.
                if is_string_operand(&parts[0], &translator.mir_func.locals) {
                    let r = ensure_func_ref_with_args("kryos_string_retain", builder, translator, module, 1)?;
                    builder.ins().call(r, &[val]);
                }
                Ok(Some(val))
            } else {
                // Fold: acc = concat(parts[0], parts[1]), then concat(acc, parts[2]), ...
                let func_ref = ensure_func_ref("kryos_string_concat", builder, translator, module)?;
                let free_ref =
                    ensure_func_ref_with_args("kryos_string_free", builder, translator, module, 1)?;
                // A non-str part (`"nm{i}"` -> str_concat("nm", i)) is
                // converted to a FRESH string only this concat sees; free it
                // once copied in. Unfreed, every interpolated number leaked its
                // text (103MB per 1.6M evaluations).
                let fresh0 = !is_string_operand(&parts[0], &translator.mir_func.locals);
                let fresh1 = !is_string_operand(&parts[1], &translator.mir_func.locals);
                let first = coerce_to_string(&parts[0], builder, translator, module)?;
                let second = coerce_to_string(&parts[1], builder, translator, module)?;
                let call = builder.ins().call(func_ref, &[first, second]);
                let mut acc = builder.inst_results(call)[0];
                if fresh0 {
                    builder.ins().call(free_ref, &[first]);
                }
                if fresh1 {
                    builder.ins().call(free_ref, &[second]);
                }
                for part in &parts[2..] {
                    let fresh = !is_string_operand(part, &translator.mir_func.locals);
                    let next_val = coerce_to_string(part, builder, translator, module)?;
                    let old_acc = acc;
                    let call = builder.ins().call(func_ref, &[acc, next_val]);
                    acc = builder.inst_results(call)[0];
                    // Free the intermediate concat result that was just replaced.
                    builder.ins().call(free_ref, &[old_acc]);
                    if fresh {
                        builder.ins().call(free_ref, &[next_val]);
                    }
                }
                Ok(Some(acc))
            }
        }

        RValue::Range {
            start,
            end,
            inclusive,
        } => {
            // Range layout: [start: i64, end: i64, inclusive: i64] - 24 bytes.
            // Heap-allocate so the pointer survives across function returns.
            let size_val = builder.ins().iconst(types::I64, 24);
            let malloc_ref = ensure_func_ref_with_args("malloc", builder, translator, module, 1)?;
            let call = builder.ins().call(malloc_ref, &[size_val]);
            let ptr = builder.inst_results(call)[0];

            let start_val = match start {
                Some(op) => translate_operand(op, builder, translator, module)?,
                None => builder.ins().iconst(types::I64, 0),
            };
            builder.ins().store(MemFlags::trusted(), start_val, ptr, 0);

            let end_val = match end {
                Some(op) => translate_operand(op, builder, translator, module)?,
                None => builder.ins().iconst(types::I64, i64::MAX),
            };
            builder.ins().store(MemFlags::trusted(), end_val, ptr, 8);

            let incl_val = builder.ins().iconst(types::I64, *inclusive as i64);
            builder.ins().store(MemFlags::trusted(), incl_val, ptr, 16);

            Ok(Some(ptr))
        }

        RValue::AddrOf { local, mutable: _ } => {
            // Take the address of a local variable.
            // Use a persistent borrow slot so mutations through the pointer
            // are visible when we reload the variable.
            let cl_ty = translator
                .mir_func
                .locals
                .iter()
                .find(|l| l.id == *local)
                .and_then(|l| mir_type_to_cl(&l.ty).ok().flatten())
                .unwrap_or(types::I64);
            let slot = if let Some(existing) = translator.borrow_slots.get(&local.0) {
                *existing
            } else {
                let slot_size = if cl_ty == types::I128 { 16 } else { 8 };
                let new_slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    slot_size,
                    0,
                ));
                translator.borrow_slots.insert(local.0, new_slot);
                new_slot
            };
            // Store the current value of the local into the slot.
            let val = builder.use_var(translator.variables[&local.0]);
            builder.ins().stack_store(val, slot, 0);
            // Return the address of the slot.
            let addr = builder.ins().stack_addr(types::I64, slot, 0);
            Ok(Some(addr))
        }

        RValue::Deref { operand } => {
            // Load from a reference/pointer.
            let ptr = translate_operand(operand, builder, translator, module)?;
            // Determine the target type from the dest local.
            let cl_ty = dest
                .and_then(|d| {
                    translator
                        .mir_func
                        .locals
                        .iter()
                        .find(|l| l.id == d)
                        .and_then(|l| mir_type_to_cl(&l.ty).ok().flatten())
                })
                .unwrap_or(types::I64);
            let val = builder.ins().load(cl_ty, MemFlags::new(), ptr, 0);
            Ok(Some(val))
        }

        RValue::Comptime(inner) => {
            // Comptime: lower inner RValue directly.
            translate_rvalue(inner, builder, translator, module, dest)
        }

        RValue::MakeTraitObject {
            value,
            concrete_type,
            trait_name,
            owns_data,
        } => {
            // Dynamic dispatch: heap-allocate a fat pointer
            // [data, drop_fn, vtable_entry...]. It is an ARC object, so it
            // survives the current scope and is freed with its last reference.
            let data_val = translate_operand(value, builder, translator, module)?;
            // `owns`: the trait object takes its own owner of the struct box
            // (retain), and its drop slot names the struct's drop helper, which
            // the ARC drop hook (`kryos_dyn_drop`) runs at the last release.
            let owns = *owns_data
                && concrete_type != "Map"
                && translator.struct_defs.contains_key(concrete_type.as_str())
                && !translator.copy_structs.contains(concrete_type.as_str());

            // Look up the trait method(s) for this concrete type.
            let vtable_key = (concrete_type.clone(), trait_name.clone());
            let mut method_names = translator
                .mir_module_trait_methods
                .get(&vtable_key)
                .cloned()
                .unwrap_or_default();
            // A MONOMORPHIZED generic struct (`Wrap___i64`) uses the vtable
            // registered under its BASE name (`Wrap`): `impl<T> Trait for
            // Wrap<T>` registers the impl once under the generic base, not per
            // instantiation. Without this fallback the lookup returned an empty
            // method list, the fat pointer's function slot was left as
            // uninitialized malloc memory, and the vtable call jumped through
            // garbage -> SIGSEGV. Retry under the demangled base name.
            // 1.4.1 round 20: not `split("___")` (`Bx____i64` is `Bx_<i64>`,
            // not `Bx`); every generic base the name can be read as is a
            // candidate, and more than one is a compile error, never a guess.
            if method_names.is_empty() {
                let bases: Vec<&String> = translator
                    .mir_module_trait_methods
                    .keys()
                    .filter(|(b, t)| t == trait_name && concrete_type.starts_with(&format!("{b}___")))
                    .map(|(b, _)| b)
                    .collect();
                if bases.len() > 1 {
                    return Err(CodegenError::UnsupportedOperation(format!(
                        "no vtable for `{concrete_type}` as `dyn {trait_name}`, and its name reads as an instance of more than one generic type"
                    )));
                }
                if let Some(base) = bases.first() {
                    {
                        method_names = translator
                            .mir_module_trait_methods
                            .get(&((*base).clone(), trait_name.clone()))
                            .cloned()
                            .unwrap_or_default();
                    }
                }
            }

            // Heap-allocate fat pointer: [data (i64), drop_fn, fn_ptr_0, fn_ptr_1, ...]
            let num_methods = method_names.len().max(1) as u32;
            let alloc_size = (16 + 8 * num_methods) as i64;

            let alloc_ref =
                ensure_func_ref_with_args("kryos_arc_alloc_i64", builder, translator, module, 1)?;
            let size_val = builder.ins().iconst(types::I64, alloc_size);
            let call_inst = builder.ins().call(alloc_ref, &[size_val]);
            let fat_ptr = builder.inst_results(call_inst)[0];

            // Store the data value.
            builder.ins().store(MemFlags::new(), data_val, fat_ptr, 0);

            // Store the data's drop helper (0 = the box does not own its data).
            if owns {
                let retain_ref =
                    ensure_func_ref_with_args("kryos_struct_retain", builder, translator, module, 1)?;
                builder.ins().call(retain_ref, &[data_val]);
                let helper = format!("__kryos_drop_{concrete_type}");
                let helper = if translator.func_ids.contains_key(&helper) {
                    helper
                } else {
                    "kryos_free".to_string()
                };
                let helper_ref = ensure_func_ref_with_args(&helper, builder, translator, module, 1)?;
                let helper_addr = builder.ins().func_addr(types::I64, helper_ref);
                builder.ins().store(MemFlags::new(), helper_addr, fat_ptr, 8);
                let hook_ref =
                    ensure_func_ref_with_args("kryos_dyn_drop", builder, translator, module, 1)?;
                let hook_addr = builder.ins().func_addr(types::I64, hook_ref);
                let set_drop_ref =
                    ensure_func_ref_with_args("kryos_arc_set_drop", builder, translator, module, 2)?;
                builder.ins().call(set_drop_ref, &[fat_ptr, hook_addr]);
            } else {
                let zero = builder.ins().iconst(types::I64, 0);
                builder.ins().store(MemFlags::new(), zero, fat_ptr, 8);
            }

            // Store each method function pointer.
            for (i, method_name) in method_names.iter().enumerate() {
                let func_ref =
                    ensure_func_ref_with_args(method_name, builder, translator, module, 1)?;
                let fn_addr = builder.ins().func_addr(types::I64, func_ref);
                builder
                    .ins()
                    .store(MemFlags::new(), fn_addr, fat_ptr, 16 + 8 * i as i32);
            }

            Ok(Some(fat_ptr))
        }

        RValue::VtableCall {
            object,
            method_index,
            args,
            return_ty,
        } => {
            // Dynamic dispatch: load data and method fn_ptr from the fat pointer.
            let fat_ptr = translate_operand(object, builder, translator, module)?;

            // Load the data pointer (offset 0).
            let data_ptr = builder.ins().load(types::I64, MemFlags::new(), fat_ptr, 0);
            // Load the method fn_ptr (offset 16 + 8 * method_index; slot 1 is
            // the data drop helper).
            let fn_offset = 16 + 8 * (*method_index as i32);
            let fn_ptr = builder
                .ins()
                .load(types::I64, MemFlags::new(), fat_ptr, fn_offset);

            // Build argument list: data_ptr (self) + any extra args. The
            // signature's param types must match the VALUES actually passed:
            // the old all-I64 signature ICEd the Cranelift verifier ("arg has
            // type f64, expected i64") for any dyn method taking an f64 or
            // bool parameter, because translate_operand naturally produces
            // F64/I8-typed values. The vtable holds the impl method's DIRECT
            // function pointer (no adapter thunk on this backend), so the
            // call must use the method's natural ABI: f64 args stay F64
            // (XMM), narrow ints/bools widen to the I64 the method's own
            // prologue expects.
            let mut translated: Vec<cranelift_codegen::ir::Value> = Vec::with_capacity(args.len());
            for arg in args {
                let a = translate_operand(arg, builder, translator, module)?;
                let vt = builder.func.dfg.value_type(a);
                let a = if vt.is_int() && vt.bits() < 64 {
                    builder.ins().uextend(types::I64, a)
                } else {
                    a
                };
                translated.push(a);
            }
            let mut sig = module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // self/data
            for a in &translated {
                sig.params.push(AbiParam::new(builder.func.dfg.value_type(*a)));
            }

            // Use the actual return type from the trait method signature.
            let ret_cranelift_ty = match return_ty {
                kryos_mir::ir::MirType::F64 => types::F64,
                kryos_mir::ir::MirType::Bool => types::I64, // bools are i64 at ABI level
                kryos_mir::ir::MirType::Void => types::I64, // void methods still return 0
                _ => types::I64, // i64, str (pointer), struct (pointer), etc.
            };
            let is_void = matches!(return_ty, kryos_mir::ir::MirType::Void);
            if !is_void {
                sig.returns.push(AbiParam::new(ret_cranelift_ty));
            }

            let sig_ref = builder.import_signature(sig);
            let mut call_args = vec![data_ptr];
            call_args.extend(translated.iter().copied());

            let call = builder.ins().call_indirect(sig_ref, fn_ptr, &call_args);
            if is_void {
                Ok(Some(builder.ins().iconst(types::I64, 0)))
            } else {
                let result = builder.inst_results(call)[0];
                Ok(Some(result))
            }
        }
    }
}

/// Materialize a string LITERAL as a pointer to a static, IMMORTAL
/// KryosString header, interning by content so each unique literal gets
/// exactly one header for the whole module (leak fix, mirrors the LLVM
/// backend's `intern_string`/`.hdr` global -- see the doc comment on
/// `global_string_constants` in `compile_module_with_options`).
///
/// Previously every evaluation of a string constant (as a call argument via
/// `translate_operand`, or as a direct `RValue::ConstString`/`type_of`/
/// `assert`-default-message value) called `kryos_string_new`: a fresh heap
/// allocation on EVERY evaluation. A literal is a bare `Operand::Constant`/
/// `RValue::ConstString` with no MIR `LocalId`, so no drop pass (temp-drop or
/// scope-end) can ever target it -- each evaluation leaked unconditionally.
/// A literal map key evaluated twice per loop iteration (`m["k"] = ..;
/// .. m["k"] ..`) leaked 2 heap strings/iteration, unbounded over the loop
/// (measured: a 3M-iteration `map<str,i64>` loop with a literal key leaked
/// ~357MB on this backend while the LLVM backend, which already had this fix,
/// stayed flat at ~4MB).
///
/// The header's `ref_count` is a huge negative sentinel: `kryos_string_free`
/// no-ops whenever `rc <= 0`, and an unconditional retain can increment it
/// for eons without ever reaching a value that would trigger a free.
fn emit_string_literal<M: Module>(
    s: &str,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    let header_id = if let Some(id) = translator.string_constants.get(s) {
        *id
    } else {
        let bytes_name = format!(".str.{}", translator.string_counter);
        *translator.string_counter += 1;
        let header_name = format!(".str.{}.hdr", translator.string_counter);
        *translator.string_counter += 1;

        let bytes_id = module
            .declare_data(&bytes_name, Linkage::Local, false, false)
            .map_err(CodegenError::Module)?;
        let mut bytes_desc = DataDescription::new();
        let mut bytes = s.as_bytes().to_vec();
        let str_len = bytes.len() as i64;
        bytes.push(0); // null terminator
        bytes_desc.define(bytes.into_boxed_slice());
        module
            .define_data(bytes_id, &bytes_desc)
            .map_err(CodegenError::Module)?;

        // Immortal KryosString header: { len: i64, cap: i64, data: ptr,
        // ref_count: i64 }, matching #[repr(C)] KryosString in kryos-rt.
        // ref_count = i64::MIN / 2 (same sentinel the LLVM backend uses):
        // deeply negative so `rc <= 0` checks always no-op the free/never
        // reach zero even after an unbounded number of retains.
        const IMMORTAL_RC: i64 = -4611686018427387904;
        // `writable = true`: retain/release call sites read-modify-write the
        // `ref_count` field in place (e.g. `kryos_string_retain_opt`). A
        // read-only ("rodata") header segfaults the instant ANYTHING retains
        // the literal -- e.g. passing it as an argument to a non-builtin
        // function, which the compiler defensively retains before the call.
        // (LLVM's equivalent is a plain `global` -- mutable by default, only
        // `constant` globals go read-only -- so this divergence didn't show
        // up there.)
        let header_id = module
            .declare_data(&header_name, Linkage::Local, true, false)
            .map_err(CodegenError::Module)?;
        let mut header_desc = DataDescription::new();
        // `data` field (offset 16..24) is left zero here; write_data_addr
        // below registers a relocation that patches it to point at the
        // bytes object once addresses are resolved.
        let mut header_bytes = vec![0u8; 32];
        header_bytes[0..8].copy_from_slice(&str_len.to_le_bytes());
        header_bytes[8..16].copy_from_slice(&str_len.to_le_bytes());
        header_bytes[24..32].copy_from_slice(&IMMORTAL_RC.to_le_bytes());
        header_desc.define(header_bytes.into_boxed_slice());
        let bytes_gv_in_header = module.declare_data_in_data(bytes_id, &mut header_desc);
        header_desc.write_data_addr(16, bytes_gv_in_header, 0);
        module
            .define_data(header_id, &header_desc)
            .map_err(CodegenError::Module)?;

        translator.string_constants.insert(s.to_string(), header_id);
        header_id
    };

    let gv = module.declare_data_in_func(header_id, builder.func);
    Ok(builder.ins().global_value(types::I64, gv))
}

// ---------------------------------------------------------------------------
// Operand translation
// ---------------------------------------------------------------------------

fn translate_operand<M: Module>(
    operand: &Operand,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    match operand {
        Operand::Local(id) => {
            let var = translator
                .variables
                .get(&id.0)
                .copied()
                .ok_or_else(|| CodegenError::Internal(format!("undefined local _{}", id.0)))?;
            Ok(builder.use_var(var))
        }
        Operand::Constant(c) => match c {
            Constant::Int(n) => Ok(builder.ins().iconst(types::I64, *n)),
            Constant::Float(n) => Ok(builder.ins().f64const(*n)),
            Constant::Bool(b) => Ok(builder.ins().iconst(types::I8, *b as i64)),
            Constant::Str(s) => {
                // Immortal static header, interned by content -- see
                // `emit_string_literal`'s doc comment (leak fix: this used to
                // call kryos_string_new fresh on every evaluation, so a
                // literal used as a repeated call argument -- e.g. a map key
                // `m["k"] = ..` inside a loop -- leaked one allocation per
                // evaluation forever).
                emit_string_literal(s, builder, translator, module)
            }
            Constant::None => Ok(builder.ins().iconst(types::I64, 0)),
        },
    }
}

// ---------------------------------------------------------------------------
// Binary operations
// ---------------------------------------------------------------------------

/// Width and signedness of a MIR integer type (None for anything else).
fn mir_int_shape_cl(t: &MirType) -> Option<(u32, bool)> {
    Some(match t {
        MirType::I8 => (8, false),
        MirType::I16 => (16, false),
        MirType::I32 => (32, false),
        MirType::I64 => (64, false),
        MirType::U8 => (8, true),
        MirType::U16 => (16, true),
        MirType::U32 => (32, true),
        MirType::U64 => (64, true),
        _ => return None,
    })
}

/// Branch to a cold block that reports the overflow and stops when `cond` is set.
fn emit_overflow_trap_if<M: Module>(
    cond: cranelift_codegen::ir::Value,
    op_code: i64,
    bits: i64,
    unsigned: bool,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<(), CodegenError> {
    let trap_block = builder.create_block();
    let ok_block = builder.create_block();
    builder.set_cold_block(trap_block);
    builder.ins().brif(cond, trap_block, &[], ok_block, &[]);
    builder.switch_to_block(trap_block);
    builder.seal_block(trap_block);
    let panic_ref = ensure_func_ref_with_args("kryos_overflow_panic", builder, translator, module, 3)?;
    let a = builder.ins().iconst(types::I64, op_code);
    let b = builder.ins().iconst(types::I64, bits);
    let c = builder.ins().iconst(types::I64, i64::from(unsigned));
    builder.ins().call(panic_ref, &[a, b, c]);
    builder.ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(2));
    builder.switch_to_block(ok_block);
    builder.seal_block(ok_block);
    Ok(())
}

fn emit_overflow_op(
    op: MirBinOp,
    unsigned: bool,
    lhs: cranelift_codegen::ir::Value,
    rhs: cranelift_codegen::ir::Value,
    builder: &mut FunctionBuilder,
) -> (cranelift_codegen::ir::Value, cranelift_codegen::ir::Value) {
    match (op, unsigned) {
        (MirBinOp::Add, false) => builder.ins().sadd_overflow(lhs, rhs),
        (MirBinOp::Add, true) => builder.ins().uadd_overflow(lhs, rhs),
        (MirBinOp::Sub, false) => builder.ins().ssub_overflow(lhs, rhs),
        (MirBinOp::Sub, true) => builder.ins().usub_overflow(lhs, rhs),
        (_, false) => builder.ins().smul_overflow(lhs, rhs),
        (_, true) => builder.ins().umul_overflow(lhs, rhs),
    }
}

/// `lhs op rhs` for `+ - * << >>` on integers, trapping on overflow (v1.4
/// decision 2). The operands are already unified to one Cranelift type. The
/// operation's type is the result slot's integer type when there is one (a
/// narrower slot range-checks the wider result), otherwise the operands'.
#[allow(clippy::too_many_arguments)]
fn emit_checked_int_op<M: Module>(
    op: MirBinOp,
    lhs: cranelift_codegen::ir::Value,
    rhs: cranelift_codegen::ir::Value,
    lhs_bits0: u32,
    op_unsigned: bool,
    dest_shape: Option<(u32, bool)>,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    let op_bits = builder.func.dfg.value_type(lhs).bits();
    let (chk_bits, chk_unsigned) = match dest_shape {
        Some((db, du)) if db <= op_bits => (db, du),
        _ => (op_bits, op_unsigned),
    };
    let code = match op {
        MirBinOp::Add => 0,
        MirBinOp::Sub => 1,
        MirBinOp::Mul => 2,
        MirBinOp::Shl => 4,
        _ => 5,
    };
    if matches!(op, MirBinOp::Shl | MirBinOp::Shr) {
        // The shifted value's own width bounds the amount; a constant shifted into a narrower
        // slot (`let k: i8 = (1 << 63) >> 60`) is an i64 operation judged by its value.
        let limit = lhs_bits0.min(op_bits);
        let bad = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rhs, i64::from(limit));
        emit_overflow_trap_if(bad, code, i64::from(limit), chk_unsigned, builder, translator, module)?;
        let v = if op == MirBinOp::Shl {
            builder.ins().ishl(lhs, rhs)
        } else if op_unsigned {
            builder.ins().ushr(lhs, rhs)
        } else {
            builder.ins().sshr(lhs, rhs)
        };
        return Ok(v);
    }
    if chk_bits == op_bits {
        let (v, of) = emit_overflow_op(op, op_unsigned, lhs, rhs, builder);
        // A slot of the same width but the other signedness (`let j: u64 = -(5) + 10`): the
        // operation computes in its operands' signedness and the result must fit the slot.
        let bad = if chk_unsigned == op_unsigned {
            of
        } else {
            let neg = builder.ins().icmp_imm(IntCC::SignedLessThan, v, 0);
            builder.ins().bor(of, neg)
        };
        emit_overflow_trap_if(bad, code, i64::from(chk_bits), chk_unsigned, builder, translator, module)?;
        return Ok(v);
    }
    // The result is held in a narrower slot: compute at the operands' width
    // (checked there too), then require the value to fit the slot type.
    let (v, of) = emit_overflow_op(op, op_unsigned, lhs, rhs, builder);
    let (lo, hi): (i64, i64) = if chk_unsigned {
        (0, ((1u64 << chk_bits) - 1) as i64)
    } else {
        (-(1i64 << (chk_bits - 1)), (1i64 << (chk_bits - 1)) - 1)
    };
    let below = builder.ins().icmp_imm(IntCC::SignedLessThan, v, lo);
    let above = builder.ins().icmp_imm(IntCC::SignedGreaterThan, v, hi);
    let out = builder.ins().bor(below, above);
    let bad = builder.ins().bor(out, of);
    emit_overflow_trap_if(bad, code, i64::from(chk_bits), chk_unsigned, builder, translator, module)?;
    Ok(v)
}

fn translate_binop(
    op: MirBinOp,
    lhs: cranelift_codegen::ir::Value,
    rhs: cranelift_codegen::ir::Value,
    is_float: bool,
    is_unsigned: bool,
    builder: &mut FunctionBuilder,
    checked: bool,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    if is_float {
        translate_binop_float(op, lhs, rhs, builder)
    } else {
        translate_binop_int(op, lhs, rhs, is_unsigned, builder, checked)
    }
}

fn translate_binop_int(
    op: MirBinOp,
    lhs: cranelift_codegen::ir::Value,
    rhs: cranelift_codegen::ir::Value,
    is_unsigned: bool,
    builder: &mut FunctionBuilder,
    checked: bool,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    let val = match op {
        MirBinOp::Add if checked => {
            let (result, overflow) = builder.ins().sadd_overflow(lhs, rhs);
            let trap_block = builder.create_block();
            let ok_block = builder.create_block();
            builder.ins().brif(overflow, trap_block, &[], ok_block, &[]);
            builder.switch_to_block(trap_block);
            builder.seal_block(trap_block);
            builder
                .ins()
                .trap(cranelift_codegen::ir::TrapCode::unwrap_user(2));
            builder.switch_to_block(ok_block);
            builder.seal_block(ok_block);
            result
        }
        MirBinOp::Sub if checked => {
            let (result, overflow) = builder.ins().ssub_overflow(lhs, rhs);
            let trap_block = builder.create_block();
            let ok_block = builder.create_block();
            builder.ins().brif(overflow, trap_block, &[], ok_block, &[]);
            builder.switch_to_block(trap_block);
            builder.seal_block(trap_block);
            builder
                .ins()
                .trap(cranelift_codegen::ir::TrapCode::unwrap_user(2));
            builder.switch_to_block(ok_block);
            builder.seal_block(ok_block);
            result
        }
        MirBinOp::Mul if checked => {
            let (result, overflow) = builder.ins().smul_overflow(lhs, rhs);
            let trap_block = builder.create_block();
            let ok_block = builder.create_block();
            builder.ins().brif(overflow, trap_block, &[], ok_block, &[]);
            builder.switch_to_block(trap_block);
            builder.seal_block(trap_block);
            builder
                .ins()
                .trap(cranelift_codegen::ir::TrapCode::unwrap_user(2));
            builder.switch_to_block(ok_block);
            builder.seal_block(ok_block);
            result
        }
        MirBinOp::Add => builder.ins().iadd(lhs, rhs),
        MirBinOp::Sub => builder.ins().isub(lhs, rhs),
        MirBinOp::Mul => builder.ins().imul(lhs, rhs),
        MirBinOp::Div => {
            if is_unsigned {
                builder.ins().udiv(lhs, rhs)
            } else {
                builder.ins().sdiv(lhs, rhs)
            }
        }
        MirBinOp::Mod => {
            if is_unsigned {
                builder.ins().urem(lhs, rhs)
            } else {
                builder.ins().srem(lhs, rhs)
            }
        }
        MirBinOp::Pow => {
            // Handled at call site via kryos_ipow runtime call.
            // Should never reach here - Pow is intercepted before dispatch.
            return Err(CodegenError::UnsupportedOperation(
                "Pow should be handled at call site".to_string(),
            ));
        }
        MirBinOp::Eq => {
            let cmp = builder.ins().icmp(IntCC::Equal, lhs, rhs);
            cmp
        }
        MirBinOp::Neq => builder.ins().icmp(IntCC::NotEqual, lhs, rhs),
        MirBinOp::Lt => {
            let cc = if is_unsigned {
                IntCC::UnsignedLessThan
            } else {
                IntCC::SignedLessThan
            };
            builder.ins().icmp(cc, lhs, rhs)
        }
        MirBinOp::Gt => {
            let cc = if is_unsigned {
                IntCC::UnsignedGreaterThan
            } else {
                IntCC::SignedGreaterThan
            };
            builder.ins().icmp(cc, lhs, rhs)
        }
        MirBinOp::LtEq => {
            let cc = if is_unsigned {
                IntCC::UnsignedLessThanOrEqual
            } else {
                IntCC::SignedLessThanOrEqual
            };
            builder.ins().icmp(cc, lhs, rhs)
        }
        MirBinOp::GtEq => {
            let cc = if is_unsigned {
                IntCC::UnsignedGreaterThanOrEqual
            } else {
                IntCC::SignedGreaterThanOrEqual
            };
            builder.ins().icmp(cc, lhs, rhs)
        }
        MirBinOp::And => builder.ins().band(lhs, rhs),
        MirBinOp::Or => builder.ins().bor(lhs, rhs),
        MirBinOp::BitAnd => builder.ins().band(lhs, rhs),
        MirBinOp::BitOr => builder.ins().bor(lhs, rhs),
        MirBinOp::BitXor => builder.ins().bxor(lhs, rhs),
        MirBinOp::Shl => builder.ins().ishl(lhs, rhs),
        // Unsigned right shift is LOGICAL (zero-fill); signed is arithmetic
        // (sign-extending). Using sshr on a u64 corrupts the top half.
        MirBinOp::Shr => {
            if is_unsigned {
                builder.ins().ushr(lhs, rhs)
            } else {
                builder.ins().sshr(lhs, rhs)
            }
        }
    };
    Ok(val)
}

fn translate_binop_float(
    op: MirBinOp,
    lhs: cranelift_codegen::ir::Value,
    rhs: cranelift_codegen::ir::Value,
    builder: &mut FunctionBuilder,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    let val = match op {
        MirBinOp::Add => builder.ins().fadd(lhs, rhs),
        MirBinOp::Sub => builder.ins().fsub(lhs, rhs),
        MirBinOp::Mul => builder.ins().fmul(lhs, rhs),
        MirBinOp::Div => builder.ins().fdiv(lhs, rhs),
        MirBinOp::Eq => builder.ins().fcmp(FloatCC::Equal, lhs, rhs),
        MirBinOp::Neq => builder.ins().fcmp(FloatCC::NotEqual, lhs, rhs),
        MirBinOp::Lt => builder.ins().fcmp(FloatCC::LessThan, lhs, rhs),
        MirBinOp::Gt => builder.ins().fcmp(FloatCC::GreaterThan, lhs, rhs),
        MirBinOp::LtEq => builder.ins().fcmp(FloatCC::LessThanOrEqual, lhs, rhs),
        MirBinOp::GtEq => builder.ins().fcmp(FloatCC::GreaterThanOrEqual, lhs, rhs),
        _ => {
            return Err(CodegenError::UnsupportedOperation(format!(
                "float binary op {:?}",
                op
            )));
        }
    };
    Ok(val)
}

// ---------------------------------------------------------------------------
// Unary operations
// ---------------------------------------------------------------------------

fn translate_unop(
    op: MirUnOp,
    val: cranelift_codegen::ir::Value,
    is_float: bool,
    val_ty: Type,
    builder: &mut FunctionBuilder,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    match op {
        MirUnOp::Neg => {
            if is_float {
                Ok(builder.ins().fneg(val))
            } else {
                Ok(builder.ins().ineg(val))
            }
        }
        MirUnOp::Not => {
            // Logical not: compare == 0.
            let zero = builder.ins().iconst(val_ty, 0);
            Ok(builder.ins().icmp(IntCC::Equal, val, zero))
        }
        MirUnOp::BitNot => Ok(builder.ins().bnot(val)),
    }
}

// ---------------------------------------------------------------------------
// Cast translation
// ---------------------------------------------------------------------------

fn translate_cast(
    val: cranelift_codegen::ir::Value,
    src_ty: Type,
    dest_ty: Type,
    src_unsigned: bool,
    dest_unsigned: bool,
    builder: &mut FunctionBuilder,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    if src_ty == dest_ty {
        return Ok(val);
    }

    // Float -> Float
    if is_float_type(src_ty) && is_float_type(dest_ty) {
        if src_ty == types::F32 && dest_ty == types::F64 {
            return Ok(builder.ins().fpromote(types::F64, val));
        } else if src_ty == types::F64 && dest_ty == types::F32 {
            return Ok(builder.ins().fdemote(types::F32, val));
        }
    }

    // Int -> Float. An unsigned source above i64::MAX must convert from
    // unsigned, else e.g. u64::MAX would read as -1.0.
    if !is_float_type(src_ty) && is_float_type(dest_ty) {
        return Ok(if src_unsigned {
            builder.ins().fcvt_from_uint(dest_ty, val)
        } else {
            builder.ins().fcvt_from_sint(dest_ty, val)
        });
    }

    // Float -> Int. An unsigned destination saturates into the UNSIGNED range
    // (0..=U::MAX), not the signed range - a signed saturating convert clamps
    // an in-range value like 1.5e19 to i64::MAX instead of reaching it.
    if is_float_type(src_ty) && !is_float_type(dest_ty) {
        let dest_bits = dest_ty.bits();
        if dest_bits >= 64 {
            return Ok(if dest_unsigned {
                builder.ins().fcvt_to_uint_sat(dest_ty, val)
            } else {
                builder.ins().fcvt_to_sint_sat(dest_ty, val)
            });
        }
        // Narrow destination (i8/i16/i32, u8/u16/u32): Cranelift's
        // fcvt_to_*_sat to a narrow type does NOT clamp to that type's range
        // (300.0 as i8 came out 44 = 300 & 0xFF, not the saturated 127).
        // Saturate to i64 first (NaN -> 0, +huge -> i64::MAX, -huge ->
        // i64::MIN), then clamp explicitly to the destination's range and
        // reduce. Matches the LLVM backend's @llvm.fptosi.sat.<width>.
        let wide = builder.ins().fcvt_to_sint_sat(types::I64, val);
        let (lo, hi) = if dest_unsigned {
            (0i64, ((1u64 << dest_bits) - 1) as i64)
        } else {
            let half = 1i64 << (dest_bits - 1);
            (-half, half - 1)
        };
        let lo_c = builder.ins().iconst(types::I64, lo);
        let hi_c = builder.ins().iconst(types::I64, hi);
        let ge_lo = builder.ins().icmp(IntCC::SignedGreaterThan, wide, lo_c);
        let clamped_lo = builder.ins().select(ge_lo, wide, lo_c);
        let le_hi = builder.ins().icmp(IntCC::SignedLessThan, clamped_lo, hi_c);
        let clamped = builder.ins().select(le_hi, clamped_lo, hi_c);
        return Ok(builder.ins().ireduce(dest_ty, clamped));
    }

    // Int -> Int (widening / narrowing). Widening an unsigned source
    // ZERO-extends; sign-extending would corrupt the magnitude.
    let src_bits = src_ty.bits();
    let dest_bits = dest_ty.bits();
    if src_bits < dest_bits {
        Ok(if src_unsigned {
            builder.ins().uextend(dest_ty, val)
        } else {
            builder.ins().sextend(dest_ty, val)
        })
    } else if src_bits > dest_bits {
        Ok(builder.ins().ireduce(dest_ty, val))
    } else {
        Ok(val)
    }
}

// ---------------------------------------------------------------------------
// Terminator translation
// ---------------------------------------------------------------------------

/// In `main`, report a pending uncaught exception (message to stderr +
/// nonzero exit) before returning. No-op in every other function - there
/// the pending exception keeps unwinding toward a try/catch.
fn emit_report_uncaught_if_main<M: Module>(
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<(), CodegenError> {
    if translator.mir_func.name == "main" {
        let f = ensure_func_ref_with_args(
            "kryos_exception_report_uncaught_if_pending",
            builder,
            translator,
            module,
            0,
        )?;
        builder.ins().call(f, &[]);
    }
    Ok(())
}

fn translate_terminator<M: Module>(
    term: &Terminator,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<(), CodegenError> {
    match term {
        Terminator::Return(None) => {
            if builder.func.signature.returns.is_empty() {
                emit_report_uncaught_if_main(builder, translator, module)?;
                emit_trace_exit(builder, translator, module)?;
                builder.ins().return_(&[]);
            } else {
                // Unreachable code path in a non-void function (e.g., dead
                // block after an explicit return).  Emit a trap instead of
                // a bare return so the verifier doesn't reject the
                // signature mismatch.
                builder
                    .ins()
                    .trap(cranelift_codegen::ir::TrapCode::user(1).unwrap());
            }
        }
        Terminator::Return(Some(operand)) => {
            let val = translate_operand(operand, builder, translator, module)?;
            // Coerce the value to match the function's declared return type.
            // The codegen uses i64 for most values, but the signature may
            // declare a narrower type (i32, i16, i8) or a wider one.
            let ret_val = if let Some(ret_abi) = builder.func.signature.returns.first() {
                let ret_ty = ret_abi.value_type;
                let val_ty = builder.func.dfg.value_type(val);
                if val_ty == ret_ty {
                    val
                } else if val_ty.bits() > ret_ty.bits() && ret_ty.is_int() {
                    builder.ins().ireduce(ret_ty, val)
                } else if val_ty.bits() < ret_ty.bits() && val_ty.is_int() && ret_ty.is_int() {
                    builder.ins().sextend(ret_ty, val)
                } else if is_float_type(ret_ty) && !is_float_type(val_ty) {
                    // Int -> float: reinterpret bits (float stored as i64 at C ABI level).
                    builder.ins().bitcast(ret_ty, MemFlags::new(), val)
                } else if !is_float_type(ret_ty) && is_float_type(val_ty) {
                    // Float -> int: pack float bits into int.
                    builder.ins().bitcast(ret_ty, MemFlags::new(), val)
                } else {
                    val
                }
            } else {
                val
            };
            emit_report_uncaught_if_main(builder, translator, module)?;
            emit_trace_exit(builder, translator, module)?;
            builder.ins().return_(&[ret_val]);
        }
        Terminator::Goto(target) => {
            let cl_block = translator.blocks[&target.0];
            builder.ins().jump(cl_block, &[]);
        }
        Terminator::Branch {
            cond,
            then_block,
            else_block,
        } => {
            let cond_val = translate_operand(cond, builder, translator, module)?;
            let then_cl = translator.blocks[&then_block.0];
            let else_cl = translator.blocks[&else_block.0];
            builder.ins().brif(cond_val, then_cl, &[], else_cl, &[]);
        }
        Terminator::Switch {
            value,
            targets,
            default,
        } => {
            let val = translate_operand(value, builder, translator, module)?;
            let default_cl = translator.blocks[&default.0];
            // Size the case constants to match the subject value's type, otherwise
            // we get verifier errors like `arg 1 has type i64, expected i32` when
            // matching on i32/i16/i8/bool subjects.
            let case_ty = builder.func.dfg.value_type(val);

            // Emit a chain of brif instructions for each target.
            // For a small number of targets this is fine; a br_table would
            // be better for large switches but requires contiguous values.
            if targets.is_empty() {
                builder.ins().jump(default_cl, &[]);
            } else {
                for (i, (case_val, block_id)) in targets.iter().enumerate() {
                    let target_cl = translator.blocks[&block_id.0];
                    let case_const = if case_ty.is_int() {
                        builder.ins().iconst(case_ty, *case_val)
                    } else {
                        // Fallback: non-integer subject -- preserve old behavior to
                        // surface a clear verifier error rather than panic here.
                        builder.ins().iconst(types::I64, *case_val)
                    };
                    let cmp = builder.ins().icmp(IntCC::Equal, val, case_const);

                    if i + 1 == targets.len() {
                        // Last case: branch to target or default.
                        builder.ins().brif(cmp, target_cl, &[], default_cl, &[]);
                    } else {
                        // More cases follow: branch to target or fall through
                        // to next comparison.
                        let next_block = builder.create_block();
                        builder.ins().brif(cmp, target_cl, &[], next_block, &[]);
                        builder.seal_block(next_block);
                        builder.switch_to_block(next_block);
                    }
                }
            }
        }
        Terminator::Unreachable => {
            builder
                .ins()
                .trap(cranelift_codegen::ir::TrapCode::user(1).unwrap());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Function reference helpers
// ---------------------------------------------------------------------------

/// Ensure a Cranelift FuncRef exists for a named function, declaring it if
/// necessary (for external calls not in the original module).
fn ensure_func_ref<M: Module>(
    name: &str,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::FuncRef, CodegenError> {
    ensure_func_ref_with_args(name, builder, translator, module, 1)
}

/// Like `ensure_func_ref`, but accepts the expected number of arguments so
/// that unknown (external) functions get a signature with the right arity.
fn ensure_func_ref_with_args<M: Module>(
    name: &str,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
    arg_count: usize,
) -> Result<cranelift_codegen::ir::FuncRef, CodegenError> {
    if let Some(func_ref) = translator.func_refs.get(name) {
        return Ok(*func_ref);
    }

    // Look up or declare the function in the module.
    let func_id = if let Some(id) = translator.func_ids.get(name) {
        *id
    } else {
        // Unknown function - declare it as an import with a generic signature.
        // We use I64 for all parameters and a single I64 return, which works
        // for runtime builtins like `range`, `len`, `print`, etc.
        let mut sig = Signature::new(module.isa().default_call_conv());
        for _ in 0..arg_count {
            sig.params.push(AbiParam::new(types::I64));
        }
        sig.returns.push(AbiParam::new(types::I64));
        module.declare_function(name, Linkage::Import, &sig)?
    };

    let func_ref = module.declare_func_in_func(func_id, builder.func);
    translator.func_refs.insert(name.to_string(), func_ref);
    Ok(func_ref)
}

/// Ensure a FuncRef for a runtime function that takes `arg_count` i64
/// arguments and returns nothing (declared void, matching the runtime's
/// `extern "C" fn(..)`; `ensure_func_ref_with_args` would declare an i64
/// return and clash with the void declaration of the same symbol).
fn ensure_void_func_ref<M: Module>(
    name: &str,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
    arg_count: usize,
) -> Result<cranelift_codegen::ir::FuncRef, CodegenError> {
    if let Some(func_ref) = translator.func_refs.get(name) {
        return Ok(*func_ref);
    }
    let func_id = if let Some(id) = translator.func_ids.get(name) {
        *id
    } else {
        let mut sig = Signature::new(module.isa().default_call_conv());
        for _ in 0..arg_count {
            sig.params.push(AbiParam::new(types::I64));
        }
        module.declare_function(name, Linkage::Import, &sig)?
    };
    let func_ref = module.declare_func_in_func(func_id, builder.func);
    translator.func_refs.insert(name.to_string(), func_ref);
    Ok(func_ref)
}

/// Ensure a FuncRef for an f64→f64 function (math builtins like sin, cos, log).
fn ensure_func_ref_f64_f64<M: Module>(
    name: &str,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::FuncRef, CodegenError> {
    if let Some(func_ref) = translator.func_refs.get(name) {
        return Ok(*func_ref);
    }

    let func_id = if let Some(id) = translator.func_ids.get(name) {
        *id
    } else {
        let mut sig = Signature::new(module.isa().default_call_conv());
        sig.params.push(AbiParam::new(types::F64));
        sig.returns.push(AbiParam::new(types::F64));
        module.declare_function(name, Linkage::Import, &sig)?
    };

    let func_ref = module.declare_func_in_func(func_id, builder.func);
    translator.func_refs.insert(name.to_string(), func_ref);
    Ok(func_ref)
}

/// Ensure a FuncRef for an f64→i64 function (e.g. kryos_json_number).
///
/// The default `ensure_func_ref_with_args` declares all-i64 signatures, which
/// would cause Cranelift to pass arguments in integer registers / on the
/// integer side of the calling convention. For C FFI functions whose first
/// argument is `f64` on the Rust side (and which would be passed in xmm0 on
/// SysV), we MUST declare the signature accurately so the Kryos value gets
/// bitcast into the right register class. Without this, an f64 operand ends
/// up in rdi instead of xmm0 and the callee reads garbage.
fn ensure_func_ref_f64_i64<M: Module>(
    name: &str,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::FuncRef, CodegenError> {
    if let Some(func_ref) = translator.func_refs.get(name) {
        return Ok(*func_ref);
    }
    let func_id = if let Some(id) = translator.func_ids.get(name) {
        *id
    } else {
        let mut sig = Signature::new(module.isa().default_call_conv());
        sig.params.push(AbiParam::new(types::F64));
        sig.returns.push(AbiParam::new(types::I64));
        module.declare_function(name, Linkage::Import, &sig)?
    };
    let func_ref = module.declare_func_in_func(func_id, builder.func);
    translator.func_refs.insert(name.to_string(), func_ref);
    Ok(func_ref)
}

/// Ensure a FuncRef for an i64→f64 function (e.g. kryos_json_to_float).
fn ensure_func_ref_i64_f64<M: Module>(
    name: &str,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::FuncRef, CodegenError> {
    if let Some(func_ref) = translator.func_refs.get(name) {
        return Ok(*func_ref);
    }
    let func_id = if let Some(id) = translator.func_ids.get(name) {
        *id
    } else {
        let mut sig = Signature::new(module.isa().default_call_conv());
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::F64));
        module.declare_function(name, Linkage::Import, &sig)?
    };
    let func_ref = module.declare_func_in_func(func_id, builder.func);
    translator.func_refs.insert(name.to_string(), func_ref);
    Ok(func_ref)
}

/// Ensure a FuncRef for an f64,f64→f64 function (pow, min_f, max_f).
fn ensure_func_ref_f64_f64_f64<M: Module>(
    name: &str,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::FuncRef, CodegenError> {
    if let Some(func_ref) = translator.func_refs.get(name) {
        return Ok(*func_ref);
    }

    let func_id = if let Some(id) = translator.func_ids.get(name) {
        *id
    } else {
        let mut sig = Signature::new(module.isa().default_call_conv());
        sig.params.push(AbiParam::new(types::F64));
        sig.params.push(AbiParam::new(types::F64));
        sig.returns.push(AbiParam::new(types::F64));
        module.declare_function(name, Linkage::Import, &sig)?
    };

    let func_ref = module.declare_func_in_func(func_id, builder.func);
    translator.func_refs.insert(name.to_string(), func_ref);
    Ok(func_ref)
}

/// Ensure a FuncRef for a void-return function with the given number of I64 params.
/// Used for trace runtime functions that return nothing.
fn ensure_func_ref_void<M: Module>(
    name: &str,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
    arg_count: usize,
) -> Result<cranelift_codegen::ir::FuncRef, CodegenError> {
    if let Some(func_ref) = translator.func_refs.get(name) {
        return Ok(*func_ref);
    }

    let func_id = if let Some(id) = translator.func_ids.get(name) {
        *id
    } else {
        let mut sig = Signature::new(module.isa().default_call_conv());
        for _ in 0..arg_count {
            sig.params.push(AbiParam::new(types::I64));
        }
        // No return value.
        module.declare_function(name, Linkage::Import, &sig)?
    };

    let func_ref = module.declare_func_in_func(func_id, builder.func);
    translator.func_refs.insert(name.to_string(), func_ref);
    Ok(func_ref)
}

/// Emit a `kryos_trace_enter(name_ptr, name_len, file_ptr, file_len, line)` call.
///
/// Creates data sections for the function name and file name strings, then
/// emits the call instruction. The `string_counter` is used to generate
/// unique data section names.
fn emit_trace_enter<M: Module>(
    mir_func: &MirFunction,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<(), CodegenError> {
    let func_name = &mir_func.name;
    // Create a data section for the function name.
    let name_data_name = format!(".trace_name.{}", translator.string_counter);
    *translator.string_counter += 1;

    let name_bytes = func_name.as_bytes();
    let name_len = name_bytes.len();

    let name_data_id = module
        .declare_data(&name_data_name, Linkage::Local, false, false)
        .map_err(CodegenError::Module)?;
    let mut name_desc = DataDescription::new();
    let mut name_buf = name_bytes.to_vec();
    name_buf.push(0); // null terminator for safety
    name_desc.define(name_buf.into_boxed_slice());
    module
        .define_data(name_data_id, &name_desc)
        .map_err(CodegenError::Module)?;

    let name_gv = module.declare_data_in_func(name_data_id, builder.func);
    let name_ptr = builder.ins().global_value(types::I64, name_gv);
    let name_len_val = builder.ins().iconst(types::I64, name_len as i64);

    // Use source_file from MIR if present - the driver populates this from
    // the AST span before codegen runs.
    let file_str: &str = mir_func.source_file.as_deref().unwrap_or("<unknown>");
    let file_data_name = format!(".trace_file.{}", translator.string_counter);
    *translator.string_counter += 1;

    let file_bytes = file_str.as_bytes();
    let file_len = file_bytes.len();

    let file_data_id = module
        .declare_data(&file_data_name, Linkage::Local, false, false)
        .map_err(CodegenError::Module)?;
    let mut file_desc = DataDescription::new();
    let mut file_buf = file_bytes.to_vec();
    file_buf.push(0);
    file_desc.define(file_buf.into_boxed_slice());
    module
        .define_data(file_data_id, &file_desc)
        .map_err(CodegenError::Module)?;

    let file_gv = module.declare_data_in_func(file_data_id, builder.func);
    let file_ptr = builder.ins().global_value(types::I64, file_gv);
    let file_len_val = builder.ins().iconst(types::I64, file_len as i64);

    // Line number comes from the MIR function (driver populates from AST span).
    let line_val = builder
        .ins()
        .iconst(types::I64, mir_func.source_line as i64);

    // Call kryos_trace_enter(name_ptr, name_len, file_ptr, file_len, line).
    let trace_enter_ref =
        ensure_func_ref_void("kryos_trace_enter", builder, translator, module, 5)?;
    builder.ins().call(
        trace_enter_ref,
        &[name_ptr, name_len_val, file_ptr, file_len_val, line_val],
    );

    Ok(())
}

/// Emit a `kryos_trace_exit()` call before a return instruction.
fn emit_trace_exit<M: Module>(
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<(), CodegenError> {
    let trace_exit_ref = ensure_func_ref_void("kryos_trace_exit", builder, translator, module, 0)?;
    builder.ins().call(trace_exit_ref, &[]);
    Ok(())
}

/// Like `ensure_func_ref_with_args`, but uses F64 for all params and returns.
/// Used for float math runtime functions (kryos_fpow, kryos_fmod).
fn ensure_func_ref_f64<M: Module>(
    name: &str,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
    arg_count: usize,
) -> Result<cranelift_codegen::ir::FuncRef, CodegenError> {
    if let Some(func_ref) = translator.func_refs.get(name) {
        return Ok(*func_ref);
    }

    let func_id = if let Some(id) = translator.func_ids.get(name) {
        *id
    } else {
        let mut sig = Signature::new(module.isa().default_call_conv());
        for _ in 0..arg_count {
            sig.params.push(AbiParam::new(types::F64));
        }
        sig.returns.push(AbiParam::new(types::F64));
        module.declare_function(name, Linkage::Import, &sig)?
    };

    let func_ref = module.declare_func_in_func(func_id, builder.func);
    translator.func_refs.insert(name.to_string(), func_ref);
    Ok(func_ref)
}

// ---------------------------------------------------------------------------
// Deep copy for @copy structs
// ---------------------------------------------------------------------------

/// Emit a deep clone of an Array<Str> value: shallow-clone the header + data
/// buffer via kryos_array_clone, then iterate the cloned buffer and replace
/// each element pointer with an independent kryos_string_clone of itself.
///
/// Why only Array<Str> and not the general Array<T> case: this helper is
/// non-recursive by design. The general case (Array<@copy Struct>) would
/// need to call emit_deep_copy_struct on each element, which recurses
/// through self-referential types like MirType{element_type:[MirType]}
/// and overflows stage-0's stack at compile time. Array<Str> is bounded
/// (kryos_string_clone is a runtime function, no compile-time recursion)
/// so it's safe.
///
/// Use this where the prior code called kryos_array_clone directly on a
/// @copy struct field of type [Str], to avoid the double-free that
/// happens when both the source and the clone end up sole-owners of
/// the same string pointers and both iterate-and-free on drop.
///
/// Emit a call to kryos_array_clone_deep(src, elem_clone_fn). The runtime
/// function does the shallow array clone + per-element deep clone loop
/// inside itself. This emits ONE call instead of a multi-block inline
/// loop, dramatically reducing the IR/asm size at every dispatch site
/// (relevant because stage-1 has hundreds of @copy struct construction
/// sites that fire these helpers).
///
/// `elem_clone_fn_name` is the name of the per-element clone function
/// (must already be in func_ids): "kryos_string_clone" for Array<Str>,
/// "__kryos_clone_<N>" for Array<Struct(N)>, etc.
#[allow(dead_code)] // documented helper, currently superseded by the runtime-ABI clone path
fn emit_array_clone_deep_call<M: Module>(
    src_arr: cranelift_codegen::ir::Value,
    elem_clone_fn_name: &str,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    // Materialize the address of the elem clone function as an i64.
    let elem_fn_id = *translator
        .func_ids
        .get(elem_clone_fn_name)
        .ok_or_else(|| CodegenError::UnsupportedOperation(format!(
            "emit_array_clone_deep_call: {} not in func_ids",
            elem_clone_fn_name
        )))?;
    let elem_fn_ref = module.declare_func_in_func(elem_fn_id, builder.func);
    let elem_fn_addr = builder.ins().func_addr(types::I64, elem_fn_ref);

    // Call kryos_array_clone_deep(src_arr, elem_fn_addr).
    let clone_deep_id = *translator
        .func_ids
        .get("kryos_array_clone_deep")
        .ok_or_else(|| CodegenError::UnsupportedOperation(
            "kryos_array_clone_deep not pre-declared".to_string()
        ))?;
    let clone_deep_ref = module.declare_func_in_func(clone_deep_id, builder.func);
    let call = builder.ins().call(clone_deep_ref, &[src_arr, elem_fn_addr]);
    Ok(builder.inst_results(call)[0])
}

#[allow(dead_code)] // documented helper, currently superseded by the runtime-ABI clone path
fn emit_array_str_deep_clone<M: Module>(
    src_arr: cranelift_codegen::ir::Value,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    let clone_ref =
        ensure_func_ref_with_args("kryos_array_clone", builder, translator, module, 1)?;
    let c = builder.ins().call(clone_ref, &[src_arr]);
    let cloned = builder.inst_results(c)[0];

    // Guard: skip the loop when cloned is null.
    let zero_ptr = builder.ins().iconst(types::I64, 0);
    let is_nonnull = builder.ins().icmp(
        cranelift_codegen::ir::condcodes::IntCC::NotEqual,
        cloned,
        zero_ptr,
    );
    let body_block = builder.create_block();
    let after_block = builder.create_block();
    builder
        .ins()
        .brif(is_nonnull, body_block, &[], after_block, &[]);
    builder.seal_block(body_block);
    builder.switch_to_block(body_block);

    // KryosArray { len:i64@0, cap:i64@8, elem_size:i64@16, ref_count:i64@24, data:ptr@32 }
    let len = builder.ins().load(types::I64, MemFlags::new(), cloned, 0);
    let data = builder.ins().load(types::I64, MemFlags::new(), cloned, 32);

    let loop_header = builder.create_block();
    builder.append_block_param(loop_header, types::I64);
    let loop_body = builder.create_block();
    let exit_block = builder.create_block();

    let zero = builder.ins().iconst(types::I64, 0);
    builder.ins().jump(loop_header, &[zero]);

    builder.switch_to_block(loop_header);
    let i = builder.block_params(loop_header)[0];
    let done = builder.ins().icmp(
        cranelift_codegen::ir::condcodes::IntCC::SignedGreaterThanOrEqual,
        i,
        len,
    );
    builder.ins().brif(done, exit_block, &[], loop_body, &[]);
    builder.seal_block(loop_body);

    builder.switch_to_block(loop_body);
    let byte_off = builder.ins().imul_imm(i, 8);
    let elem_addr = builder.ins().iadd(data, byte_off);
    let elem = builder
        .ins()
        .load(types::I64, MemFlags::new(), elem_addr, 0);

    // Each element is a *KryosString. Clone it.
    let str_clone_ref =
        ensure_func_ref_with_args("kryos_string_clone", builder, translator, module, 1)?;
    let cc = builder.ins().call(str_clone_ref, &[elem]);
    let cloned_str = builder.inst_results(cc)[0];
    builder
        .ins()
        .store(MemFlags::new(), cloned_str, elem_addr, 0);

    let i_next = builder.ins().iadd_imm(i, 1);
    builder.ins().jump(loop_header, &[i_next]);

    builder.seal_block(loop_header);
    builder.seal_block(exit_block);
    builder.switch_to_block(exit_block);
    builder.ins().jump(after_block, &[]);

    builder.seal_block(after_block);
    builder.switch_to_block(after_block);

    Ok(cloned)
}

/// Emit a deep clone of an Array<Struct(N)> value where N is a @copy struct
/// with heap fields: shallow-clone the header + data via kryos_array_clone,
/// then iterate the cloned buffer and replace each element pointer with an
/// independent __kryos_clone_<N>(elem) result. Recursion is at the call
/// boundary at runtime, not at compile time - avoids the b428325 cycle.
///
/// Currently superseded by emit_array_clone_deep_call (runtime ABI variant)
/// for active dispatch paths. Kept as historical reference for the codegen-
/// emitted-loop variant; may be revived if a non-runtime-ABI deep clone is
/// needed for a backend without kryos_array_clone_deep.
#[allow(dead_code)]
fn emit_array_struct_deep_clone<M: Module>(
    src_arr: cranelift_codegen::ir::Value,
    struct_name: &str,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    let clone_ref =
        ensure_func_ref_with_args("kryos_array_clone", builder, translator, module, 1)?;
    let c = builder.ins().call(clone_ref, &[src_arr]);
    let cloned = builder.inst_results(c)[0];

    let clone_name = format!("__kryos_clone_{struct_name}");
    let _ = &clone_name;

    let zero_ptr = builder.ins().iconst(types::I64, 0);
    let is_nonnull = builder.ins().icmp(
        cranelift_codegen::ir::condcodes::IntCC::NotEqual,
        cloned,
        zero_ptr,
    );
    let body_block = builder.create_block();
    let after_block = builder.create_block();
    builder
        .ins()
        .brif(is_nonnull, body_block, &[], after_block, &[]);
    builder.seal_block(body_block);
    builder.switch_to_block(body_block);

    let len = builder.ins().load(types::I64, MemFlags::new(), cloned, 0);
    let data = builder.ins().load(types::I64, MemFlags::new(), cloned, 32);

    let loop_header = builder.create_block();
    builder.append_block_param(loop_header, types::I64);
    let loop_body = builder.create_block();
    let exit_block = builder.create_block();

    let zero = builder.ins().iconst(types::I64, 0);
    builder.ins().jump(loop_header, &[zero]);

    builder.switch_to_block(loop_header);
    let i = builder.block_params(loop_header)[0];
    let done = builder.ins().icmp(
        cranelift_codegen::ir::condcodes::IntCC::SignedGreaterThanOrEqual,
        i,
        len,
    );
    builder.ins().brif(done, exit_block, &[], loop_body, &[]);
    builder.seal_block(loop_body);

    builder.switch_to_block(loop_body);
    let byte_off = builder.ins().imul_imm(i, 8);
    let elem_addr = builder.ins().iadd(data, byte_off);
    let elem = builder
        .ins()
        .load(types::I64, MemFlags::new(), elem_addr, 0);

    let elem_clone_ref =
        ensure_func_ref_with_args(&clone_name, builder, translator, module, 1)?;
    let cc = builder.ins().call(elem_clone_ref, &[elem]);
    let cloned_elem = builder.inst_results(cc)[0];
    builder
        .ins()
        .store(MemFlags::new(), cloned_elem, elem_addr, 0);

    let i_next = builder.ins().iadd_imm(i, 1);
    builder.ins().jump(loop_header, &[i_next]);

    builder.seal_block(loop_header);
    builder.seal_block(exit_block);
    builder.switch_to_block(exit_block);
    builder.ins().jump(after_block, &[]);

    builder.seal_block(after_block);
    builder.switch_to_block(after_block);

    Ok(cloned)
}

/// Emit a deep copy of a @copy struct: malloc a new struct, clone all
/// heap-allocated fields (arrays, strings, nested @copy structs).
fn emit_deep_copy_struct<M: Module>(
    src_ptr: cranelift_codegen::ir::Value,
    struct_def: &[(String, MirType)],
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    let layout = compute_struct_layout(struct_def)?;
    // Use calloc so unset/uninitialized fields are null, not garbage.
    // kryos_array_clone(null) and kryos_string_clone(null) are both safe;
    // garbage pointers passed to them cause STATUS_HEAP_CORRUPTION.
    let one_val = builder.ins().iconst(types::I64, 1);
    let size_val = builder.ins().iconst(types::I64, layout.total_size as i64);
    let calloc_ref = ensure_func_ref_with_args("kryos_calloc", builder, translator, module, 2)?;
    let alloc_call = builder.ins().call(calloc_ref, &[one_val, size_val]);
    let new_ptr = builder.inst_results(alloc_call)[0];

    for (field_name, offset, cl_ty) in &layout.field_offsets {
        let field_val = builder
            .ins()
            .load(*cl_ty, MemFlags::new(), src_ptr, *offset as i32);
        let field_mir_ty = struct_def
            .iter()
            .find(|(n, _)| n == field_name)
            .map(|(_, t)| t);
        let stored_val = match field_mir_ty {
            Some(MirType::Array(_inner_ty, _)) => {
                // SHARE all arrays (incl Array<Str>) via retain. Pass-by-value
                // copy of a @copy struct is the O(N^2) amplifier on bootstrap-
                // sized input: the self-host threads growing @copy structs
                // (CodegenCtx, MirModule, Expr/Stmt subtrees) through recursive
                // walks, and per-element [str] deep-clone on every pass blew the
                // heap to 9GB+. A fresh struct is still allocated (no aliasing
                // cycle); only the heap field payloads are shared. Consistent
                // with the runtime's share-on-clone / leak-on-free model and the
                // H8/H21 struct-array/nested-struct sharing already in effect.
                let retain_ref = ensure_func_ref_with_args(
                    "kryos_array_retain",
                    builder,
                    translator,
                    module,
                    1,
                )?;
                let call = builder.ins().call(retain_ref, &[field_val]);
                builder.inst_results(call)[0]
            }
            Some(MirType::Str) => {
                // SHARE the string pointer (immutable + leak-on-free => safe).
                field_val
            }
            Some(MirType::Map { .. }) => {
                // Deep-clone maps via kryos_map_clone.
                let clone_ref =
                    ensure_func_ref_with_args("kryos_map_clone", builder, translator, module, 1)?;
                let call = builder.ins().call(clone_ref, &[field_val]);
                builder.inst_results(call)[0]
            }
            Some(MirType::Struct(_inner_name)) => {
                // H21 (shift step 31): share nested @copy struct fields.
                // Matches the H8/H19/H20 share-semantics pattern that
                // gave us mean 11.83/16 with 3-stable-failures from 6.
                // Skips the recursive calloc-and-copy that was the last
                // big allocation source per @copy struct construction.
                field_val
            }
            Some(MirType::Function { .. }) | Some(MirType::Shared(_)) => {
                // ARC-managed: retain to share ownership with the copy.
                let retain_ref =
                    ensure_func_ref_with_args("kryos_arc_retain", builder, translator, module, 1)?;
                builder.ins().call(retain_ref, &[field_val]);
                field_val
            }
            _ => field_val,
        };
        builder
            .ins()
            .store(MemFlags::new(), stored_val, new_ptr, *offset as i32);
    }

    Ok(new_ptr)
}

// ---------------------------------------------------------------------------
// Exception cleanup: drop live locals on early-return
// ---------------------------------------------------------------------------

/// Emit a drop (free) for a single Cranelift value of the given MIR type.
/// The caller is responsible for null-checking the value before calling this.
#[allow(clippy::collapsible_match)]
fn emit_drop_for_value<M: Module>(
    val: cranelift_codegen::ir::Value,
    ty: &MirType,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<(), CodegenError> {
    match ty {
        MirType::Str => {
            let free_ref =
                ensure_func_ref_with_args("kryos_string_free", builder, translator, module, 1)?;
            builder.ins().call(free_ref, &[val]);
        }
        MirType::Function { .. } | MirType::Shared(_) | MirType::DynTrait(_) => {
            let release_ref =
                ensure_func_ref_with_args("kryos_arc_release", builder, translator, module, 1)?;
            builder.ins().call(release_ref, &[val]);
        }
        MirType::Map { key, value } => {
            // Maps use their own allocator. `kryos_map_free` alone is type-
            // erased: it frees the entries buffer + header but has no idea
            // an occupied entry's key/value i64 is actually a heap pointer
            // (e.g. the string `kryos_map_insert_str` deep-copies per key)
            // -- that content leaked unconditionally. Route through the
            // type-aware free whenever key or value is heap-typed;
            // scalar-only maps keep calling the plain free (identical
            // codegen to before).
            let kind_of = |t: &MirType| -> i64 {
                match t {
                    MirType::Str => 1,
                    MirType::Array(_, _) => 2,
                    MirType::Map { .. } => 3,
                    // A dup of an array of STRUCTS is a header clone that
                    // shares the element boxes, so the copy must add an
                    // owner or the source's element-free releases boxes the
                    // copy still points at.
                    MirType::Struct(_) => 4,
                    MirType::Function { .. } | MirType::Shared(_) => 5,
                    _ => 0,
                }
            };
            let key_kind = kind_of(key.as_ref());
            let value_kind = kind_of(value.as_ref());
            // When the value is itself an Array, the array's OWN element
            // kind is needed so the runtime frees heap-typed elements (e.g.
            // `map<K, [str]>`) instead of only the array's flat buffer +
            // header -- see `kryos_map_free_typed`'s doc comment (kryos-rt).
            // A map-valued map: the inner map's key/value kinds, packed, and
            // its own value's element kind above them, 8 bits per level (see
            // `free_entry_slot` in kryos-rt) -- with one level only, every map
            // below the second was freed untyped and leaked its keys.
            fn elem_kind_of(t: &MirType, kind_of: &dyn Fn(&MirType) -> i64, depth: u32) -> i64 {
                match t {
                    MirType::Array(elem, _) => kind_of(elem.as_ref()),
                    MirType::Map { key: ik, value: iv } if depth < 6 => {
                        (elem_kind_of(iv.as_ref(), kind_of, depth + 1) << 8)
                            | (kind_of(ik.as_ref()) << 4)
                            | kind_of(iv.as_ref())
                    }
                    _ => 0,
                }
            }
            let value_elem_kind = elem_kind_of(value.as_ref(), &kind_of, 0);
            // Struct/enum values are released through their type's drop
            // helper (the same one an array element gets); the type-erased
            // runtime free left every one behind.
            let value_drop_fn: Option<String> = match value.as_ref() {
                MirType::Struct(n) | MirType::Enum(n)
                    if (translator.struct_defs.contains_key(n) || translator.enum_defs.contains_key(n))
                        && !translator.copy_structs.contains(n) =>
                {
                    let d = format!("__kryos_drop_{n}");
                    Some(if translator.func_ids.contains_key(&d) { d } else { "kryos_free".to_string() })
                }
                _ => None,
            };
            // Tuple values are tuple handles: release each one's str/array/map
            // elements and the tuple itself.
            let tuple_value_kinds = match value.as_ref() {
                MirType::Tuple(tes) if tes.len() <= 16 && tes.iter().any(|t| kind_of(t) != 0 && kind_of(t) != 4) => {
                    Some(tes.iter().enumerate().fold(0i64, |acc, (k, t)| {
                        let kd = kind_of(t);
                        acc | (if kd == 4 { 0 } else { kd } << (k * 4))
                    }))
                }
                _ => None,
            };
            // A tuple value the flat kinds cannot describe: its typed helper.
            let value_drop_fn = value_drop_fn.or_else(|| {
                let name = kryos_mir::ir::mapval_tuple_drop_name(value);
                ((map_tuple_value_needs_typed_drop(value) || kryos_mir::ir::map_value_map_needs_typed_drop(value))
                    && translator.func_ids.contains_key(&name))
                .then_some(name)
            });
            if let Some(kinds) = tuple_value_kinds.filter(|_| value_drop_fn.is_none()) {
                let free_ref =
                    ensure_func_ref_with_args("kryos_map_free_tuple_values", builder, translator, module, 4)?;
                let key_kind_val = builder.ins().iconst(types::I64, key_kind);
                let kinds_val = builder.ins().iconst(types::I64, kinds);
                let boxed_val = builder.ins().iconst(types::I64, 0);
                builder.ins().call(free_ref, &[val, key_kind_val, kinds_val, boxed_val]);
            } else if let Some(drop_fn) = value_drop_fn {
                let free_ref =
                    ensure_func_ref_with_args("kryos_map_free_with", builder, translator, module, 3)?;
                let drop_ref = ensure_func_ref_with_args(&drop_fn, builder, translator, module, 1)?;
                let drop_addr = builder.ins().func_addr(types::I64, drop_ref);
                let key_kind_val = builder.ins().iconst(types::I64, key_kind);
                builder.ins().call(free_ref, &[val, key_kind_val, drop_addr]);
            } else if key_kind == 0 && value_kind == 0 {
                let free_ref = ensure_func_ref_with_args(
                    "kryos_map_free",
                    builder,
                    translator,
                    module,
                    1,
                )?;
                builder.ins().call(free_ref, &[val]);
            } else {
                let free_ref = ensure_func_ref_with_args(
                    "kryos_map_free_typed",
                    builder,
                    translator,
                    module,
                    4,
                )?;
                let key_kind_val = builder.ins().iconst(types::I64, key_kind);
                let value_kind_val = builder.ins().iconst(types::I64, value_kind);
                let value_elem_kind_val = builder.ins().iconst(types::I64, value_elem_kind);
                builder.ins().call(
                    free_ref,
                    &[val, key_kind_val, value_kind_val, value_elem_kind_val],
                );
            }
        }
        MirType::Struct(ref name) => {
            // Guard: a struct local can legitimately hold null - a callee that
            // throws returns a scalar default 0 before the exception check
            // routes to catch, so the binding's drop at scope exit sees a null
            // pointer (same guard the Array arm has had all along). Loading
            // fields from it was a segfault-after-main (shift step 226 repro:
            // `let s = make_holder(..)` across a module boundary inside try).
            let zero_ptr = builder.ins().iconst(types::I64, 0);
            let is_nonnull = builder.ins().icmp(
                cranelift_codegen::ir::condcodes::IntCC::NotEqual,
                val,
                zero_ptr,
            );
            let drop_block = builder.create_block();
            let after_block = builder.create_block();
            builder.ins().brif(is_nonnull, drop_block, &[], after_block, &[]);
            builder.seal_block(drop_block);
            builder.switch_to_block(drop_block);

            // Owner-count check, the same one `__kryos_drop_<T>` makes. This
            // inline path (local / param / nested-field drops) used to free
            // fields unconditionally, so a `kryos_struct_retain` anywhere was
            // invisible to it: an owner taken for `return self` or a container
            // slot still had its fields freed by the first drop (LEDGER item
            // 3, 10th investigation). One drop path, one owner model.
            let release_ref =
                ensure_func_ref_with_args("kryos_struct_release_shared", builder, translator, module, 1)?;
            let rel = builder.ins().call(release_ref, &[val]);
            let still_shared = builder.inst_results(rel)[0];
            let owned_block = builder.create_block();
            builder.ins().brif(still_shared, after_block, &[], owned_block, &[]);
            builder.seal_block(owned_block);
            builder.switch_to_block(owned_block);

            // Recursively free heap-allocated fields, then free the struct.
            if let Some(struct_def) = translator.struct_defs.get(name).cloned() {
                if let Ok(layout) = compute_struct_layout(&struct_def) {
                    for (field_name, field_ty) in struct_def.iter() {
                        let field_offset = layout
                            .field_offsets
                            .iter()
                            .find(|(n, _, _)| n == field_name)
                            .map(|(_, off, _)| *off as i32);
                        if let Some(offset) = field_offset {
                            match field_ty {
                                // Map was missing here (LLVM's struct drop has
                                // always freed map fields): every struct with a
                                // map field leaked the whole map on the JIT,
                                // ~490MB per 1M constructions (2026-10-06).
                                MirType::Str
                                | MirType::Array(_, _)
                                | MirType::Map { .. }
                                | MirType::Function { .. }
                                | MirType::Enum(_)
                                | MirType::Tuple(_)
                                | MirType::Shared(_)
                                | MirType::DynTrait(_) => {
                                    let field_val = builder.ins().load(
                                        types::I64,
                                        MemFlags::new(),
                                        val,
                                        offset,
                                    );
                                    emit_drop_for_value(
                                        field_val, field_ty, builder, translator, module,
                                    )?;
                                }
                                MirType::Struct(ref inner_name) => {
                                    // @copy structs embedded in a containing struct share
                                    // field pointers with their original source; skip
                                    // recursive drop to avoid double-free.
                                    if !translator.copy_structs.contains(inner_name) {
                                        let field_val = builder.ins().load(
                                            types::I64,
                                            MemFlags::new(),
                                            val,
                                            offset,
                                        );
                                        emit_drop_for_value(
                                            field_val, field_ty, builder, translator, module,
                                        )?;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            let free_ref = ensure_func_ref_with_args("kryos_free", builder, translator, module, 1)?;
            builder.ins().call(free_ref, &[val]);
            builder.ins().jump(after_block, &[]);
            builder.seal_block(after_block);
            builder.switch_to_block(after_block);
        }
        MirType::Array(ref elem_ty, _) => {
            // Determine the per-element drop function for heap element types.
            // For struct/enum elements, use a named drop helper (__kryos_drop_X)
            // that recursively frees nested heap fields. This avoids compile-time
            // infinite recursion while still cleaning up deeply nested structures.
            let elem_free_fn: Option<String> = match elem_ty.as_ref() {
                MirType::Str => Some("kryos_string_free".to_string()),
                MirType::Array(_, _) => Some("kryos_array_free".to_string()),
                MirType::Function { .. } | MirType::Shared(_) => {
                    Some("kryos_arc_release".to_string())
                }
                MirType::Map { .. } => Some("kryos_map_free".to_string()),
                MirType::Struct(n) => {
                    let drop_name = format!("__kryos_drop_{n}");
                    if translator.func_ids.contains_key(&drop_name) {
                        Some(drop_name)
                    } else {
                        Some("kryos_free".to_string())
                    }
                }
                MirType::Enum(n) => {
                    let drop_name = format!("__kryos_drop_{n}");
                    if translator.func_ids.contains_key(&drop_name) {
                        Some(drop_name)
                    } else {
                        Some("kryos_free".to_string())
                    }
                }
                // A tuple element (a refcounted KryosArray) is released
                // below through the tuple's own drop, like an array row.
                // Only tuples `tuple_array_elem_releasable` accepts: every
                // array copy retains them (kryos_array_dup kind 1), so the
                // last array to drop owns the last reference.
                MirType::Tuple(_) if kryos_mir::ir::tuple_array_elem_releasable(elem_ty.as_ref()) => {
                    Some("kryos_array_free".to_string())
                }
                _ => None,
            };

            if let Some(ref free_fn) = elem_free_fn {
                // Guard: skip element cleanup if array pointer is null.
                let zero_ptr = builder.ins().iconst(types::I64, 0);
                let is_nonnull = builder.ins().icmp(
                    cranelift_codegen::ir::condcodes::IntCC::NotEqual,
                    val,
                    zero_ptr,
                );
                let elem_drop_block = builder.create_block();
                let after_elem_block = builder.create_block();
                builder
                    .ins()
                    .brif(is_nonnull, elem_drop_block, &[], after_elem_block, &[]);
                builder.seal_block(elem_drop_block);
                builder.switch_to_block(elem_drop_block);

                // KryosArray layout: { len: i64 @0, cap: i64 @8,
                //                      elem_size: i64 @16, ref_count: i64 @24, data: ptr @32 }
                //
                // Guard: only drop elements when this is the sole owner (ref_count == 1).
                // When ref_count > 1, another owner still holds the array; dropping elements
                // here would corrupt the shared buffer. kryos_array_free handles the decrement.
                let ref_count = builder.ins().load(types::I64, MemFlags::new(), val, 24);
                let one = builder.ins().iconst(types::I64, 1);
                let is_sole_owner = builder.ins().icmp(
                    cranelift_codegen::ir::condcodes::IntCC::Equal,
                    ref_count,
                    one,
                );
                let sole_owner_block = builder.create_block();
                builder
                    .ins()
                    .brif(is_sole_owner, sole_owner_block, &[], after_elem_block, &[]);
                builder.seal_block(sole_owner_block);
                builder.switch_to_block(sole_owner_block);

                let len = builder.ins().load(types::I64, MemFlags::new(), val, 0);
                let data = builder.ins().load(types::I64, MemFlags::new(), val, 32);

                let loop_header = builder.create_block();
                builder.append_block_param(loop_header, types::I64);
                let loop_body = builder.create_block();
                let exit_block = builder.create_block();

                let zero = builder.ins().iconst(types::I64, 0);
                builder.ins().jump(loop_header, &[zero]);

                builder.switch_to_block(loop_header);
                let i = builder.block_params(loop_header)[0];
                let done = builder.ins().icmp(
                    cranelift_codegen::ir::condcodes::IntCC::SignedGreaterThanOrEqual,
                    i,
                    len,
                );
                builder.ins().brif(done, exit_block, &[], loop_body, &[]);
                builder.seal_block(loop_body);

                builder.switch_to_block(loop_body);
                let byte_off = builder.ins().imul_imm(i, 8);
                let elem_addr = builder.ins().iadd(data, byte_off);
                let elem = builder
                    .ins()
                    .load(types::I64, MemFlags::new(), elem_addr, 0);
                // An array of arrays releases each row element-wise too: a
                // bare kryos_array_free on `[[str]]`'s rows leaked every string.
                // A map element too: the bare kryos_map_free left every str key
                // of a `[map<str, T>]` behind.
                if matches!(elem_ty.as_ref(), MirType::Array(_, _) | MirType::Tuple(_) | MirType::Map { .. }) {
                    let ety = elem_ty.as_ref().clone();
                    emit_drop_for_value(elem, &ety, builder, translator, module)?;
                } else {
                    let elem_free_ref =
                        ensure_func_ref_with_args(free_fn, builder, translator, module, 1)?;
                    builder.ins().call(elem_free_ref, &[elem]);
                }
                let i_next = builder.ins().iadd_imm(i, 1);
                builder.ins().jump(loop_header, &[i_next]);

                builder.seal_block(loop_header);
                builder.seal_block(exit_block);
                builder.switch_to_block(exit_block);
                builder.ins().jump(after_elem_block, &[]);

                builder.seal_block(after_elem_block);
                builder.switch_to_block(after_elem_block);
            }

            let free_ref =
                ensure_func_ref_with_args("kryos_array_free", builder, translator, module, 1)?;
            builder.ins().call(free_ref, &[val]);
        }
        MirType::Tuple(ref elems) => {
            // A tuple is a KryosArray of i64 slots. MIR only keeps a tuple's
            // Drop where the tuple has one owner (strip_escaping_tuple_drops),
            // so release each heap element, then the array itself.
            // Elements are released by the LAST reference only (a shared
            // tuple has a refcount above 1 until then).
            let zero = builder.ins().iconst(types::I64, 0);
            let nonnull = builder.ins().icmp(IntCC::NotEqual, val, zero);
            let check = builder.create_block();
            let body = builder.create_block();
            let free_only = builder.create_block();
            let done = builder.create_block();
            builder.ins().brif(nonnull, check, &[], done, &[]);
            builder.seal_block(check);
            builder.switch_to_block(check);
            let rc = builder.ins().load(types::I64, MemFlags::new(), val, 24);
            let one = builder.ins().iconst(types::I64, 1);
            let sole = builder.ins().icmp(IntCC::Equal, rc, one);
            builder.ins().brif(sole, body, &[], free_only, &[]);
            builder.seal_block(free_only);
            builder.switch_to_block(free_only);
            let free_ref0 =
                ensure_func_ref_with_args("kryos_array_free", builder, translator, module, 1)?;
            builder.ins().call(free_ref0, &[val]);
            builder.ins().jump(done, &[]);
            builder.seal_block(body);
            builder.switch_to_block(body);
            for (i, ety) in elems.iter().enumerate() {
                let heap = matches!(
                    ety,
                    MirType::Str
                        | MirType::Array(_, _)
                        | MirType::Map { .. }
                        | MirType::Struct(_)
                        | MirType::Enum(_)
                        | MirType::Tuple(_)
                        | MirType::Function { .. }
                        | MirType::Shared(_)
                );
                if !heap {
                    continue;
                }
                let get_ref =
                    ensure_func_ref_with_args("kryos_array_get", builder, translator, module, 2)?;
                let idx = builder.ins().iconst(types::I64, i as i64);
                let c = builder.ins().call(get_ref, &[val, idx]);
                let elem = builder.inst_results(c)[0];
                // An enum / struct element goes through its named drop helper:
                // a type whose payload or field holds this tuple type again
                // (`A((bool, E))`) would re-enter this arm forever at codegen time.
                let named = match ety {
                    MirType::Enum(n) => Some(n),
                    MirType::Struct(n) if !translator.copy_structs.contains(n) => Some(n),
                    _ => None,
                };
                if let Some(n) = named {
                    let dn = format!("__kryos_drop_{n}");
                    if translator.func_ids.contains_key(&dn) {
                        let r = ensure_func_ref(&dn, builder, translator, module)?;
                        builder.ins().call(r, &[elem]);
                        continue;
                    }
                }
                emit_drop_for_value(elem, ety, builder, translator, module)?;
            }
            let free_ref =
                ensure_func_ref_with_args("kryos_array_free", builder, translator, module, 1)?;
            builder.ins().call(free_ref, &[val]);
            builder.ins().jump(done, &[]);
            builder.seal_block(done);
            builder.switch_to_block(done);
        }
        MirType::Enum(ref enum_name) => {
            // Guard: an enum local can legitimately hold null - a callee
            // that throws returns a scalar default 0 before the exception
            // check routes to catch, so the binding's drop at scope exit
            // sees a null pointer (same guard as the Struct arm). Loading
            // the tag from it was a segfault-after-catch (backlog #16).
            let zero_ptr = builder.ins().iconst(types::I64, 0);
            let is_nonnull = builder.ins().icmp(
                cranelift_codegen::ir::condcodes::IntCC::NotEqual,
                val,
                zero_ptr,
            );
            let enum_drop_block = builder.create_block();
            let enum_after_block = builder.create_block();
            builder
                .ins()
                .brif(is_nonnull, enum_drop_block, &[], enum_after_block, &[]);
            builder.seal_block(enum_drop_block);
            builder.switch_to_block(enum_drop_block);

            // Owner-count check, as in the Struct arm: an enum box another
            // owner retained (a callee-owned enum param's entry share, a
            // container store) must not have its payload freed here.
            let release_ref =
                ensure_func_ref_with_args("kryos_struct_release_shared", builder, translator, module, 1)?;
            let rel = builder.ins().call(release_ref, &[val]);
            let still_shared = builder.inst_results(rel)[0];
            let enum_owned_block = builder.create_block();
            builder
                .ins()
                .brif(still_shared, enum_after_block, &[], enum_owned_block, &[]);
            builder.seal_block(enum_owned_block);
            builder.switch_to_block(enum_owned_block);

            // Runtime variant-aware Drop: load the tag, dispatch on it,
            // and free heap-owning payload fields for the active variant.
            if let Some(variants) = translator.enum_defs.get(enum_name).cloned() {
                // Check if any variant holds droppable fields.
                let has_droppable = variants.iter().any(|v| {
                    v.fields.iter().any(|f| {
                        matches!(
                            f,
                            MirType::Str
                                | MirType::Array(_, _)
                                | MirType::Struct(_)
                                | MirType::Function { .. }
                                | MirType::Enum(_)
                                | MirType::Shared(_)
                                | MirType::Tuple(_)
                                | MirType::Map { .. }
                        )
                    })
                });

                if has_droppable {
                    // Load the tag from offset 0.
                    let tag = builder.ins().load(types::I64, MemFlags::new(), val, 0);

                    // Create a merge block where all variant cleanup paths converge.
                    let merge_block = builder.create_block();

                    for (idx, variant) in variants.iter().enumerate() {
                        let droppable_fields: Vec<(usize, &MirType)> = variant
                            .fields
                            .iter()
                            .enumerate()
                            .filter(|(_, f)| {
                                matches!(
                                    f,
                                    MirType::Str
                                        | MirType::Array(_, _)
                                        | MirType::Struct(_)
                                        | MirType::Function { .. }
                                        | MirType::Enum(_)
                                        | MirType::Shared(_)
                                        | MirType::Tuple(_)
                                        | MirType::Map { .. }
                                )
                            })
                            .collect();

                        if droppable_fields.is_empty() {
                            continue;
                        }

                        let variant_block = builder.create_block();
                        let skip_block = builder.create_block();

                        let tag_const = builder.ins().iconst(types::I64, idx as i64);
                        let is_match = builder.ins().icmp(
                            cranelift_codegen::ir::condcodes::IntCC::Equal,
                            tag,
                            tag_const,
                        );
                        builder
                            .ins()
                            .brif(is_match, variant_block, &[], skip_block, &[]);

                        builder.seal_block(variant_block);
                        builder.switch_to_block(variant_block);

                        // Drop each heap-owning field in this variant.
                        for (field_idx, field_ty) in &droppable_fields {
                            let offset = ((*field_idx + 1) * 8) as i32;
                            let field_val =
                                builder.ins().load(types::I64, MemFlags::new(), val, offset);
                            // A monomorphized generic enum/struct field can be the
                            // SAME type currently being dropped (e.g. `List<T>`'s
                            // `Cons(T, List<T>)` -- the tail field is `List___i64`
                            // again). Recursing straight into `emit_drop_for_value`
                            // here re-enters this very match arm for the same type
                            // name, which re-enters it again, ad infinitum: an
                            // unbounded RUST-level (compile-time codegen) recursion
                            // that overflows kryos.exe's own stack while emitting
                            // JIT IR -- confirmed via instrumentation to happen
                            // before any user code executes (codegen-time, not a
                            // runtime drop looping over real, finitely-deep data).
                            // Route Struct/Enum fields through the already-declared
                            // named `__kryos_drop_<Type>` helper instead (the same
                            // helper array-element drop already uses below, and the
                            // one array-of-struct/enum drop was already fixed to use
                            // for the identical reason) -- a genuine Cranelift
                            // function CALL, safely recursive at runtime (bounded by
                            // the real data depth) instead of at Rust compile time.
                            // A tuple payload is a refcounted handle the variant owns
                            // one reference to (same release as the drop helper).
                            // An element the flat kinds cannot name (an enum, a
                            // struct, a closure, a nested tuple) takes the typed
                            // tuple drop, as the `__kryos_drop_<T>` helper does.
                            if field_needs_typed_drop(field_ty) {
                                emit_drop_for_value(field_val, field_ty, builder, translator, module)?;
                                continue;
                            }
                            if let MirType::Tuple(tes) = *field_ty {
                                let kv = builder.ins().iconst(types::I64, tuple_release_kinds(tes));
                                let rel = ensure_void_func_ref(
                                    "kryos_tuple_release", builder, translator, module, 2,
                                )?;
                                builder.ins().call(rel, &[field_val, kv]);
                                continue;
                            }
                            let nested_helper = match field_ty {
                                MirType::Struct(n) | MirType::Enum(n) => {
                                    Some(format!("__kryos_drop_{n}"))
                                }
                                _ => None,
                            };
                            match nested_helper {
                                Some(ref name) if translator.func_ids.contains_key(name) => {
                                    let func_ref =
                                        ensure_func_ref(name, builder, translator, module)?;
                                    builder.ins().call(func_ref, &[field_val]);
                                }
                                _ => {
                                    emit_drop_for_value(
                                        field_val, field_ty, builder, translator, module,
                                    )?;
                                }
                            }
                        }
                        builder.ins().jump(merge_block, &[]);

                        builder.seal_block(skip_block);
                        builder.switch_to_block(skip_block);
                    }

                    // Final skip block falls through to merge.
                    builder.ins().jump(merge_block, &[]);
                    builder.seal_block(merge_block);
                    builder.switch_to_block(merge_block);
                }
            }
            // Enum box came from `kryos_calloc` - release it through the
            // matching header-aware free.
            let free_ref = ensure_func_ref_with_args("kryos_free", builder, translator, module, 1)?;
            builder.ins().call(free_ref, &[val]);

            builder.ins().jump(enum_after_block, &[]);
            builder.seal_block(enum_after_block);
            builder.switch_to_block(enum_after_block);
        }
        _ => {}
    }
    Ok(())
}

/// Cranelift packs value numbers into 24-bit fields (`ValueDataPacked`), and a
/// release build does not check them: a function with 2^24 or more SSA values
/// would be encoded with corrupted aliases (a verifier error, an index panic, or
/// silently wrong code). Refuse such a function with a clear error (Z15).
pub(crate) fn check_value_limit(dfg: &cranelift_codegen::ir::DataFlowGraph, name: &str) -> Result<(), CodegenError> {
    const LIMIT: usize = (1 << 24) - 1;
    if dfg.num_values() >= LIMIT {
        return Err(CodegenError::Codegen(format!(
            "function `{name}` is too large for the Cranelift backend ({} SSA values; the limit is {LIMIT}): split it into smaller functions, or build with `--release` (LLVM)",
            dfg.num_values()
        )));
    }
    Ok(())
}

/// A call after which codegen checks for a pending exception (and, when one
/// is pending, branches to the function's exception early-return block).
fn call_needs_exc_check(value: &RValue) -> bool {
    match value {
        RValue::Call { func, args } => {
            let true_assert_eq_intrinsic = func == "assert_eq" && args.len() == 2;
            !func.starts_with("kryos_")
                && !true_assert_eq_intrinsic
                && !kryos_mir::ir::is_nothrow_copy_helper(func)
                && !matches!(
                    func.as_str(),
                    "println"
                        | "print"
                        | "eprintln"
                        | "sleep"
                        | "sleep_ms"
                        | "sqrt"
                        | "floor"
                        | "ceil"
                        | "round"
                        | "abs"
                        | "min"
                        | "max"
                        | "assert"
                        | "panic"
                        | "len"
                        | "range"
                        | "to_string"
                        | "exit"
                        | "abort"
                )
        }
        RValue::CallIndirect { .. } | RValue::VtableCall { .. } => true,
        _ => false,
    }
}

/// Fill the function's shared exception early-return block (Z15): drop the
/// live locals, emit trace_exit, and return a default value to propagate the
/// exception up the call stack. Every pending-exception check branches here.
fn emit_exception_exit_block<M: Module>(
    exc_return_block: cranelift_codegen::ir::Block,
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<(), CodegenError> {
    builder.switch_to_block(exc_return_block);
    // Early-return block: drop live locals, emit trace_exit,
    // and return a default value to propagate the exception
    // up the call stack. In `main` there is nowhere left to
    // unwind to - report the uncaught exception instead.
    // LEDGER item 21: this early-return path is synthesized
    // here in codegen, never as a MIR `Terminator::Return`
    // block, so the normal-return epilogue in
    // kryos-mir/src/lower.rs never gets a chance to insert
    // its mutated-scalar-capture `StoreDeref` write-backs
    // into it. Replay them here so a capture mutated before
    // a `throw` mid-body persists into the closure's box
    // instead of silently reverting on the closure's next
    // call.
    let scalar_writeback_pairs = translator
        .mir_func
        .attributes
        .mutated_scalar_writeback_pairs
        .clone();
    for (ptr_id, value_id) in scalar_writeback_pairs {
        let ptr_val = translate_operand(
            &Operand::Local(LocalId(ptr_id)),
            builder,
            translator,
            module,
        )?;
        let val = translate_operand(
            &Operand::Local(LocalId(value_id)),
            builder,
            translator,
            module,
        )?;
        builder.ins().store(MemFlags::new(), val, ptr_val, 0);
    }
    emit_report_uncaught_if_main(builder, translator, module)?;
    emit_exception_cleanup_drops(builder, translator, module)?;
    emit_trace_exit(builder, translator, module)?;
    if builder.func.signature.returns.is_empty() {
        builder.ins().return_(&[]);
    } else {
        let ret_ty = builder.func.signature.returns[0].value_type;
        let default_ret = if is_float_type(ret_ty) {
            builder.ins().f64const(0.0)
        } else {
            builder.ins().iconst(ret_ty, 0)
        };
        builder.ins().return_(&[default_ret]);
    }
    Ok(())
}

/// The locals the exception early-return path drops: named, non-parameter,
/// owned locals of a droppable type (see `emit_exception_cleanup_drops`).
fn exception_cleanup_locals(translator: &FuncTranslator) -> Vec<(u32, MirType)> {
    // Round 64 (V64-1): a parameter the function owns (MIR lists it in
    // `exception_hold_locals`: a struct / enum param shared at entry, an
    // async body's or spawn wrapper's arguments) is released like a local;
    // every other param is the caller's.
    // A param with no `Drop` at all (partly moved out) stays the caller's.
    let holds = &translator.mir_func.attributes.exception_hold_locals;
    let dropped = kryos_mir::ir::dropped_local_ids(translator.mir_func);
    let param_ids: std::collections::HashSet<u32> = translator
        .mir_func
        .params
        .iter()
        .map(|p| p.local.0)
        .filter(|id| !(holds.contains(id) && dropped.contains(id)))
        .collect();
    // LEDGER item 44 exception-path class: a local bound from a shared/
    // borrowed source (an array/map index read, a match-destructure of a
    // borrowed scrutinee, a loop variable, ...) is NOT independently owned
    // -- MIR's own emit_named_scope_drops/drop_loop_exit_locals already
    // exclude these (see MirAttributes::non_owned_locals) from every
    // NORMAL Drop instruction. This synthesized early-return path must
    // apply the identical exclusion: without it, e.g. `let f = forms[i]`
    // in a loop got freed here on a throw mid-`eval(f, ..)`, and again
    // (correctly) when the real owner (`forms`) was later dropped by the
    // enclosing try/catch -- a double-free once per unwound stack frame.
    // G4 round 47: a capture the exit block just wrote back into the closure
    // env belongs to the env now; dropping it here freed what the env holds.
    let non_owned_ids: std::collections::HashSet<u32> = translator
        .mir_func
        .attributes
        .non_owned_locals
        .iter()
        .copied()
        .chain(translator.mir_func.attributes.mutated_scalar_writeback_pairs.iter().map(|p| p.1))
        .collect();

    // Round 65: a local a `return` moves out is owned until then, like one
    // the function drops.
    let mut owned = dropped.clone();
    owned.extend(kryos_mir::ir::returned_local_ids(translator.mir_func));

    // Collect the locals we need to drop: non-parameter, droppable types.
    // @copy structs are excluded: they share field pointers with their source
    // and must not free those fields -- the original owner handles cleanup.
    translator
        .mir_func
        .locals
        .iter()
        .filter(|l| !param_ids.contains(&l.id.0) && !non_owned_ids.contains(&l.id.0))
        // Skip unnamed compiler temporaries. A temp (e.g. the `to_string(x)`
        // result inside `"pre-" + to_string(x)`) is CONSUMED within its own
        // statement -- string concat frees its operands inline -- so at any
        // LATER throw point its variable holds a stale (already-freed) pointer
        // and the null guard below cannot tell. Re-dropping it here is a
        // double-free (KRYOS_FREE_DIAG-confirmed on the JIT). Named user locals
        // are retained before consumption (refcount-protected), so they drop
        // exactly once and stay in the set. Worst case of skipping a temp is a
        // bounded leak if it was genuinely owned at an intra-statement throw --
        // memory-safe, unlike the double-free it replaces.
        // Round 63 (V63-2): a `for` loop's iterable hold is the one unnamed
        // temp kept: it owns a reference until the loop's exit `Drop`, which
        // zeroes its exc slot, so a throw out of the body releases it once.
        .filter(|l| l.name.is_some() || translator.mir_func.attributes.exception_hold_locals.contains(&l.id.0))
        // Round 64: map, tuple and `dyn` locals the function drops (it is
        // their one owner) are released too (`exception_cleanup_kind`).
        .filter(|l| kryos_mir::ir::exception_cleanup_kind(&l.ty, owned.contains(&l.id.0)))
        .filter(|l| match &l.ty {
            MirType::Struct(name) => !translator.copy_structs.contains(name),
            _ => true,
        })
        .map(|l| (l.id.0, l.ty.clone()))
        .collect()
}

/// Z15: keep a local's exception-cleanup stack slot in step with its SSA value.
fn mirror_exc_slot(builder: &mut FunctionBuilder, translator: &FuncTranslator, id: u32, val: cranelift_codegen::ir::Value) {
    if let Some(&slot) = translator.exc_slots.get(&id) {
        builder.ins().stack_store(val, slot, 0);
    }
    // Ownership round U: an address-taken local's borrow slot follows every
    // new value. Calls reload borrowed locals from their slot (a callee may
    // write through `&mut`), so a slot left at the value from the `&x` turned a
    // later `x = v` back into the old value after the next call (a stale read,
    // and `v`'s old-value release freed the restored value: a double free).
    if let Some(&slot) = translator.borrow_slots.get(&id) {
        builder.ins().stack_store(val, slot, 0);
    }
}

/// Emit cleanup drops for all live locals in the exception early-return path.
///
/// Iterates locals in reverse order, skipping function parameters.  For each
/// local of a droppable type (Str, Function, Struct, Array), loads the
/// variable, null-checks it, and conditionally calls the appropriate free
/// function.  This is safe because all non-parameter locals are
/// zero-initialized, so an uninitialized local will have value 0 and the
/// null-check will skip the free.
fn emit_exception_cleanup_drops<M: Module>(
    builder: &mut FunctionBuilder,
    translator: &mut FuncTranslator,
    module: &mut M,
) -> Result<(), CodegenError> {
    let locals_to_drop = exception_cleanup_locals(translator);

    // Emit drops in reverse order (last-declared first).
    for (local_id, ty) in locals_to_drop.iter().rev() {
        if let Some(&var) = translator.variables.get(local_id) {
            let val = match translator.exc_slots.get(local_id) {
                Some(&slot) => builder.ins().stack_load(types::I64, slot, 0),
                None => builder.use_var(var),
            };
            let zero = builder.ins().iconst(types::I64, 0);
            let is_nonnull = builder.ins().icmp(IntCC::NotEqual, val, zero);

            let do_drop_block = builder.create_block();
            let after_drop_block = builder.create_block();

            builder
                .ins()
                .brif(is_nonnull, do_drop_block, &[], after_drop_block, &[]);

            builder.switch_to_block(do_drop_block);
            builder.seal_block(do_drop_block);
            emit_drop_for_value(val, ty, builder, translator, module)?;
            builder.ins().jump(after_drop_block, &[]);

            builder.switch_to_block(after_drop_block);
            builder.seal_block(after_drop_block);
        }
    }

    Ok(())
}

/// Free a `[T]` field from inside a generated drop helper: the elements go
/// through their own drop (`__kryos_drop_<T>` for a struct/enum, the runtime
/// free for a str/array/map), released by the array's last reference.
/// A struct / enum field the one-level drop-helper calls cannot release: a tuple
/// holding anything but scalars / str / map, or an array nest that ends in a
/// tuple the array-of-tuples release does not cover. Released by the same
/// type-directed drop a local's scope end uses.
fn field_needs_typed_drop(t: &MirType) -> bool {
    match t {
        // A map field / payload: the bare `kryos_map_free` frees the entries
        // buffer only, so every heap key and value leaked whenever the owner
        // was released through `__kryos_drop_<T>` (an array element, a
        // `shared` box, a map value); `emit_drop_for_value` frees by kind
        // (1.4.1 verifier round 5).
        MirType::Map { .. } => true,
        MirType::Tuple(es) => es.iter().any(|e| {
            !matches!(e, MirType::Str | MirType::Map { .. }) && mir_type_holds_heap(e)
        }),
        MirType::Array(e, _) => {
            // `[map<..>]` (any row depth): the untyped element free releases
            // each map's entries buffer only, leaking its keys and values
            // (1.4.1 verifier round 10, finding 5: a `shared` struct's
            // `[map]` field).
            array_holds_map(t)
                || ty_holds_tuple(e) && !kryos_mir::ir::tuple_array_elem_releasable(e)
                || matches!(e.as_ref(), MirType::Array(i, _) if ty_holds_tuple(i))
                // `kryos_array_free_tuples`' flat kinds name no struct / enum /
                // closure / nested-tuple element: those tuples take the typed drop.
                || matches!(e.as_ref(), MirType::Tuple(es)
                    if es.iter().any(|x| matches!(x, MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_) | MirType::Function { .. })))
        }
        _ => false,
    }
}

/// A map tuple value the tuple owns whole (`tuple_array_elem_releasable`, the
/// predicate MIR's overwrite release uses) with an element
/// `kryos_map_free_tuple_values`' flat kinds cannot release (they name str /
/// array / map only; a closure was even given an array kind): released
/// through `__kryos_mapval_tdrop_<T>`. The flat kinds free an array / map
/// element shallowly (its own strings leaked), and an all-scalar tuple has no
/// kind at all (the tuple handle leaked), so only tuples of `str` beside
/// scalars keep the flat path (1.4.1).
fn map_tuple_value_needs_typed_drop(t: &MirType) -> bool {
    let MirType::Tuple(es) = t else { return false };
    let flat = es.iter().any(|e| matches!(e, MirType::Str))
        && es.iter().all(|e| {
            !matches!(
                e,
                MirType::Array(_, _)
                    | MirType::Map { .. }
                    | MirType::Struct(_)
                    | MirType::Enum(_)
                    | MirType::Tuple(_)
                    | MirType::Function { .. }
                    | MirType::Shared(_)
            )
        });
    kryos_mir::ir::tuple_array_elem_releasable(t) && !flat
}

fn mir_type_holds_heap(t: &MirType) -> bool {
    matches!(
        t,
        MirType::Str
            | MirType::Array(_, _)
            | MirType::Map { .. }
            | MirType::Struct(_)
            | MirType::Enum(_)
            | MirType::Tuple(_)
            | MirType::Function { .. }
            | MirType::Shared(_)
            | MirType::DynTrait(_)
    )
}

/// An empty stand-in function for the translator a generated drop helper or
/// closure dropper needs in order to call `emit_drop_for_value`.
fn dummy_helper_fn(name: &str) -> MirFunction {
    MirFunction {
        name: format!("__drop_helper_{name}"),
        params: Vec::new(),
        ret_ty: MirType::Void,
        blocks: Vec::new(),
        locals: Vec::new(),
        attributes: Default::default(),
        source_file: None,
        source_line: 0,
    }
}

/// True when a captured value's type is a tuple, or an array nest ending in
/// one: the shapes the one-level closure-dropper helpers cannot release.
fn ty_holds_tuple(t: &MirType) -> bool {
    match t {
        MirType::Tuple(_) => true,
        MirType::Array(e, _) => ty_holds_tuple(e),
        _ => false,
    }
}

/// `kryos_array_free_chain`'s packed element chain (4 bits a level) and leaf
/// drop function for an array whose element is itself an array, or None when
/// the element is not one or ends in something the chain cannot release (a
/// tuple), which keeps the one-level release.
/// `[map<..>]`, `[[map<..>]]`, ...: an array whose leaf elements are maps.
fn array_holds_map(t: &MirType) -> bool {
    match t {
        MirType::Array(e, _) => matches!(e.as_ref(), MirType::Map { .. }) || array_holds_map(e),
        _ => false,
    }
}

fn array_free_chain(
    elem: &MirType,
    func_ids: &HashMap<String, FuncId>,
) -> Option<(i64, Option<String>)> {
    if !matches!(elem, MirType::Array(_, _)) {
        return None;
    }
    let mut chain = 0i64;
    let mut leaf = None;
    let mut t = elem;
    for level in 0..12 {
        let shift = level * 4;
        match t {
            MirType::Array(inner, _) => {
                chain |= 2 << shift;
                t = inner.as_ref();
            }
            MirType::Str => {
                chain |= 1 << shift;
                break;
            }
            MirType::Map { .. } => {
                chain |= 3 << shift;
                break;
            }
            MirType::Struct(n) | MirType::Enum(n) => {
                chain |= 4 << shift;
                let dn = format!("__kryos_drop_{n}");
                leaf = Some(if func_ids.contains_key(&dn) { dn } else { "kryos_free".to_string() });
                break;
            }
            MirType::Function { .. } | MirType::Shared(_) => {
                chain |= 5 << shift;
                break;
            }
            MirType::Tuple(_) => return None,
            _ => break,
        }
        if level == 11 {
            return None;
        }
    }
    Some((chain, leaf))
}

fn emit_helper_array_field_free<M: Module>(
    builder: &mut FunctionBuilder,
    object_module: &mut M,
    func_ids: &HashMap<String, FuncId>,
    field_val: cranelift_codegen::ir::Value,
    elem: &MirType,
) {
    if let (MirType::Tuple(tes), true) = (elem, kryos_mir::ir::tuple_array_elem_releasable(elem)) {
        let kv = builder.ins().iconst(types::I64, tuple_release_kinds(tes));
        let fid = func_ids["kryos_array_free_tuples"];
        let fref = object_module.declare_func_in_func(fid, builder.func);
        builder.ins().call(fref, &[field_val, kv]);
        return;
    }
    let elem_fn = match elem {
        MirType::Str => Some("kryos_string_free".to_string()),
        MirType::Array(_, _) => Some("kryos_array_free".to_string()),
        MirType::Map { .. } => Some("kryos_map_free".to_string()),
        MirType::Function { .. } | MirType::Shared(_) => Some("kryos_arc_release".to_string()),
        MirType::Struct(n) | MirType::Enum(n) => {
            let dn = format!("__kryos_drop_{n}");
            Some(if func_ids.contains_key(&dn) { dn } else { "kryos_free".to_string() })
        }
        _ => None,
    };
    match elem_fn.and_then(|n| func_ids.get(&n).copied()) {
        Some(eid) => {
            let eref = object_module.declare_func_in_func(eid, builder.func);
            let addr = builder.ins().func_addr(types::I64, eref);
            let fid = func_ids["kryos_array_free_elems"];
            let fref = object_module.declare_func_in_func(fid, builder.func);
            builder.ins().call(fref, &[field_val, addr]);
        }
        None => {
            let fid = func_ids["kryos_array_free"];
            let fref = object_module.declare_func_in_func(fid, builder.func);
            builder.ins().call(fref, &[field_val]);
        }
    }
}
