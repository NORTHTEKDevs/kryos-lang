//! LLVM IR text emitter.
//!
//! Translates MIR basic blocks, instructions, and terminators into valid
//! LLVM IR text. The output can be compiled by `llc` or `clang`.

use std::collections::{HashMap, HashSet};

use kryos_mir::ir::{
    BasicBlock, Constant, EnumVariantDef, Instruction, LocalId, MirAttributes, MirBinOp,
    MirFunction, MirModule, MirModuleHeader, MirType, MirUnOp, Operand, RValue, Terminator,
};

use crate::{CodegenError, EmitOptions};

// ---------------------------------------------------------------------------
// Codegen state
// ---------------------------------------------------------------------------

/// Container the host linker uses for debug-info records.
///
/// Selected by target OS: ELF + Mach-O use DWARF; Windows COFF uses
/// CodeView (`.pdb`). The choice changes the module-flag declaration
/// LLVM emits alongside the (otherwise format-agnostic) DI nodes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum DebugInfoFormat {
    Dwarf,
    CodeView,
}

/// LLVM IR text emitter.
/// Width and signedness of a MIR integer type (None for anything else).
fn ll_int_shape(t: &MirType) -> Option<(u32, bool)> {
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

pub struct LlvmCodegen {
    /// Accumulated LLVM IR output.
    output: String,
    /// Debug free-site tagging (KRYOS_EMIT_FREE_TAGS=<out.tsv> at codegen
    /// time): every emitted container-free call is preceded by
    /// `call void @kryos_diag_site(i64 <id>)` and the id -> (function, line)
    /// mapping is written to the given TSV. Zero cost unless the env is set.
    free_tags_out: Option<String>,
    free_tag_next: u64,
    free_tag_table: Vec<String>,
    cur_emit_fn: String,
    /// Module-level string constants: content -> global name.
    string_constants: HashMap<String, String>,
    /// Counter for generating unique temporaries (`%t0`, `%t1`, ...).
    temp_counter: u32,
    /// Enums whose payload drop `emit_tuple_drop` is expanding inline right
    /// now: a recursive enum reached again through its own tuple payload
    /// (`enum E { A((bool, E)), B }`) is left alone at the inner level (a
    /// leak, never a free) instead of recursing forever while emitting IR.
    /// Deeper levels call the enum's `__kryos_mapval_drop_<E>` (1.4.1).
    tuple_enum_drop_stack: Vec<String>,
    /// Tuple map-value drop helpers (`__kryos_mapval_tdrop_<T>`) a map free
    /// referenced: (name, tuple type, emitted yet). Emitted with the footer.
    mapval_tuple_drops: Vec<(String, MirType, bool)>,
    /// v1.4 decision 2: the trapping context of the integer `+ - * << >>`
    /// about to be emitted -- (result slot's (bits, unsigned), the operation's
    /// signedness by its wider operand, the left operand's own width). Set by
    /// the BinOp dispatch, taken by `emit_binop_to`.
    #[allow(clippy::type_complexity)]
    pending_arith: Option<(Option<(u32, bool)>, bool, u32)>,
    /// Signedness of the operand of the integer negation about to be emitted.
    pending_neg_unsigned: Option<bool>,
    /// Counter for generating unique string global names.
    string_counter: u32,
    /// Emission options (target triple, opt level, etc.).
    options: EmitOptions,
    /// Tracks whether any ARC operations are used - so we emit runtime decls.
    needs_arc_runtime: bool,
    /// Local type map for the current function (LocalId -> LLVM type string).
    local_types: HashMap<u32, String>,
    /// Function signatures: name -> list of LLVM parameter type strings.
    func_param_types: HashMap<String, Vec<String>>,
    /// Function return types: name -> LLVM return type string.
    func_ret_types: HashMap<String, String>,
    /// Aggregate-passing info: name -> (ret_agg_ty, per-param agg_ty).
    /// When ret_agg is Some, the function uses sret (returns void, takes ptr sret first).
    /// When a param entry is Some, that param is passed via ptr byval.
    func_sig_aggs: HashMap<String, (Option<String>, Vec<Option<String>>)>,
    /// Struct definitions from the MIR module (for field access resolution).
    struct_defs: HashMap<String, Vec<(String, MirType)>>,
    /// Enum definitions from the MIR module (for enum codegen).
    enum_defs: HashMap<String, Vec<EnumVariantDef>>,
    /// Set of local IDs that need alloca/store/load (mutable or multi-assigned).
    mutable_locals: HashSet<u32>,
    /// Tracks the actual LLVM type of each SSA temp (%tN -> type string).
    /// Used to know the real type of a value when coercing between ptr/i64/double.
    value_types: HashMap<String, String>,
    /// Structs annotated with `@copy` - assignment deep-copies the struct.
    copy_structs: HashSet<String>,
    /// True while emitting an instruction whose IMMEDIATE successor in the
    /// same MIR block is a `kryos_exception_check` call (placed by try/catch
    /// lowering right after every throwing call inside a try). Only such
    /// calls skip the auto post-call unwind check - the MIR check routes to
    /// the catch block instead. All other calls (including ones outside the
    /// try in the same function) keep the net so a pending exception
    /// propagates immediately (mirrors the Cranelift backend's gating).
    next_is_mir_exc_check: bool,
    /// True if ANY function in the module calls `kryos_exception_throw` (the
    /// only thing that sets the catchable-exception flag; native panics abort
    /// instead). When false, no `throw` can ever fire, so the auto post-call
    /// exception check after every call is dead overhead and is elided - 
    /// a large win for call-heavy throw-free code (e.g. recursion). Default
    /// true (conservative); set false only when a full module scan proves it.
    module_can_throw: bool,
    /// Closure capture types: func_name -> Vec of capture MIR types.
    /// Used to generate per-closure dropper functions that free heap captures.
    closure_cap_types: HashMap<String, Vec<Option<MirType>>>,
    /// Closure call signatures: func_name -> (user_param_count, ret_ty_llvm).
    /// Used to emit `{name}_env` thunks and to dispatch CallIndirect via env.
    closure_user_sig: HashMap<String, (usize, String)>,
    /// func_name -> env-slot index (0-based among captures) whose value
    /// must be refreshed after each call, copied from `MirFunction::
    /// attributes.mutated_capture_slot` (see kryos-mir/src/lower.rs). The
    /// `{name}_env` thunk stores the call's return value into that slot so
    /// a mutating counter/accumulator closure's state persists across
    /// calls instead of resetting -- see `emit_closure_thunks`.
    closure_mutated_slot: HashMap<String, u32>,
    /// func_name -> capture indices whose Struct-typed values must each be
    /// passed to the underlying function BY POINTER (skipping the normal
    /// byval-copy convention), copied from `MirFunction::attributes.
    /// mutated_capture_ptr_slots` (see kryos-mir/src/lower.rs). Lets a
    /// closure that mutates one or more captured structs' fields write through
    /// to the persistent env block instead of a private byval copy discarded
    /// at return -- see `emit_closure_thunks` and `emit_function`.
    closure_struct_ptr_slot: HashMap<String, Vec<u32>>,
    /// func_name -> capture indices passed as the ADDRESS of their env slot
    /// (`MirAttributes::heap_capture_addr_slots`, G4 round 46).
    closure_heap_addr_slots: HashMap<String, Vec<u32>>,
    /// Closures whose underlying-function call must be serialized under a
    /// lock (LEDGER item 7b), copied from `MirFunction::attributes.
    /// needs_capture_lock` (see kryos-mir/src/lower.rs). The lock word lives
    /// as one extra i64 slot at the END of the closure's env allocation
    /// (offset `(1 + captures.len()) * 8`) -- see `RValue::Closure` codegen
    /// (env alloc) and `emit_closure_thunks` (lock/unlock around the call).
    closure_needs_lock: HashSet<String>,
    /// Trait vtable map from MIR: (concrete_type, trait_name) -> ordered list
    /// of mangled method names. Used to materialize trait objects and
    /// dispatch VtableCall.
    trait_vtables: HashMap<(String, String), Vec<String>>,
    /// Names of functions that have been emitted, in order - used when
    /// emitting DWARF debug metadata at module footer.
    emitted_function_names: Vec<String>,
    /// Per-emitted-function source-line tracking for DISubprogram emission.
    /// Same order as `emitted_function_names`. None means unknown line - we
    /// then synthesize line 1.
    emitted_function_lines: Vec<u32>,
    /// Metadata id currently assigned to the function being emitted, used
    /// to attach `!dbg !<n>` suffixes on the `define` line, `call`, and
    /// `ret` instructions. None outside any function or when DI is off.
    current_fn_dbg_md: Option<u32>,
    /// Metadata id for the !DILocation that's reused inside the current
    /// function. Re-emitted per function so the scope matches the DISubprogram.
    current_fn_loc_md: Option<u32>,
    /// Set of local IDs in the current function that are safe to stack-promote:
    /// fixed-size array literals that never escape (no pass-to-call, no return,
    /// no store-into-aggregate, no AddrOf, etc.).  Cleared and recomputed per
    /// function by `compute_stackable_locals`.
    stackable_locals: HashSet<u32>,
    /// Round 63: the function's exception-cleanup locals (each backed by a
    /// `%_N.excl` slot) and the function they were computed for.
    exc_cleanup_locals: Vec<(u32, MirType)>,
    exc_cleanup_fn: String,
    /// `@copy` struct locals that solely own their value (kryos_mir::copy_own):
    /// their scope-exit Drop frees the cloned heap fields.
    owned_copy_locals: HashSet<u32>,
    /// Struct locals loaded from a GLOBAL's heap box -> that box pointer, so a
    /// field store (`CUR.inner = ..`) writes the global, not a local copy.
    global_struct_ptrs: HashMap<u32, String>,
}

impl LlvmCodegen {
    /// Create a new emitter with the given options.
    pub fn new(options: EmitOptions) -> Self {
        Self {
            output: String::with_capacity(4096),
            free_tags_out: std::env::var("KRYOS_EMIT_FREE_TAGS").ok().filter(|v| !v.is_empty()),
            free_tag_next: 0,
            free_tag_table: Vec::new(),
            cur_emit_fn: String::new(),
            string_constants: HashMap::new(),
            temp_counter: 0,
            tuple_enum_drop_stack: Vec::new(),
            mapval_tuple_drops: Vec::new(),
            pending_arith: None,
            pending_neg_unsigned: None,
            string_counter: 0,
            options,
            needs_arc_runtime: false,
            local_types: HashMap::new(),
            func_param_types: HashMap::new(),
            func_ret_types: HashMap::new(),
            struct_defs: HashMap::new(),
            enum_defs: HashMap::new(),
            mutable_locals: HashSet::new(),
            value_types: HashMap::new(),
            copy_structs: HashSet::new(),
            next_is_mir_exc_check: false,
            module_can_throw: true,
            closure_cap_types: HashMap::new(),
            closure_user_sig: HashMap::new(),
            closure_mutated_slot: HashMap::new(),
            closure_struct_ptr_slot: HashMap::new(),
            closure_heap_addr_slots: HashMap::new(),
            closure_needs_lock: HashSet::new(),
            trait_vtables: HashMap::new(),
            func_sig_aggs: HashMap::new(),
            emitted_function_names: Vec::new(),
            emitted_function_lines: Vec::new(),
            current_fn_dbg_md: None,
            current_fn_loc_md: None,
            stackable_locals: HashSet::new(),
            exc_cleanup_locals: Vec::new(),
            exc_cleanup_fn: String::new(),
            owned_copy_locals: HashSet::new(),
            global_struct_ptrs: HashMap::new(),
        }
    }

    /// Returns `", !dbg !<n>"` if the current function has DI metadata
    /// attached, otherwise returns an empty string. Use as a suffix on
    /// every `call` and `ret` instruction inside a function with DI.
    ///
    /// Currently unused: with `emissionKind: LineTablesOnly` the verifier
    /// does not require per-instruction !dbg, so we keep this helper for
    /// future per-instruction DI emission without re-plumbing the codegen.
    #[allow(dead_code)]
    fn dbg_suffix(&self) -> String {
        match (self.options.debug_info, self.current_fn_loc_md) {
            (true, Some(n)) => format!(", !dbg !{}", n),
            _ => String::new(),
        }
    }

    /// If the MIR type is an aggregate (Struct or Tuple), return its LLVM type
    /// string. These types must be passed via byval/sret instead of by value
    /// to satisfy LLVM ABI rules (especially for named struct types).
    fn aggregate_llvm_ty(&self, ty: &MirType) -> Option<String> {
        match ty {
            MirType::Struct(name) => Some(format!("%{name}")),
            MirType::Tuple(elems) => {
                let parts: Vec<String> = elems.iter().map(mir_type_to_llvm).collect();
                Some(format!("{{ {} }}", parts.join(", ")))
            }
            _ => None,
        }
    }

    /// Aggregate ABI decision for a specific function's parameter.
    /// Struct/Tuple params always use the byval-pointer ABI
    /// (`aggregate_llvm_ty`). ENUM params additionally use it in
    /// spawn/coop-spawn wrapper functions: those are invoked ONLY through the
    /// runtime's uniform `[i64]` env (`kryos_spawn` passes each captured slot
    /// as one pointer-sized word), and `Instruction::Spawn` BOXES an enum
    /// capture to a heap pointer on the store side. Declaring the wrapper
    /// with an inline `{ i64, i64 }` aggregate param instead consumed two ABI
    /// slots and shifted every later argument -- the received tag+payload
    /// were garbage (wrong-arm dispatch, corrupted channel handles, hangs).
    /// Ordinary functions keep the inline-aggregate enum ABI unchanged.
    fn param_agg_ty(&self, func_name: &str, ty: &MirType) -> Option<String> {
        if let Some(agg) = self.aggregate_llvm_ty(ty) {
            return Some(agg);
        }
        if func_name.starts_with("__spawn_") || func_name.starts_with("__coopspawn_") {
            if let MirType::Enum(n) = ty {
                let max = self.enum_max_fields(n);
                return Some(self.enum_llvm_type(n, max));
            }
        }
        None
    }

    // -----------------------------------------------------------------------
    // Public entry point
    // -----------------------------------------------------------------------

    /// Emit LLVM IR for an entire MIR module. Returns the IR text.
    pub fn emit_module(&mut self, module: &MirModule) -> Result<String, CodegenError> {
        // Reset state.
        self.output.clear();
        self.string_constants.clear();
        self.temp_counter = 0;
        self.string_counter = 0;
        self.needs_arc_runtime = false;
        self.func_param_types.clear();
        self.func_ret_types.clear();
        self.func_sig_aggs.clear();
        self.struct_defs = module.struct_defs.clone();
        self.enum_defs = module.enum_defs.clone();
        self.copy_structs = module.copy_structs.clone();
        self.trait_vtables = module.trait_vtables.clone();

        // Pre-scan: collect string constants, detect ARC usage, record
        // function signatures, and collect closure capture types.
        self.closure_cap_types.clear();
        self.closure_user_sig.clear();
        self.closure_mutated_slot.clear();
        self.closure_struct_ptr_slot.clear();
        self.closure_heap_addr_slots.clear();
        self.closure_needs_lock.clear();
        self.module_can_throw = module_has_throw(&module.functions);
        for func in &module.functions {
            self.prescan_function(func);
            let param_types: Vec<String> = func
                .params
                .iter()
                .map(|p| self.sig_ty_to_llvm(&p.ty))
                .collect();
            self.func_param_types.insert(func.name.clone(), param_types);
            let ret_ty_str = self.sig_ty_to_llvm(&func.ret_ty);
            self.func_ret_types.insert(func.name.clone(), ret_ty_str);
            let ret_agg = self.aggregate_llvm_ty(&func.ret_ty);
            let param_aggs: Vec<Option<String>> = func
                .params
                .iter()
                .map(|p| self.aggregate_llvm_ty(&p.ty))
                .collect();
            self.func_sig_aggs
                .insert(func.name.clone(), (ret_agg, param_aggs));

            // Collect closure capture types for dropper generation.
            for bb in &func.blocks {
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
                        if !self.closure_cap_types.contains_key(func_name.as_str()) {
                            let cap_types: Vec<Option<MirType>> = captures
                                .iter()
                                .map(|cap| match cap {
                                    Operand::Local(id) => func
                                        .locals
                                        .iter()
                                        .find(|l| l.id == *id)
                                        .map(|l| l.ty.clone()),
                                    _ => None,
                                })
                                .collect();
                            self.closure_cap_types.insert(func_name.clone(), cap_types);
                        }
                        // Record the underlying function's user-visible call
                        // shape so we can emit a `{name}_env` thunk later.
                        if !self.closure_user_sig.contains_key(func_name.as_str()) {
                            if let Some(mf) = module.functions.iter().find(|f| f.name == *func_name) {
                                let user_params =
                                    mf.params.len().saturating_sub(captures.len());
                                let ret_ty_llvm = self.sig_ty_to_llvm(&mf.ret_ty);
                                self.closure_user_sig.insert(
                                    func_name.clone(),
                                    (user_params, ret_ty_llvm),
                                );
                                if let Some(slot) = mf.attributes.mutated_capture_slot {
                                    self.closure_mutated_slot.insert(func_name.clone(), slot);
                                }
                                if !mf.attributes.mutated_capture_ptr_slots.is_empty() {
                                    self.closure_struct_ptr_slot.insert(
                                        func_name.clone(),
                                        mf.attributes.mutated_capture_ptr_slots.clone(),
                                    );
                                }
                                if !mf.attributes.heap_capture_addr_slots.is_empty() {
                                    self.closure_heap_addr_slots.insert(
                                        func_name.clone(),
                                        mf.attributes.heap_capture_addr_slots.clone(),
                                    );
                                }
                                if mf.attributes.needs_capture_lock {
                                    self.closure_needs_lock.insert(func_name.clone());
                                }
                            }
                        }
                    }
                }
            }
        }

        // Module header.
        self.emit_header();

        // Named struct type declarations (must appear before any use).
        self.emit_struct_type_decls();

        // String constant globals.
        self.emit_string_globals();

        // ARC runtime declarations - always emit; some codegen paths use
        // ARC calls without going through ArcRetain/ArcRelease MIR.
        self.emit_arc_declarations();

        // External C function declarations used by builtins.
        self.emit_extern_declarations();

        // Functions.
        // Check if we need a main() wrapper: if MIR has a void-returning `main`,
        // rename it to `_kryos_main` and emit a C-compatible `main` wrapper.
        let has_void_main = module
            .functions
            .iter()
            .any(|f| f.name == "main" && f.ret_ty == MirType::Void);

        for func in &module.functions {
            if has_void_main && func.name == "main" {
                self.emit_function_as(func, "_kryos_main")?;
            } else {
                self.emit_function(func)?;
            }
        }

        // Emit dropper functions for closures with heap-typed captures.
        self.emit_closure_droppers();

        // Emit env-thunks so escaping closures can be invoked through a
        // uniform `(env, user_args...)` calling convention via CallIndirect.
        self.emit_closure_thunks();

        // Emit dyn-thunks for trait methods so VtableCall can dispatch via
        // an all-i64 indirect-call ABI regardless of whether the underlying
        // method uses byval/sret aggregate ABI.
        self.emit_vtable_thunks();

        // Emit type drop helpers for struct/enum types with heap-owning fields.
        // These enable array element drop to recursively clean up nested fields.
        self.emit_type_drop_helpers();
        self.emit_enum_dup_field_helpers();
        self.emit_arc_drop_helpers();
        self.emit_mapval_tuple_drops();

        // Emit C-compatible main() wrapper if needed.
        if has_void_main {
            self.emit_main_wrapper();
        }

        // Emit DWARF compile-unit + DIFile metadata if `-g` is enabled and
        // the target supports DWARF (ELF/Mach-O). Skipped on Windows COFF.
        // Matches the incremental path in `emit_footer_section`.
        if self.should_emit_dwarf() {
            self.emit_dwarf_anchor_fn();
            self.emit_dwarf_metadata();
        }

        {
            self.flush_free_tags();
            Ok(self.output.clone())
        }
    }

    /// Write the debug free-site table (KRYOS_EMIT_FREE_TAGS) if enabled.
    /// Called from both the whole-module and the incremental emission paths.
    pub fn flush_free_tags(&self) {
        if let Some(path) = &self.free_tags_out {
            let _ = std::fs::write(path, self.free_tag_table.join("
"));
        }
    }

    // -----------------------------------------------------------------------
    // Incremental (per-function) emission helpers
    // -----------------------------------------------------------------------

    /// Take the current output buffer, leaving an empty String in its place.
    /// Used by the incremental path to drain the buffer after each section.
    pub fn take_output(&mut self) -> String {
        std::mem::take(&mut self.output)
    }

    /// Prescan all functions and initialize state from the module header.
    /// Must be called before `emit_header_section` or `emit_one_function_inc`.
    pub fn prescan_all(&mut self, header: &MirModuleHeader, functions: &[MirFunction]) {
        self.output.clear();
        self.string_constants.clear();
        self.temp_counter = 0;
        self.string_counter = 0;
        self.needs_arc_runtime = false;
        self.func_param_types.clear();
        self.func_ret_types.clear();
        self.struct_defs = header.struct_defs.clone();
        self.enum_defs = header.enum_defs.clone();
        self.copy_structs = header.copy_structs.clone();
        self.trait_vtables = header.trait_vtables.clone();
        self.closure_cap_types.clear();
        self.closure_user_sig.clear();
        self.closure_mutated_slot.clear();
        self.closure_struct_ptr_slot.clear();
        self.closure_heap_addr_slots.clear();
        self.closure_needs_lock.clear();
        self.module_can_throw = module_has_throw(functions);

        for func in functions {
            self.prescan_function(func);
            // -g emits a kryos_trace_enter frame registration per function,
            // whose two `ptr` arguments are interned string globals. Those
            // interns happen while the FUNCTION body is emitted, which is
            // after emit_header_section() has already flushed
            // emit_string_globals() -- so the call referenced `@.str.N` that
            // was never defined and clang rejected the module with "use of
            // undefined value". Intern them here, during the prescan, so the
            // definitions land in the header like every other literal.
            // (`kryos build --release -g` was broken outright; the Windows
            // CodeView smoke job caught it.)
            if self.options.debug_info {
                let name = func.name.clone();
                self.intern_string(&name);
                let file = func.source_file.clone().unwrap_or_default();
                self.intern_string(&file);
            }
            let param_types: Vec<String> = func
                .params
                .iter()
                .map(|p| self.sig_ty_to_llvm(&p.ty))
                .collect();
            self.func_param_types.insert(func.name.clone(), param_types);
            let ret_ty_str = self.sig_ty_to_llvm(&func.ret_ty);
            self.func_ret_types.insert(func.name.clone(), ret_ty_str);
            let ret_agg = self.aggregate_llvm_ty(&func.ret_ty);
            let param_aggs: Vec<Option<String>> = func
                .params
                .iter()
                .map(|p| self.aggregate_llvm_ty(&p.ty))
                .collect();
            self.func_sig_aggs
                .insert(func.name.clone(), (ret_agg, param_aggs));

            for bb in &func.blocks {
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
                        if !self.closure_cap_types.contains_key(func_name.as_str()) {
                            let cap_types: Vec<Option<MirType>> = captures
                                .iter()
                                .map(|cap| match cap {
                                    Operand::Local(id) => func
                                        .locals
                                        .iter()
                                        .find(|l| l.id == *id)
                                        .map(|l| l.ty.clone()),
                                    _ => None,
                                })
                                .collect();
                            self.closure_cap_types.insert(func_name.clone(), cap_types);
                        }
                        if !self.closure_user_sig.contains_key(func_name.as_str()) {
                            if let Some(mf) = functions.iter().find(|f| f.name == *func_name) {
                                let user_params =
                                    mf.params.len().saturating_sub(captures.len());
                                let ret_ty_llvm = self.sig_ty_to_llvm(&mf.ret_ty);
                                self.closure_user_sig.insert(
                                    func_name.clone(),
                                    (user_params, ret_ty_llvm),
                                );
                                if let Some(slot) = mf.attributes.mutated_capture_slot {
                                    self.closure_mutated_slot.insert(func_name.clone(), slot);
                                }
                                if !mf.attributes.mutated_capture_ptr_slots.is_empty() {
                                    self.closure_struct_ptr_slot.insert(
                                        func_name.clone(),
                                        mf.attributes.mutated_capture_ptr_slots.clone(),
                                    );
                                }
                                if !mf.attributes.heap_capture_addr_slots.is_empty() {
                                    self.closure_heap_addr_slots.insert(
                                        func_name.clone(),
                                        mf.attributes.heap_capture_addr_slots.clone(),
                                    );
                                }
                                if mf.attributes.needs_capture_lock {
                                    self.closure_needs_lock.insert(func_name.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Emit the module-level preamble: target triple, data layout, string
    /// globals, ARC declarations, and extern C declarations. Call this once
    /// after `prescan_all`, before `emit_one_function_inc`.
    pub fn emit_header_section(&mut self) {
        self.emit_header();
        self.emit_struct_type_decls();
        self.emit_string_globals();
        // Always emit ARC declarations - some codegen paths (drop helpers,
        // aggregate dispatch) emit kryos_arc_release / kryos_arc_alloc_i64
        // calls without going through ArcRetain/ArcRelease MIR instructions,
        // so we cannot rely on `needs_arc_runtime` alone (was the root cause
        // of "undefined value '@kryos_arc_release'" linker errors).
        self.emit_arc_declarations();
        self.emit_extern_declarations();
    }

    /// Emit a single function in the incremental path. If `has_void_main` and
    /// the function is named `main`, it is emitted as `_kryos_main` instead.
    pub fn emit_one_function_inc(
        &mut self,
        func: &MirFunction,
        has_void_main: bool,
    ) -> Result<(), CodegenError> {
        if has_void_main && func.name == "main" {
            self.emit_function_as(func, "_kryos_main")
        } else {
            self.emit_function(func)
        }
    }

    /// Emit the module footer: closure droppers, type drop helpers, and the
    /// C-compatible `main` wrapper if `has_void_main`. Call once after all
    /// functions have been emitted via `emit_one_function_inc`.
    pub fn emit_footer_section(&mut self, has_void_main: bool) {
        self.emit_closure_droppers();
        self.emit_closure_thunks();
        self.emit_vtable_thunks();
        self.emit_type_drop_helpers();
        self.emit_enum_dup_field_helpers();
        self.emit_arc_drop_helpers();
        self.emit_mapval_tuple_drops();
        if has_void_main {
            self.emit_main_wrapper();
        }
        if self.should_emit_dwarf() {
            self.emit_dwarf_anchor_fn();
            self.emit_dwarf_metadata();
        }
    }

    /// Emit a minimal `!llvm.dbg.cu` compile unit and `!DIFile` pointing
    /// at the user's `.kry` source. This is the lightweight tier of
    /// DWARF support: addr2line resolves the source filename for backtraces,
    /// but per-function DISubprograms and per-instruction !dbg locations
    /// require MIR-level source span plumbing (tracked for v2.3).
    fn emit_dwarf_metadata(&mut self) {
        let source_path = match self.options.source_file_path.as_ref() {
            Some(p) => p.clone(),
            None => return,
        };
        // Split into directory and filename for DIFile.
        let path = std::path::Path::new(&source_path);
        let dir = path
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or(".")
            .replace('\\', "/");
        let file = path
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("<unknown>.kry");

        self.emit_blank();
        self.emit_line("; --- DWARF debug info ---");
        self.emit_line("!llvm.dbg.cu = !{!0}");
        self.emit_line("!llvm.module.flags = !{!2, !3}");
        self.emit_blank();

        // !0 = compile unit. Use LineTablesOnly so we avoid the
        // expansive "every instruction needs !dbg" requirement of
        // FullDebug while still producing usable .debug_line for
        // addr2line / debugger backtraces.
        self.emit_line(&format!(
            "!0 = distinct !DICompileUnit(language: DW_LANG_C99, file: !1, producer: \"kryos {}\", isOptimized: {}, runtimeVersion: 0, emissionKind: LineTablesOnly)",
            env!("CARGO_PKG_VERSION"),
            !matches!(self.options.opt_level, crate::OptLevel::O0),
        ));
        // !1 = file
        self.emit_line(&format!(
            "!1 = !DIFile(filename: \"{}\", directory: \"{}\")",
            file, dir,
        ));
        // !2, !3 = required module flags. Module-flag !2 selects between
        // DWARF and CodeView; both are recognised by clang, and the value
        // tag matches what clang itself emits when invoked with `-g` (DWARF
        // version 4 -> matches `clang -gdwarf-4`) or `-gcodeview` (CodeView
        // -> value 1, present-or-not). !3 stays at Debug Info Version 3 for
        // both formats; that's the LLVM metadata-schema version, not the
        // container format version.
        match self.debug_info_format() {
            DebugInfoFormat::CodeView => {
                self.emit_line("!2 = !{i32 2, !\"CodeView\", i32 1}");
            }
            DebugInfoFormat::Dwarf => {
                self.emit_line("!2 = !{i32 7, !\"Dwarf Version\", i32 4}");
            }
        }
        self.emit_line("!3 = !{i32 2, !\"Debug Info Version\", i32 3}");

        // !4 = empty subroutine type (void()). LineTablesOnly mode does
        // not require parameter types, so we use a single null-typed
        // signature shared across all DISubprograms.
        self.emit_line("!4 = !DISubroutineType(types: !5)");
        self.emit_line("!5 = !{null}");

        // !6 = DISubprogram anchor attached to @__kryos_dwarf_anchor.
        // Kept for back-compat: previously the only DISubprogram.
        self.emit_line(
            "!6 = distinct !DISubprogram(name: \"__kryos_dwarf_anchor\", linkageName: \"__kryos_dwarf_anchor\", scope: !1, file: !1, line: 1, type: !4, scopeLine: 1, spFlags: DISPFlagDefinition, unit: !0)",
        );
        // !8 = a single DILocation pointing at the start of the user
        // source so LLVM emits a real .debug_line program.
        self.emit_line("!8 = !DILocation(line: 1, column: 1, scope: !6)");

        // Per-function DISubprograms + DILocations. Metadata id layout is
        // synchronised with `emit_function_as`:
        //   per function k (0-indexed): subprogram_id = 200 + 2*k, loc_id = +1
        //   (base 200 clears the fixed TBAA nodes !100-!104)
        let fn_meta: Vec<(String, u32)> = self
            .emitted_function_names
            .iter()
            .cloned()
            .zip(self.emitted_function_lines.iter().copied())
            .collect();
        for (k, (name, line)) in fn_meta.iter().enumerate() {
            let sub_id = 200 + 2 * k as u32;
            let loc_id = sub_id + 1;
            self.emit_line(&format!(
                "!{sub_id} = distinct !DISubprogram(name: \"{name}\", linkageName: \"{name}\", scope: !1, file: !1, line: {line}, type: !4, scopeLine: {line}, spFlags: DISPFlagDefinition, unit: !0)",
            ));
            self.emit_line(&format!(
                "!{loc_id} = !DILocation(line: {line}, column: 1, scope: !{sub_id})",
            ));
        }
    }

    // -----------------------------------------------------------------------
    // Module header
    // -----------------------------------------------------------------------

    fn emit_struct_type_decls(&mut self) {
        if self.struct_defs.is_empty() {
            return;
        }
        // Clone so we can call the &self helper sig_ty_to_llvm while mapping.
        let defs: Vec<(String, Vec<(String, MirType)>)> = self
            .struct_defs
            .iter()
            .filter(|(n, _)| n.as_str() != "Map")
            .map(|(n, fields)| (n.clone(), fields.clone()))
            .collect();
        let mut decls: Vec<(String, String)> = defs
            .iter()
            .map(|(n, fields)| {
                // sig_ty_to_llvm (not the free mir_type_to_llvm) so an ENUM-typed
                // field gets its real aggregate type `{ i64, <payloads> }` rather
                // than the bare-i64 tag fallback. With bare i64, extracting the
                // field yielded an i64 that mismatched the enum aggregate it is
                // used as (the json/mcp AOT errors). Safe now that StoreField uses
                // a struct-indexed GEP (step 184) -- field offsets honour the real
                // (variable-size) layout.
                let parts: Vec<String> =
                    fields.iter().map(|(_, ty)| self.sig_ty_to_llvm(ty)).collect();
                let body = if parts.is_empty() {
                    "{ i8 }".to_string()
                } else {
                    format!("{{ {} }}", parts.join(", "))
                };
                (n.clone(), body)
            })
            .collect();
        decls.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, body) in decls {
            self.emit_line(&format!("%{name} = type {body}"));
        }
        self.emit_blank();
    }

    fn emit_header(&mut self) {
        self.emit_line("; ModuleID = 'kryos_module'");
        self.emit_line("source_filename = \"kryos_module\"");

        if let Some(ref triple) = self.options.target_triple {
            self.emit_line(&format!("target triple = \"{triple}\""));
        }
        if let Some(ref layout) = self.options.target_datalayout {
            self.emit_line(&format!("target datalayout = \"{layout}\""));
        }

        self.emit_blank();
    }

    // -----------------------------------------------------------------------
    // String constant globals
    // -----------------------------------------------------------------------

    fn emit_string_globals(&mut self) {
        if self.string_constants.is_empty() {
            return;
        }

        // Sort by name for deterministic output.
        let mut entries: Vec<(String, String)> = self
            .string_constants
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        entries.sort_by(|a, b| a.1.cmp(&b.1));

        for (content, name) in &entries {
            let escaped = llvm_escape_string(content);
            // +1 for the null terminator.
            let len = content.len() + 1;
            self.emit_line(&format!(
                "{name} = private unnamed_addr constant [{len} x i8] c\"{escaped}\\00\""
            ));
            // Static IMMORTAL KryosString header for this literal (leak fix):
            // previously every use of a string literal called kryos_string_new
            // (a fresh heap copy per evaluation -- literals in hot loops leaked
            // gigabytes). Layout matches #[repr(C)] KryosString
            // { len, cap, data, ref_count }. ref_count is a huge NEGATIVE
            // sentinel: kryos_string_free no-ops on rc <= 0, and unconditional
            // retains can increment for eons without ever reaching 0.
            let byte_len = content.len();
            self.emit_line(&format!(
                "{name}.hdr = private global {{ i64, i64, ptr, i64 }} {{ i64 {byte_len}, i64 {byte_len}, ptr {name}, i64 -4611686018427387904 }}"
            ));
        }
        self.emit_blank();
    }

    // -----------------------------------------------------------------------
    // ARC runtime declarations
    // -----------------------------------------------------------------------

    fn emit_arc_declarations(&mut self) {
        self.emit_line("; ARC runtime");
        self.emit_line("declare ptr @kryos_arc_alloc(i64, i64)");
        self.emit_line("declare ptr @calloc(i64, i64)");
        self.emit_line("declare ptr @kryos_calloc(i64, i64)");
        self.emit_line("declare void @kryos_free(ptr)");
        self.emit_line("declare void @kryos_arc_retain(ptr)");
        self.emit_line("declare void @kryos_arc_release(ptr)");
        self.emit_line("declare void @kryos_enum_box_release(ptr)");
        self.emit_line("declare void @kryos_arc_set_drop(ptr, ptr)");
        for thunk in kryos_mir::ir::ARC_PAYLOAD_DROP_FNS {
            self.emit_line(&format!("declare void @{thunk}(ptr)"));
        }
        self.emit_line("declare i64 @kryos_arc_alloc_i64(i64)");
        // Reassignment releases (leak fix): free the OLD value of a mutable
        // heap local when a new, DIFFERENT handle is stored over it.
        self.emit_line("declare i64 @kryos_string_release_if_ne(ptr, ptr)");
        self.emit_line("declare i64 @kryos_array_release_if_ne(ptr, ptr)");
        self.emit_line("declare i64 @kryos_array_typed_release_if_ne(ptr, ptr, i64)");
        self.emit_line("declare i64 @kryos_tuple_box_release_if_ne(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_map_release_if_ne(i64, i64)");
        self.emit_blank();
        // Saturating float->int cast intrinsics. Older clang auto-declared
        // known intrinsics when parsing textual IR; LLVM 22+ rejects a call
        // to an undeclared intrinsic ("use of undefined value") -- this broke
        // the f64->int cast path on macOS CI (Homebrew clang 22). Declaring
        // the full matrix is harmless: unused declares are legal IR.
        self.emit_line("; saturating fp->int cast intrinsics (explicit for LLVM 22+)");
        for dst in ["i8", "i16", "i32", "i64"] {
            self.emit_line(&format!(
                "declare {dst} @llvm.fptosi.sat.{dst}.f64(double)"
            ));
            self.emit_line(&format!(
                "declare {dst} @llvm.fptosi.sat.{dst}.f32(float)"
            ));
            // Unsigned counterpart: a float cast to an unsigned integer type
            // saturates into the UNSIGNED range (0..=U::MAX).
            self.emit_line(&format!(
                "declare {dst} @llvm.fptoui.sat.{dst}.f64(double)"
            ));
            self.emit_line(&format!(
                "declare {dst} @llvm.fptoui.sat.{dst}.f32(float)"
            ));
        }
        // Math intrinsics used by the float builtins (sqrt/pow/abs). Same
        // LLVM 22+ explicit-declaration requirement as the sat casts above.
        self.emit_line("declare double @llvm.sqrt.f64(double)");
        self.emit_line("declare double @llvm.pow.f64(double, double)");
        self.emit_line("declare double @llvm.fabs.f64(double)");
        // min/max builtins on floats lower to these NaN-avoiding intrinsics.
        // They were USED but never declared, so `clang`-compiled .ll on macOS
        // failed with "use of undefined value '@llvm.maxnum.f64'". The Windows
        // toolchain happened to tolerate the omission; macOS did not.
        self.emit_line("declare double @llvm.minnum.f64(double, double)");
        self.emit_line("declare double @llvm.maxnum.f64(double, double)");
        for sg in ["s", "u"] {
            for nm in ["add", "sub", "mul"] {
                for w in ["i8", "i16", "i32", "i64"] {
                    self.emit_line(&format!("declare {{{w}, i1}} @llvm.{sg}{nm}.with.overflow.{w}({w}, {w})"));
                }
            }
        }
        self.emit_blank();
    }

    // -----------------------------------------------------------------------
    // External C function declarations
    // -----------------------------------------------------------------------

    fn emit_extern_declarations(&mut self) {
        self.emit_line("; External C functions (used by Kryos builtins)");
        self.emit_line("declare i32 @puts(ptr)");
        self.emit_line("declare i32 @printf(ptr, ...)");
        // libc exit declaration - suppressed when the program defines its
        // own `fn exit` (the std::process stdlib does), because the
        // user's `define internal void @exit(i32)` would otherwise clash
        // with this external declare AND with the libc-exported `exit`
        // at link time. The user's exit is reachable from the "exit"
        // builtin call site through user-shadow detection.
        if !self.func_param_types.contains_key("exit") {
            self.emit_line("declare void @exit(i32)");
        }
        self.emit_line("declare i32 @fputs(ptr, ptr)");
        self.emit_line("declare i32 @fputc(i32, ptr)");
        self.emit_line("declare ptr @malloc(i64)");
        self.emit_line("declare void @free(ptr)");
        self.emit_line("declare ptr @realloc(ptr, i64)");
        if self.is_windows_target() {
            self.emit_line("declare ptr @__acrt_iob_func(i32)");
        } else {
            self.emit_line("@stderr = external global ptr");
        }
        self.emit_blank();
        self.emit_line("; Kryos runtime functions");
        self.emit_line("declare ptr @kryos_string_new(ptr, i64)");
        self.emit_line("declare ptr @kryos_string_concat(ptr, ptr)");
        self.emit_line("declare i64 @kryos_string_len(ptr)");
        self.emit_line("declare i1 @kryos_string_eq(ptr, ptr)");
        self.emit_line("declare ptr @kryos_string_slice(ptr, i64, i64)");
        self.emit_line("declare i64 @kryos_string_find(ptr, ptr)");
        self.emit_line("declare void @kryos_string_free(ptr)");
        self.emit_line("declare ptr @kryos_array_new(i64, i64)");
        self.emit_line("declare void @kryos_array_push(ptr, i64)");
        self.emit_line("declare i64 @kryos_builtin_pop(i64)");
        self.emit_line("declare i64 @kryos_array_get(ptr, i64)");
        // Cold panic helpers for the inlined array-read fast path.
        self.emit_line("declare void @kryos_array_oob_panic(i64, i64)");
        self.emit_line("declare void @kryos_array_null_panic()");
        self.emit_line("declare void @kryos_array_set(ptr, i64, i64)");
        self.emit_line("declare i64 @kryos_array_len(ptr)");
        self.emit_line("declare void @kryos_array_free(ptr)");
        self.emit_line("declare ptr @kryos_array_concat(ptr, ptr)");
        self.emit_line("declare ptr @kryos_array_concat_owned(ptr, ptr, i64)");
        self.emit_line("; Map runtime");
        self.emit_line("declare i64 @kryos_map_new()");
        self.emit_line("declare void @kryos_map_insert(i64, i64, i64)");
        self.emit_line("declare void @kryos_map_insert_str(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_map_get(i64, i64)");
        self.emit_line("declare i64 @kryos_map_get_str(i64, i64)");
        self.emit_line("declare i64 @kryos_map_len(i64)");
        self.emit_line("declare void @kryos_map_free(i64)");
        self.emit_line("declare void @kryos_map_free_typed(i64, i64, i64, i64)");
        self.emit_line("declare void @kryos_map_free_with(i64, i64, ptr)");
        self.emit_line("declare void @kryos_map_free_tuple_values(i64, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_map_clone(i64)");
        self.emit_line("declare i64 @kryos_map_snapshot(i64, i64, i64)");
        self.emit_line("declare ptr @kryos_string_clone(ptr)");
        self.emit_line("declare ptr @kryos_array_clone(ptr)");
        self.emit_line("; Builtin runtime");
        self.emit_line("declare i64 @kryos_builtin_len(i64)");
        self.emit_line("declare i64 @kryos_builtin_to_string(i64)");
        self.emit_line("declare i64 @kryos_builtin_trim(i64)");
        self.emit_line("declare i64 @kryos_builtin_trim_start(i64)");
        self.emit_line("declare i64 @kryos_builtin_trim_end(i64)");
        self.emit_line("declare i64 @kryos_builtin_to_upper(i64)");
        self.emit_line("declare i64 @kryos_builtin_to_lower(i64)");
        self.emit_line("declare i64 @kryos_builtin_index_of(i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_contains(i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_starts_with(i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_ends_with(i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_replace(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_split(i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_join(i64, i64)");
        self.emit_line("declare void @kryos_builtin_sort(i64)");
        self.emit_line("declare void @kryos_builtin_sort_str(i64)");
        self.emit_line("declare void @kryos_builtin_sort_f64(i64)");
        self.emit_line("declare void @kryos_builtin_sort_u64(i64)");
        self.emit_line("declare void @kryos_builtin_reverse(i64)");
        self.emit_line("declare i64 @kryos_builtin_file_read(i64)");
        self.emit_line("declare void @kryos_builtin_file_write(i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_file_append(i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_file_exists(i64)");
        self.emit_line("declare i64 @kryos_builtin_env_get(i64)");
        self.emit_line("declare void @kryos_builtin_exit(i64)");
        self.emit_line("declare void @kryos_builtin_abort()");
        self.emit_line("declare i64 @kryos_builtin_args()");
        self.emit_line("declare i64 @kryos_builtin_read_line()");
        self.emit_line("declare i64 @kryos_builtin_http_get(i64)");
        self.emit_line("declare i64 @kryos_http_request_ks(i64, i64, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_parse_int(i64)");
        self.emit_line("declare i64 @kryos_builtin_parse_float(i64)");
        self.emit_line("declare i64 @kryos_builtin_type_of(i64)");
        self.emit_line("declare i64 @kryos_builtin_assert(i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_assert_eq(i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_panic(i64)");
        self.emit_line("declare i64 @kryos_builtin_char_code(i64)");
        self.emit_line("declare i64 @kryos_builtin_char_from(i64)");
        self.emit_line("declare i64 @kryos_builtin_substr(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_time_now()");
        self.emit_line("declare i64 @kryos_builtin_int(i64)");
        self.emit_line("declare i64 @kryos_builtin_float(i64)");
        self.emit_line("declare i64 @kryos_builtin_string_clone(i64)");
        self.emit_line("declare i64 @kryos_builtin_array_clone(i64)");
        self.emit_line("declare i64 @kryos_ipow(i64, i64)");
        self.emit_line("declare double @kryos_fpow(double, double)");
        self.emit_line("declare double @kryos_fmod(double, double)");
        // C math functions (used by sqrt, floor, ceil, sin, cos, etc. builtins).
        // Suppressed per-name when the program DEFINES a function of that name - 
        // std::math provides pure-Kryos `floor`/`ceil`/`round`/`sqrt`/`sin`/...
        // and a `declare double @floor` (external) clashes with the user's
        // `define internal double @floor` ("invalid redefinition"). Same pattern
        // as the libc `exit` declaration above. The std::math implementations are
        // self-contained (Newton/Taylor), so they never need the libm symbol.
        for libm in [
            "sqrt", "floor", "ceil", "round", "sin", "cos", "tan", "log", "log2", "log10",
            "fabs",
        ] {
            if !self.func_param_types.contains_key(libm) {
                self.emit_line(&format!("declare double @{libm}(double)"));
            }
        }
        self.emit_line("declare i64 @kryos_i64_to_string(i64)");
        self.emit_line("declare i64 @kryos_u64_to_string(i64)");
        self.emit_line("declare i64 @kryos_f64_to_string(double)");
        self.emit_line("declare i64 @kryos_bool_to_string(i64)");
        // Channel runtime
        self.emit_line("declare i64 @kryos_chan_new_i64()");
        self.emit_line("declare i64 @kryos_chan_send_i64(i64, i64)");
        self.emit_line("declare i64 @kryos_chan_recv_i64(i64)");
        self.emit_line("declare i64 @kryos_chan_try_recv_status_i64(i64)");
        self.emit_line("declare i64 @kryos_chan_last_recv_i64()");
        self.emit_line("declare i64 @kryos_chan_is_closed_i64(i64)");
        // Print runtime (for KryosString handles)
        self.emit_line("declare void @kryos_println_str(ptr)");
        self.emit_line("declare void @kryos_print_str(ptr)");
        self.emit_line("declare void @kryos_eprintln_str(ptr)");
        // Spawn runtime
        self.emit_line("declare i64 @kryos_spawn(i64, ptr, i64)");
        self.emit_line("declare void @kryos_spawn_wait_all()");
        self.emit_line("declare void @kryos_actor_wait_all()");
        self.emit_line("declare void @kryos_sleep(i64)");
        // Cooperative async executor (real interleaving via await/yield).
        self.emit_line("declare i64 @kryos_coop_spawn(i64, ptr, i64)");
        self.emit_line("declare void @kryos_coop_yield()");
        self.emit_line("declare void @kryos_coop_run()");
        self.emit_line("declare void @kryos_coop_reset()");
        self.emit_line("declare void @kryos_coop_record(ptr)");
        self.emit_line("declare ptr @kryos_coop_order()");
        // Actor runtime
        self.emit_line("declare i64 @kryos_actor_spawn_i64(i64, i64)");
        self.emit_line("declare i64 @kryos_actor_send_i64(i64, i64)");
        self.emit_line("declare i64 @kryos_actor_recv_i64()");
        self.emit_line("declare i64 @kryos_actor_lock_i64(i64)");
        self.emit_line("declare i64 @kryos_actor_unlock_i64(i64)");
        self.emit_line("declare i64 @kryos_actor_report_exception(i64, i64)");
        // Tensor runtime
        self.emit_line("declare i64 @kryos_tensor_zeros(ptr, i64)");
        self.emit_line("declare i64 @kryos_tensor_ones(ptr, i64)");
        self.emit_line("declare i64 @kryos_tensor_rand(ptr, i64)");
        self.emit_line("declare i64 @kryos_tensor_randn(ptr, i64)");
        self.emit_line("declare i64 @kryos_tensor_from_data(ptr, i64, ptr, i64)");
        self.emit_line("declare i64 @kryos_tensor_eye(i64)");
        self.emit_line("declare i64 @kryos_tensor_arange(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_ndim(i64)");
        self.emit_line("declare i64 @kryos_tensor_numel(i64)");
        self.emit_line("declare i64 @kryos_tensor_shape_dim(i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_get(i64, i64)");
        self.emit_line("declare void @kryos_tensor_set(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_add(i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_sub(i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_mul(i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_div(i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_pow(i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_scale(i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_exp(i64)");
        self.emit_line("declare i64 @kryos_tensor_log(i64)");
        self.emit_line("declare i64 @kryos_tensor_sqrt(i64)");
        self.emit_line("declare i64 @kryos_tensor_tanh(i64)");
        self.emit_line("declare i64 @kryos_tensor_sigmoid(i64)");
        self.emit_line("declare i64 @kryos_tensor_relu(i64)");
        self.emit_line("declare i64 @kryos_tensor_neg(i64)");
        self.emit_line("declare i64 @kryos_tensor_sum(i64)");
        self.emit_line("declare i64 @kryos_tensor_mean(i64)");
        self.emit_line("declare i64 @kryos_tensor_max(i64)");
        self.emit_line("declare i64 @kryos_tensor_min(i64)");
        self.emit_line("declare i64 @kryos_tensor_argmax(i64)");
        self.emit_line("declare i64 @kryos_tensor_argmin(i64)");
        self.emit_line("declare i64 @kryos_tensor_matmul(i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_transpose(i64)");
        self.emit_line("declare i64 @kryos_tensor_reshape(i64, ptr, i64)");
        self.emit_line("declare i64 @kryos_tensor_flatten(i64)");
        self.emit_line("declare i64 @kryos_tensor_softmax(i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_cross_entropy(i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_mse_loss(i64, i64)");
        self.emit_line("declare i64 @kryos_tensor_to_string(i64)");
        self.emit_line("declare void @kryos_tensor_free(i64)");
        // Process management (stdlib-native)
        self.emit_line("declare i64 @kryos_env_get(ptr, i64, ptr, i64)");
        self.emit_line("declare void @kryos_process_exit(i32)");
        self.emit_line("declare i64 @kryos_process_exec(ptr, i64, ptr, i64)");
        self.emit_line("declare i64 @kryos_process_exec_simple(ptr, i64)");
        self.emit_line("declare i64 @kryos_process_argc()");
        self.emit_line("declare i64 @kryos_process_argv(i64)");
        // Filesystem (stdlib-native)
        self.emit_line("declare i32 @kryos_path_exists(ptr, i64)");
        self.emit_line("declare i32 @kryos_dir_create(ptr, i64)");
        self.emit_line("declare i32 @kryos_file_remove(ptr, i64)");
        self.emit_line("declare i32 @kryos_fs_rename(ptr, i64, ptr, i64)");
        self.emit_line("declare i64 @kryos_dir_list(ptr, i64, ptr, i64)");
        self.emit_line("declare i64 @kryos_dir_walk(ptr, i64, ptr, i64)");
        // File I/O (stdlib-native)
        self.emit_line("declare i64 @kryos_file_open(ptr, i64, i8)");
        self.emit_line("declare i64 @kryos_file_read(i64, ptr, i64)");
        self.emit_line("declare i64 @kryos_file_write(i64, ptr, i64)");
        self.emit_line("declare i32 @kryos_file_close(i64)");
        self.emit_line("declare i64 @kryos_stderr_write(ptr, i64)");
        // TCP / TLS / PostgreSQL (handle-ABI: i64 in, i64 out)
        self.emit_line("declare i64 @kryos_tcp_connect_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_tcp_bind_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_tcp_accept(i64)");
        self.emit_line("declare i64 @kryos_tcp_send_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_tcp_recv_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_socket_close_ks(i64)");
        self.emit_line("declare i64 @kryos_tcp_set_nonblocking(i64, i64)");
        self.emit_line("declare i64 @kryos_tcp_try_accept(i64)");
        self.emit_line("declare i64 @kryos_tcp_try_recv_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_tls_server_config_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_tls_accept(i64, i64)");
        self.emit_line("declare i64 @kryos_tls_send_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_tls_recv_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_tls_close_ks(i64)");
        self.emit_line("declare i64 @kryos_pg_connect_ks(i64)");
        self.emit_line("declare i64 @kryos_pg_exec_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_pg_query_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_pg_close_ks(i64)");
        // Unix domain sockets (v2.0)
        self.emit_line("declare i64 @kryos_uds_connect_ks(i64)");
        self.emit_line("declare i64 @kryos_uds_bind_ks(i64)");
        self.emit_line("declare i64 @kryos_uds_accept(i64)");
        self.emit_line("declare i64 @kryos_uds_send_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_uds_recv_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_uds_close(i64)");
        // WebSocket (RFC 6455) helpers (v2.0)
        self.emit_line("declare i64 @kryos_ws_accept_key_ks(i64)");
        self.emit_line("declare i64 @kryos_ws_encode_text_ks(i64)");
        self.emit_line("declare i64 @kryos_ws_encode_binary_ks(i64)");
        self.emit_line("declare i64 @kryos_ws_encode_close(i64)");
        self.emit_line("declare i64 @kryos_ws_encode_ping_ks(i64)");
        self.emit_line("declare i64 @kryos_ws_encode_pong_ks(i64)");
        self.emit_line("declare i64 @kryos_ws_unmask_ks(i64, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_ws_read_frame_ks(i64)");
        // JSON / Crypto / Regex / Time (handle ABI)
        self.emit_line("declare i64 @kryos_json_parse(i64)");
        self.emit_line("declare i64 @kryos_json_stringify(i64)");
        self.emit_line("declare i64 @kryos_json_get(i64, i64)");
        self.emit_line("declare i64 @kryos_json_get_index(i64, i64)");
        self.emit_line("declare i64 @kryos_json_to_str(i64)");
        self.emit_line("declare i64 @kryos_json_to_int(i64)");
        self.emit_line("declare double @kryos_json_to_float(i64)");
        self.emit_line("declare i64 @kryos_json_is_null(i64)");
        self.emit_line("declare i64 @kryos_json_length(i64)");
        self.emit_line("declare i64 @kryos_json_type(i64)");
        self.emit_line("declare i64 @kryos_json_string(i64)");
        self.emit_line("declare i64 @kryos_json_number(double)");
        self.emit_line("declare i64 @kryos_json_bool(i64)");
        self.emit_line("declare i64 @kryos_json_null()");
        self.emit_line("declare i64 @kryos_json_object(i64, i64)");
        self.emit_line("declare i64 @kryos_json_array(i64)");
        self.emit_line("declare i64 @kryos_sha256_ks(i64)");
        self.emit_line("declare i64 @kryos_sha512_ks(i64)");
        self.emit_line("declare i64 @kryos_hmac_sha256_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_ed25519_generate_ks()");
        self.emit_line("declare i64 @kryos_ed25519_public_ks(i64)");
        self.emit_line("declare i64 @kryos_ed25519_sign_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_ed25519_verify_ks(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_pbkdf2_sha256_ks(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_hex_to_b64url_ks(i64)");
        self.emit_line("declare i64 @kryos_b64url_to_hex_ks(i64)");
        self.emit_line("declare i64 @kryos_sha1_hex_ks(i64)");
        self.emit_line("declare i64 @kryos_sha1_base64_ks(i64)");
        self.emit_line("declare i64 @kryos_base64_encode_ks(i64)");
        self.emit_line("declare i64 @kryos_base64_decode_ks(i64)");
        self.emit_line("declare i64 @kryos_random_bytes_ks(i64)");
        self.emit_line("declare i64 @kryos_chr_ks(i64)");
        self.emit_line("declare i64 @kryos_byte_at_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_time_now_secs()");
        self.emit_line("declare i64 @kryos_time_now_millis()");
        self.emit_line("declare void @kryos_time_sleep_millis(i64)");
        self.emit_line("declare void @kryos_sleep_ms(i64)");
        // f64<->i64 bit reinterpret (i64-arg / f64-return form; the f64-arg
        // form is unused from Kryos because f64 args across the extern ABI
        // land in the wrong register -- stdlib does f64->bits array-side).
        self.emit_line("declare double @kryos_f64_from_bits(i64)");
        self.emit_line("declare i64 @kryos_regex_new_ks(i64)");
        self.emit_line("declare i64 @kryos_regex_is_match_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_mutex_new()");
        self.emit_line("declare void @kryos_mutex_lock(i64)");
        self.emit_line("declare void @kryos_mutex_unlock(i64)");
        self.emit_line("declare void @kryos_mutex_drop(i64)");
        // Self-reentry-detecting wrapper used ONLY by the closure-call
        // serialization lock this backend's thunk emitter inserts (LEDGER
        // item 7b / item 11(a) reentrancy fix) -- see
        // kryos-stdlib-native/src/sync_prims.rs. Fails loudly via
        // kryos_panic on same-thread self-reentry instead of spinning
        // forever. Deliberately separate from kryos_mutex_lock/unlock
        // above, which keep their normal non-reentrant (silently
        // deadlocks on purpose) contract for user-facing std::sync::Mutex.
        self.emit_line("declare void @kryos_closure_lock_acquire(i64)");
        self.emit_line("declare void @kryos_closure_lock_release(i64)");
        self.emit_line("; Low-level FFI helpers (v2.3.4) - pointers carried as i64 in IR.");
        self.emit_line("declare i64 @kryos_str_to_ptr(i64)");
        self.emit_line("declare i64 @kryos_arr_to_ptr(i64)");
        self.emit_line("declare i64 @kryos_buf_to_str(i64, i64)");
        self.emit_line("declare i64 @kryos_alloc_bytes(i64)");
        self.emit_line("declare void @kryos_free_bytes(i64, i64)");
        self.emit_line("declare i64 @kryos_ptr_byte_at(i64, i64)");
        self.emit_line("declare void @kryos_ptr_set_byte(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_ptr_read_i64(i64, i64)");
        self.emit_line("declare void @kryos_ptr_write_i64(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_handle_to_str(i64)");
        self.emit_line("; Exception runtime (used by try/catch)");
        self.emit_line("declare void @kryos_exception_throw(i64)");
        self.emit_line("declare i64 @kryos_exception_check()");
        self.emit_line("declare i64 @kryos_exception_take()");
        self.emit_line("declare void @kryos_exception_report_uncaught_if_pending()");
        self.emit_line("declare i64 @kryos_budget_push(i64, i64)");
        self.emit_line("declare void @kryos_budget_pop_to(i64)");
        self.emit_line("declare i64 @kryos_budget_active()");
        self.emit_line("declare i64 @kryos_budget_try_call()");
        self.emit_line("declare i64 @kryos_budget_charge_tokens(i64)");
        self.emit_line("declare i64 @kryos_budget_remaining_tokens()");
        self.emit_line("declare i64 @kryos_budget_remaining_calls()");
        self.emit_line("declare i64 @kryos_budget_push_usd(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_budget_frame_push(i64, i64, i64)");
        self.emit_line("declare void @kryos_budget_frame_pop(i64)");
        self.emit_line("declare i64 @kryos_budget_charge_usd_micros(i64)");
        self.emit_line("declare i64 @kryos_budget_remaining_usd_micros()");
        self.emit_line("declare i64 @kryos_string_compare(ptr, ptr)");
        // ---------------------------------------------------------------
        // Auto-generated runtime symbol declarations (Class A' fix).
        //
        // Mirrors every `pub (unsafe)? extern "C" fn kryos_*` exported by
        // `kryos-rt` and `kryos-stdlib-native`. The Cranelift JIT resolves
        // these symbols dynamically through its symbol map (`jit.rs`); the
        // LLVM AOT path needs explicit `declare` lines so clang knows the
        // signature when it links the emitted IR against the staticlibs.
        //
        // Generator: tests/parity/gen_decls.py. Regenerate when adding new
        // runtime exports.
        self.emit_line("; Auto-generated runtime symbol declarations (M3 Class A')");
        self.emit_line("declare i64 @kryos_actor_id_of_state(i64)");
        self.emit_line("declare i32 @kryos_actor_lock(i64)");
        self.emit_line("declare i32 @kryos_actor_recv(ptr, i64)");
        self.emit_line("declare i64 @kryos_actor_recv_timeout_i64(i64)");
        self.emit_line("declare i32 @kryos_actor_send(i64, ptr, i64)");
        self.emit_line("declare void @kryos_actor_spawn(i64)");
        self.emit_line("declare i32 @kryos_actor_unlock(i64)");
        self.emit_line("declare void @kryos_alert_ks(i64)");
        self.emit_line("declare ptr @kryos_alloc(i64, i64)");
        self.emit_line("declare i64 @kryos_arc_ref_count(ptr)");
        self.emit_line("declare void @kryos_arc_release_i64(i64)");
        self.emit_line("declare void @kryos_arc_retain_i64(i64)");
        self.emit_line("declare i64 @kryos_fn_retain(i64)");
        self.emit_line("declare i64 @kryos_fn_release_if_ne(i64, i64)");
        self.emit_line("declare void @kryos_arc_set_drop_i64(i64, i64)");
        self.emit_line("declare void @kryos_dyn_drop(ptr)");
        self.emit_line("declare ptr @kryos_array_retain(ptr)");
        self.emit_line("declare i64 @kryos_struct_release_shared(ptr)");
        self.emit_line("declare void @kryos_drop_call(ptr, ptr)");
        // Read-only zero image an unboxed aggregate loads from when its box
        // pointer is null (a map read of a missing key returns 0).
        self.emit_line("@__kryos_zero_box = internal constant [2048 x i64] zeroinitializer");
        self.emit_line("declare ptr @kryos_struct_retain(ptr)");
        self.emit_line("declare ptr @kryos_string_retain(ptr)");
        self.emit_line("declare i64 @kryos_string_retain_opt(ptr)");
        self.emit_line("declare i64 @kryos_diag_site(i64)");
        self.emit_line("declare i64 @kryos_array_retain_opt(ptr)");
        self.emit_line("declare ptr @kryos_array_dup(ptr, i64)");
        self.emit_line("declare i64 @kryos_array_contains(ptr, i64)");
        self.emit_line("declare i64 @kryos_array_contains_str(ptr, i64)");
        self.emit_line("declare i64 @kryos_array_contains_f64(ptr, i64)");
        self.emit_line("declare i64 @kryos_map_retain_opt(i64)");
        self.emit_line("declare i64 @kryos_map_retain(i64)");
        self.emit_line("declare i64 @kryos_async_current_task()");
        self.emit_line("declare i64 @kryos_async_park_current()");
        self.emit_line("declare void @kryos_async_run()");
        self.emit_line("declare void @kryos_async_set_result(i64)");
        self.emit_line("declare void @kryos_async_spawn(i64)");
        self.emit_line("declare i64 @kryos_async_take_result()");
        self.emit_line("declare void @kryos_async_wake(i64)");
        self.emit_line("declare void @kryos_async_yield_now()");
        self.emit_line("declare void @kryos_buf_free(i64)");
        self.emit_line("declare i64 @kryos_buf_is_live(i64)");
        self.emit_line("declare i64 @kryos_buf_take_str(i64)");
        self.emit_line("declare i64 @kryos_buf_append_live(i64, i64)");
        self.emit_line("declare i64 @kryos_buf_len_live(i64)");
        self.emit_line("declare i64 @kryos_buf_get_byte(i64, i64)");
        self.emit_line("declare i64 @kryos_buf_len(i64)");
        self.emit_line("declare i64 @kryos_buf_contents_to_str(i64)");
        self.emit_line("declare i64 @kryos_buf_new(i64)");
        self.emit_line("declare void @kryos_buf_patch_i32_le(i64, i64, i64)");
        self.emit_line("declare void @kryos_buf_patch_i64_le(i64, i64, i64)");
        self.emit_line("declare void @kryos_buf_set_byte(i64, i64, i64)");
        self.emit_line("declare void @kryos_buf_write_byte(i64, i64)");
        self.emit_line("declare void @kryos_buf_write_bytes(i64, i64, i64)");
        self.emit_line("declare void @kryos_buf_write_i16_le(i64, i64)");
        self.emit_line("declare void @kryos_buf_write_i32_le(i64, i64)");
        self.emit_line("declare void @kryos_buf_write_i64_le(i64, i64)");
        self.emit_line("declare void @kryos_buf_write_str(i64, i64)");
        self.emit_line("declare i64 @kryos_buf_write_to_file(i64, i64)");
        self.emit_line("declare void @kryos_buf_write_zeros(i64, i64)");
        self.emit_line("declare i64 @kryos_builtin_abs(i64)");
        self.emit_line("declare double @kryos_builtin_abs_f(double)");
        self.emit_line("declare double @kryos_builtin_ceil(double)");
        self.emit_line("declare double @kryos_builtin_cos(double)");
        self.emit_line("declare i64 @kryos_builtin_create_dir(i64)");
        self.emit_line("declare i64 @kryos_builtin_file_size(i64)");
        self.emit_line("declare i64 @kryos_builtin_float_from_float(double)");
        self.emit_line("declare double @kryos_builtin_floor(double)");
        self.emit_line("declare i64 @kryos_builtin_int_from_float(double)");
        self.emit_line("declare double @kryos_builtin_log(double)");
        self.emit_line("declare double @kryos_builtin_log10(double)");
        self.emit_line("declare double @kryos_builtin_log2(double)");
        self.emit_line("declare i64 @kryos_builtin_max(i64, i64)");
        self.emit_line("declare double @kryos_builtin_max_f(double, double)");
        self.emit_line("declare i64 @kryos_builtin_min(i64, i64)");
        self.emit_line("declare double @kryos_builtin_min_f(double, double)");
        self.emit_line("declare double @kryos_builtin_pow(double, double)");
        self.emit_line("declare i64 @kryos_builtin_push(i64, i64)");
        self.emit_line("declare double @kryos_builtin_sin(double)");
        self.emit_line("declare double @kryos_builtin_sqrt(double)");
        self.emit_line("declare double @kryos_builtin_tan(double)");
        self.emit_line("declare void @kryos_canvas_clear_ks(i64)");
        self.emit_line("declare void @kryos_canvas_fill_rect_ks(i64, i64, i64, i64, i64, i64)");
        self.emit_line("declare ptr @kryos_chan_clone(ptr)");
        self.emit_line("declare void @kryos_chan_close(ptr)");
        self.emit_line("declare void @kryos_chan_close_i64(i64)");
        self.emit_line("declare void @kryos_chan_drop(ptr)");
        self.emit_line("declare void @kryos_chan_drop_i64(i64)");
        self.emit_line("declare i32 @kryos_chan_is_closed(ptr)");
        self.emit_line("declare ptr @kryos_chan_new(i64)");
        self.emit_line("declare i32 @kryos_chan_recv(ptr, ptr, i64)");
        self.emit_line("declare i64 @kryos_chan_recv_timeout_i64(i64, i64)");
        self.emit_line("declare i32 @kryos_chan_send(ptr, ptr, i64)");
        self.emit_line("declare i32 @kryos_chan_try_recv(ptr, ptr, i64)");
        self.emit_line("declare void @kryos_check_div_zero_f64(double)");
        self.emit_line("declare void @kryos_check_div_zero_i64(i64)");
        self.emit_line("declare void @kryos_check_sdiv_i64(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_int_arith(i64, i64, i64, i64, i64)");
        self.emit_line("declare void @kryos_overflow_panic(i64, i64, i64) noreturn cold");
        self.emit_line("declare void @kryos_null_fn_panic() noreturn cold");
        self.emit_line("declare i64 @kryos_shared_check(i64)");
        self.emit_line("declare i64 @kryos_checked_add_i64(i64, i64)");
        self.emit_line("declare i64 @kryos_checked_mul_i64(i64, i64)");
        self.emit_line("declare i64 @kryos_checked_sub_i64(i64, i64)");
        self.emit_line("declare i32 @kryos_db_close(i64)");
        self.emit_line("declare i32 @kryos_db_col_count(i64)");
        self.emit_line("declare i64 @kryos_db_col_int(i64, i32)");
        self.emit_line("declare i32 @kryos_db_col_is_null(i64, i32)");
        self.emit_line("declare i64 @kryos_db_col_text_len(i64, i32)");
        self.emit_line("declare i64 @kryos_db_exec(i64, ptr, i64)");
        self.emit_line("declare i32 @kryos_db_finalize(i64)");
        self.emit_line("declare i64 @kryos_db_open(ptr, i64)");
        self.emit_line("declare i64 @kryos_db_open_memory()");
        self.emit_line("declare i64 @kryos_db_prepare(i64, ptr, i64)");
        self.emit_line("declare i32 @kryos_db_step(i64)");
        self.emit_line("declare void @kryos_dealloc(ptr, i64, i64)");
        self.emit_line("declare i64 @kryos_dom_get_value_ks(i64)");
        self.emit_line("declare void @kryos_dom_set_text_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_env_args_count()");
        self.emit_line("declare ptr @kryos_env_cwd()");
        self.emit_line("declare ptr @kryos_env_home()");
        self.emit_line("declare ptr @kryos_env_platform()");
        self.emit_line("declare i32 @kryos_env_set(ptr, ptr)");
        self.emit_line("declare i32 @kryos_env_unset(ptr)");
        self.emit_line("declare i64 @kryos_fetch_text_ks(i64)");
        self.emit_line("declare i64 @kryos_ffi_cstr(ptr)");
        self.emit_line("declare void @kryos_ffi_dlcallv_3f32(i64, i64, i64, i64)");
        self.emit_line("declare void @kryos_ffi_dlcallv_4f(i64, double, double, double, double)");
        self.emit_line("declare void @kryos_ffi_dlcallv_4f32(i64, i64, i64, i64, i64)");
        // Fixed-arity i64-returning indirect calls (these were missing, so any
        // ffi.call0..8 call site emitted `call i64 @kryos_ffi_dlcallN` against an
        // undeclared symbol -> clang "use of undefined value").
        self.emit_line("declare i64 @kryos_ffi_dlcall0(i64)");
        self.emit_line("declare i64 @kryos_ffi_dlcall1(i64, i64)");
        self.emit_line("declare i64 @kryos_ffi_dlcall2(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_ffi_dlcall3(i64, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_ffi_dlcall4(i64, i64, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_ffi_dlcall5(i64, i64, i64, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_ffi_dlcall6(i64, i64, i64, i64, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_ffi_dlcall7(i64, i64, i64, i64, i64, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_ffi_dlcall8(i64, i64, i64, i64, i64, i64, i64, i64, i64)");
        // Raw pointer reads/writes (exposed by std::ffi).
        self.emit_line("declare i64 @kryos_ffi_read_i8(i64)");
        self.emit_line("declare i64 @kryos_ffi_read_i16(i64)");
        self.emit_line("declare i64 @kryos_ffi_read_i32(i64)");
        self.emit_line("declare i64 @kryos_ffi_read_i64(i64)");
        self.emit_line("declare double @kryos_ffi_read_f32(i64)");
        self.emit_line("declare double @kryos_ffi_read_f64(i64)");
        self.emit_line("declare void @kryos_ffi_write_i8(i64, i64)");
        self.emit_line("declare void @kryos_ffi_write_i16(i64, i64)");
        self.emit_line("declare void @kryos_ffi_write_i32(i64, i64)");
        self.emit_line("declare void @kryos_ffi_write_i64(i64, i64)");
        self.emit_line("declare void @kryos_ffi_write_f32(i64, double)");
        self.emit_line("declare void @kryos_ffi_write_f64(i64, double)");
        self.emit_line("declare void @kryos_ffi_dlcallv0(i64)");
        self.emit_line("declare void @kryos_ffi_dlcallv1(i64, i64)");
        self.emit_line("declare void @kryos_ffi_dlcallv2(i64, i64, i64)");
        self.emit_line("declare void @kryos_ffi_dlcallv3(i64, i64, i64, i64)");
        self.emit_line("declare void @kryos_ffi_dlcallv4(i64, i64, i64, i64, i64)");
        self.emit_line("declare void @kryos_ffi_dlcallv5(i64, i64, i64, i64, i64, i64)");
        self.emit_line("declare void @kryos_ffi_dlcallv6(i64, i64, i64, i64, i64, i64, i64)");
        self.emit_line("declare void @kryos_ffi_dlcallv7(i64, i64, i64, i64, i64, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_ffi_dlclose(i64)");
        self.emit_line("declare i64 @kryos_ffi_dlopen(ptr)");
        self.emit_line("declare i64 @kryos_ffi_dlsym(i64, ptr)");
        self.emit_line("declare void @kryos_ffi_free(i64, i64)");
        self.emit_line("declare i64 @kryos_ffi_malloc(i64)");
        self.emit_line("declare i64 @kryos_ffi_string_from_ptr(i64, i64)");
        self.emit_line("declare i64 @kryos_ffi_strlen(ptr)");
        self.emit_line("declare i64 @kryos_fs_delete(ptr, i64)");
        self.emit_line("declare i64 @kryos_fs_exists(ptr, i64)");
        self.emit_line("declare i64 @kryos_global_get(i64)");
        self.emit_line("declare i64 @kryos_global_has(i64)");
        self.emit_line("declare i64 @kryos_global_once_begin(i64)");
        self.emit_line("declare i64 @kryos_global_once_end(i64)");
        self.emit_line("declare i64 @kryos_global_set(i64, i64)");
        self.emit_line("declare i64 @kryos_http2_get_ks(i64)");
        self.emit_line("declare i64 @kryos_http2_post_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_http2_request_ks(i64, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_https_get_ks(i64)");
        self.emit_line("declare i64 @kryos_map_delete(i64, i64)");
        self.emit_line("declare i64 @kryos_map_delete_str(i64, i64)");
        self.emit_line("declare i64 @kryos_map_has(i64, i64)");
        self.emit_line("declare i64 @kryos_map_get_or_empty(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_map_get_str_or_empty(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_map_has_str(i64, i64)");
        self.emit_line("declare i64 @kryos_map_keys(i64)");
        self.emit_line("declare i64 @kryos_map_keys_str(i64)");
        self.emit_line("declare double @kryos_math_abs_f64(double)");
        self.emit_line("declare i64 @kryos_math_abs_i64(i64)");
        self.emit_line("declare double @kryos_math_ceil(double)");
        self.emit_line("declare double @kryos_math_clamp_f64(double, double, double)");
        self.emit_line("declare double @kryos_math_cos(double)");
        self.emit_line("declare double @kryos_math_e()");
        self.emit_line("declare double @kryos_math_floor(double)");
        self.emit_line("declare double @kryos_math_log(double)");
        self.emit_line("declare double @kryos_math_log10(double)");
        self.emit_line("declare double @kryos_math_log2(double)");
        self.emit_line("declare double @kryos_math_max_f64(double, double)");
        self.emit_line("declare i64 @kryos_math_max_i64(i64, i64)");
        self.emit_line("declare double @kryos_math_min_f64(double, double)");
        self.emit_line("declare i64 @kryos_math_min_i64(i64, i64)");
        self.emit_line("declare double @kryos_math_pi()");
        self.emit_line("declare double @kryos_math_pow(double, double)");
        self.emit_line("declare double @kryos_math_round(double)");
        self.emit_line("declare double @kryos_math_sin(double)");
        self.emit_line("declare double @kryos_math_sqrt(double)");
        self.emit_line("declare double @kryos_math_tan(double)");
        self.emit_line("declare i64 @kryos_panic(ptr, i64)");
        self.emit_line("declare ptr @kryos_path_absolute(ptr)");
        self.emit_line("declare ptr @kryos_path_basename(ptr)");
        self.emit_line("declare ptr @kryos_path_dirname(ptr)");
        self.emit_line("declare ptr @kryos_path_extension(ptr)");
        self.emit_line("declare void @kryos_path_free(ptr)");
        self.emit_line("declare i32 @kryos_path_is_dir(ptr)");
        self.emit_line("declare i32 @kryos_path_is_file(ptr)");
        self.emit_line("declare ptr @kryos_path_join(ptr, ptr)");
        self.emit_line("declare i64 @kryos_pg_close(i64)");
        self.emit_line("declare i64 @kryos_pg_connect(ptr, i64)");
        self.emit_line("declare i64 @kryos_pg_exec(i64, ptr, i64)");
        self.emit_line("declare i64 @kryos_poll_readable(ptr, i64, i64)");
        self.emit_line("declare void @kryos_print_int(i64)");
        self.emit_line("declare void @kryos_println_int(i64)");
        self.emit_line("declare i32 @kryos_rand_bool()");
        self.emit_line("declare void @kryos_rand_bytes(ptr, i64)");
        self.emit_line("declare double @kryos_rand_f64()");
        self.emit_line("declare i64 @kryos_rand_i64(i64, i64)");
        self.emit_line("declare void @kryos_rand_seed(i64)");
        self.emit_line("declare i32 @kryos_random_bytes(ptr, i64)");
        self.emit_line("declare void @kryos_regex_drop(ptr)");
        self.emit_line("declare void @kryos_regex_drop_ks(i64)");
        self.emit_line("declare i64 @kryos_regex_find_end_ks(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_regex_find_ks(i64, i64)");
        self.emit_line("declare i64 @kryos_regex_find_pos_ks(i64, i64, i64)");
        self.emit_line("declare i64 @kryos_regex_replace_all_ks(i64, i64, i64)");
        // Single-pass native find used by std::re find/find_all (out-params for
        // start+len). Was missing from the LLVM declares, so AOT builds of any
        // regex program failed with "use of undefined value @kryos_regex_find".
        self.emit_line("declare i32 @kryos_regex_find(i64, i64, i64, i64, i64)");
        // Offset-aware find/captures (anchor-correct multi-match iteration) and
        // capture-group access used by std::re find_all/replace_all/captures.
        self.emit_line("declare i32 @kryos_regex_find_at(i64, i64, i64, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_regex_capture_count(i64)");
        self.emit_line("declare i32 @kryos_regex_capture(i64, i64, i64, i64, i64, i64)");
        self.emit_line("declare i32 @kryos_regex_capture_at(i64, i64, i64, i64, i64, i64, i64)");
        self.emit_line("declare i32 @kryos_regex_capture_at_valid(i64, i64, i64, i64, i64, i64, i64, i64)");
        self.emit_line("declare i32 @kryos_regex_find_at_valid(i64, i64, i64, i64, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_regex_check_text(i64, i64)");
        self.emit_line("declare i32 @kryos_regex_is_match(ptr, ptr, i64)");
        self.emit_line("declare ptr @kryos_regex_new(ptr, i64)");
        self.emit_line("declare void @kryos_rt_init()");
        self.emit_line("declare i64 @kryos_saturating_add_i64(i64, i64)");
        self.emit_line("declare i64 @kryos_saturating_mul_i64(i64, i64)");
        self.emit_line("declare i64 @kryos_saturating_sub_i64(i64, i64)");
        self.emit_line("declare i32 @kryos_sha1(ptr, i64, ptr)");
        self.emit_line("declare i32 @kryos_sha256(ptr, i64, ptr)");
        self.emit_line("declare i32 @kryos_sha512(ptr, i64, ptr)");
        self.emit_line("declare i32 @kryos_socket_close(i64)");
        self.emit_line("declare i64 @kryos_stdin_read(ptr, i64)");
        self.emit_line("declare i64 @kryos_stdout_write(ptr, i64)");
        self.emit_line("declare ptr @kryos_str_concat(ptr, ptr)");
        self.emit_line("declare i32 @kryos_str_contains(ptr, ptr)");
        self.emit_line("declare i32 @kryos_str_ends_with(ptr, ptr)");
        self.emit_line("declare void @kryos_str_free(ptr)");
        self.emit_line("declare i64 @kryos_str_len(ptr)");
        self.emit_line("declare i32 @kryos_str_parse_f64(ptr, ptr)");
        self.emit_line("declare i32 @kryos_str_parse_i64(ptr, ptr)");
        self.emit_line("declare ptr @kryos_str_repeat(ptr, i64)");
        self.emit_line("declare ptr @kryos_str_replace(ptr, ptr, ptr)");
        self.emit_line("declare i32 @kryos_str_starts_with(ptr, ptr)");
        self.emit_line("declare ptr @kryos_str_to_lower(ptr)");
        self.emit_line("declare ptr @kryos_str_to_upper(ptr)");
        self.emit_line("declare ptr @kryos_str_trim(ptr)");
        self.emit_line("declare i64 @kryos_string_char_at(i64, i64)");
        self.emit_line("declare i64 @kryos_string_hash(ptr)");
        self.emit_line("declare ptr @kryos_string_to_lower(ptr)");
        self.emit_line("declare ptr @kryos_string_to_upper(ptr)");
        self.emit_line("declare ptr @kryos_string_trim(ptr)");
        self.emit_line("declare i64 @kryos_tcp_bind(ptr, i64, i16)");
        self.emit_line("declare i64 @kryos_tcp_connect(ptr, i64, i16)");
        self.emit_line("declare i64 @kryos_tcp_recv(i64, ptr, i64)");
        self.emit_line("declare i64 @kryos_tcp_send(i64, ptr, i64)");
        self.emit_line("declare i32 @kryos_term_clear(i8)");
        self.emit_line("declare i32 @kryos_term_cursor_move(i16, i16)");
        self.emit_line("declare i32 @kryos_term_height()");
        self.emit_line("declare i32 @kryos_term_raw_disable()");
        self.emit_line("declare i32 @kryos_term_raw_enable()");
        self.emit_line("declare i32 @kryos_term_width()");
        self.emit_line("declare i32 @kryos_tls_close(i64)");
        self.emit_line("declare i64 @kryos_tls_connect(ptr, i64, i16)");
        self.emit_line("declare i64 @kryos_tls_recv(i64, ptr, i64)");
        self.emit_line("declare i64 @kryos_tls_send(i64, ptr, i64)");
        self.emit_line("declare void @kryos_trace_exit()");
        // Panic call-stack tracking (matches the Cranelift/JIT emission).
        // Only emitted under -g; see emit_function_as.
        self.emit_line("declare void @kryos_trace_enter(ptr, i64, ptr, i64, i32)");
        self.emit_line("declare i64 @kryos_uds_bind(ptr, i64)");
        self.emit_line("declare i64 @kryos_uds_connect(ptr, i64)");
        self.emit_line("declare i64 @kryos_uds_recv(i64, ptr, i64)");
        self.emit_line("declare i64 @kryos_uds_send(i64, ptr, i64)");
        self.emit_line("declare i64 @kryos_wrapping_add_i64(i64, i64)");
        self.emit_line("declare i64 @kryos_wrapping_mul_i64(i64, i64)");
        self.emit_line("declare i64 @kryos_wrapping_sub_i64(i64, i64)");
        // Multi-line runtime signatures the auto-generator skipped - added by
        // hand. Only entries NOT already declared above; types match the
        // actual extern "C" fn declarations in kryos-stdlib-native / kryos-rt.
        self.emit_line("declare i64 @kryos_db_col_text_copy(i64, i32, i64, i64)");
        // Prepared-statement family. These were never declared, so ANY AOT
        // build of a program importing std::db failed at clang with
        // "use of undefined value @kryos_db_bind_int" -- the whole module's
        // functions are emitted, so the gap hit even programs that only used
        // the plain query path (JIT was unaffected and hid it).
        self.emit_line("declare i64 @kryos_db_stmt_prepare(i64, i64, i64)");
        self.emit_line("declare i32 @kryos_db_bind_text(i64, i64, i64, i64)");
        self.emit_line("declare i32 @kryos_db_bind_int(i64, i64, i64)");
        self.emit_line("declare i32 @kryos_db_bind_null(i64, i64)");
        self.emit_line("declare i64 @kryos_db_stmt_execute(i64)");
        self.emit_line("declare i64 @kryos_db_stmt_query(i64)");
        self.emit_line("declare i32 @kryos_db_stmt_finalize(i64)");
        self.emit_line("declare i64 @kryos_ws_decode_frame_ks(i64, i64, i64)");
        self.emit_line("declare ptr @kryos_realloc(ptr, i64, i64, i64)");
        self.emit_line("declare i64 @kryos_fs_read(ptr, i64, ptr, i64)");
        self.emit_line("declare i64 @kryos_fs_write(ptr, i64, ptr, i64)");
        self.emit_line("declare void @kryos_async_spawn_task(i64, i64)");
        self.emit_line("declare i64 @kryos_async_block_on(i64)");
        self.emit_line("declare void @kryos_panic_with_location(ptr, i64, ptr, i64, i64, i64)");

        // Inlined array-read fast path. `arr[i]` used to emit a runtime
        // `call @kryos_array_get`, so the hottest loops paid call overhead
        // and the optimizer could not hoist the bounds check or vectorize.
        // This `alwaysinline` helper open-codes the exact semantics (null
        // check, unsigned bounds check, load) so LLVM inlines it into the
        // loop, hoists the loop-invariant length load, and can elide
        // redundant checks. The cold panic branches call out-of-line runtime
        // helpers. KryosArray layout (frozen v4 ABI): { len@0, cap@8,
        // elem_size@16, ref_count@24, data@32 }, elements 8 bytes each.
        self.emit_line(
            "define internal i64 @__kryos_array_get_inline(ptr %a, i64 %i) alwaysinline {",
        );
        self.emit_line("entry:");
        self.emit_line("  %isnull = icmp eq ptr %a, null");
        self.emit_line("  br i1 %isnull, label %nullp, label %chk");
        self.emit_line("nullp:");
        self.emit_line("  call void @kryos_array_null_panic()");
        self.emit_line("  unreachable");
        self.emit_line("chk:");
        self.emit_line("  %len = load i64, ptr %a, !tbaa !103");
        self.emit_line("  %oob = icmp uge i64 %i, %len");
        self.emit_line("  br i1 %oob, label %oobp, label %ld");
        self.emit_line("oobp:");
        self.emit_line("  call void @kryos_array_oob_panic(i64 %i, i64 %len)");
        self.emit_line("  unreachable");
        self.emit_line("ld:");
        self.emit_line("  %dptr = getelementptr i64, ptr %a, i64 4");
        self.emit_line("  %data = load ptr, ptr %dptr, !tbaa !103");
        self.emit_line("  %elemp = getelementptr i64, ptr %data, i64 %i");
        self.emit_line("  %v = load i64, ptr %elemp, !tbaa !104");
        self.emit_line("  ret i64 %v");
        self.emit_line("}");

        // Inlined array-write fast path, mirroring the read helper. `arr[i] = v`
        // lowers to a call to kryos_array_set; the LLVM backend redirects it
        // here so the store is inlined (no COW -- array_set never copies; only
        // push does). The value is the raw i64 slot (floats already bitcast).
        self.emit_line(
            "define internal void @__kryos_array_set_inline(ptr %a, i64 %i, i64 %v) alwaysinline {",
        );
        self.emit_line("entry:");
        self.emit_line("  %isnull = icmp eq ptr %a, null");
        self.emit_line("  br i1 %isnull, label %nullp, label %chk");
        self.emit_line("nullp:");
        self.emit_line("  call void @kryos_array_null_panic()");
        self.emit_line("  unreachable");
        self.emit_line("chk:");
        self.emit_line("  %len = load i64, ptr %a, !tbaa !103");
        self.emit_line("  %oob = icmp uge i64 %i, %len");
        self.emit_line("  br i1 %oob, label %oobp, label %st");
        self.emit_line("oobp:");
        self.emit_line("  call void @kryos_array_oob_panic(i64 %i, i64 %len)");
        self.emit_line("  unreachable");
        self.emit_line("st:");
        self.emit_line("  %dptr = getelementptr i64, ptr %a, i64 4");
        self.emit_line("  %data = load ptr, ptr %dptr, !tbaa !103");
        self.emit_line("  %elemp = getelementptr i64, ptr %data, i64 %i");
        self.emit_line("  store i64 %v, ptr %elemp, !tbaa !104");
        self.emit_line("  ret void");
        self.emit_line("}");
        self.emit_blank();

        // TBAA metadata for array accesses. The element data buffer is ALWAYS a
        // separate allocation from the KryosArray header (header.data@32 points
        // outside the header), so a `!elem` store can never clobber a `!hdr`
        // load. Tagging them as sibling scalar types (neither an ancestor of the
        // other) lets LLVM prove no-alias and hoist the loop-invariant `len` and
        // `data` loads out of hot loops where an element store sits between them.
        // Fixed ids !100-!104 do not collide with the debug-info nodes (!0-!8).
        self.emit_line("!100 = !{!\"kryos_tbaa_root\"}");
        self.emit_line("!101 = !{!\"kryos_array_hdr\", !100, i64 0}");
        self.emit_line("!102 = !{!\"kryos_array_elem\", !100, i64 0}");
        self.emit_line("!103 = !{!101, !101, i64 0}");
        self.emit_line("!104 = !{!102, !102, i64 0}");
        self.emit_blank();
    }

    /// Returns true if the target is Windows (for platform-specific codegen).
    fn is_windows_target(&self) -> bool {
        if let Some(ref triple) = self.options.target_triple {
            triple.contains("windows")
        } else {
            cfg!(target_os = "windows")
        }
    }

    /// Returns true if we should emit LLVM debug-info metadata for this
    /// build. The metadata itself is format-agnostic at the IR level
    /// (`DICompileUnit`, `DIFile`, `DISubprogram`, `DILocation`); what
    /// distinguishes DWARF from CodeView is the module-flag declaration
    /// emitted alongside it, plus the format-selection flag clang receives
    /// (`-g` for default-DWARF on Unix, `-gcodeview` for CodeView on
    /// Windows). See `debug_info_format()` for the selector.
    fn should_emit_dwarf(&self) -> bool {
        self.options.debug_info && self.options.source_file_path.is_some()
    }

    /// Which debug-info container the host linker will consume.
    ///
    /// On ELF + Mach-O targets, DWARF is the convention: `.debug_info` /
    /// `.debug_line` / `.debug_str` sections embedded directly in the
    /// object, resolved by `addr2line` / `dsymutil`.
    ///
    /// On Windows/COFF, the convention is CodeView: type and symbol
    /// records embedded in `.debug$S`/`.debug$T` sections of the object,
    /// which `link.exe /DEBUG` rolls up into a `.pdb` sidecar at link time.
    fn debug_info_format(&self) -> DebugInfoFormat {
        if self.is_windows_target() {
            DebugInfoFormat::CodeView
        } else {
            DebugInfoFormat::Dwarf
        }
    }

    // -----------------------------------------------------------------------
    // Closure dropper functions
    // -----------------------------------------------------------------------

    /// Every enum field reachable through `sname`'s fields is shareable (so a
    /// closure capture's box shared it and may release it).
    fn struct_enum_fields_shareable(&self, sname: &str, depth: u32) -> bool {
        if depth > 16 {
            return false;
        }
        let Some(fields) = self.struct_defs.get(sname) else { return true };
        fields.iter().all(|(_, t)| match t {
            MirType::Enum(en) => self.enum_shareable(en),
            MirType::Struct(inner) => {
                self.copy_structs.contains(inner) || self.struct_enum_fields_shareable(inner, depth + 1)
            }
            _ => true,
        })
    }

    /// Emit dropper functions for closures with heap-typed captures.
    /// Each dropper has signature `void(ptr env)` and frees captured heap
    /// values before the ARC system frees the env buffer itself.
    fn emit_closure_droppers(&mut self) {
        let cap_types_snapshot: Vec<(String, Vec<Option<MirType>>)> = self
            .closure_cap_types
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        for (func_name, cap_types) in &cap_types_snapshot {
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
            if !has_heap_caps {
                continue;
            }
            let dummy = MirFunction {
                name: String::new(),
                params: Vec::new(),
                ret_ty: MirType::I64,
                blocks: Vec::new(),
                locals: Vec::new(),
                attributes: MirAttributes::default(),
                source_file: None,
                source_line: 0,
            };

            let dropper_name = format!("{func_name}_drop");
            self.emit_line(&format!("; Closure dropper for {func_name}"));
            self.emit_line(&format!(
                "define internal void @{dropper_name}(ptr %env) {{"
            ));
            self.emit_line("entry:");

            for (i, cap_ty) in cap_types.iter().enumerate() {
                let offset = i + 1;
                let needs_free = matches!(
                    cap_ty,
                    Some(MirType::Str)
                        | Some(MirType::Array(_, _))
                        | Some(MirType::Function { .. })
                        | Some(MirType::Shared(_))
                        | Some(MirType::DynTrait(_))
                        | Some(MirType::Struct(_))
                        | Some(MirType::Enum(_))
                        | Some(MirType::Map { .. })
                        | Some(MirType::Tuple(_))
                );
                if !needs_free {
                    continue;
                }

                let cap_ptr = self.next_temp();
                self.emit_line(&format!(
                    "  {cap_ptr} = getelementptr i64, ptr %env, i64 {offset}"
                ));
                let cap_val = self.next_temp();

                match cap_ty {
                    Some(MirType::Str) => {
                        self.emit_line(&format!("  {cap_val} = load ptr, ptr {cap_ptr}"));
                        self.emit_line(&format!("  call void @kryos_string_free(ptr {cap_val})"));
                    }
                    // An array with releasable elements: the env owns a
                    // reference to each element (see the capture), released
                    // with it.
                    Some(MirType::Array(elem, _)) if array_dup_kind(elem.as_ref()) != 0 => {
                        self.emit_line(&format!("  {cap_val} = load ptr, ptr {cap_ptr}"));
                        let elem = elem.as_ref().clone();
                        self.emit_array_drop(&cap_val, &elem, &dummy);
                    }
                    Some(MirType::Array(_, _)) => {
                        self.emit_line(&format!("  {cap_val} = load ptr, ptr {cap_ptr}"));
                        self.emit_line(&format!("  call void @kryos_array_free(ptr {cap_val})"));
                    }
                    Some(MirType::Map { key, value }) => {
                        self.emit_line(&format!("  {cap_val} = load i64, ptr {cap_ptr}"));
                        let (k, v) = (key.as_ref().clone(), value.as_ref().clone());
                        self.emit_map_free(&cap_val, &k, &v);
                    }
                    // A captured trait object holds one reference (taken at the
                    // capture by dyn_own), released with the env.
                    Some(MirType::Function { .. }) | Some(MirType::Shared(_)) | Some(MirType::DynTrait(_)) => {
                        self.emit_line(&format!("  {cap_val} = load ptr, ptr {cap_ptr}"));
                        self.emit_line(&format!("  call void @kryos_arc_release(ptr {cap_val})"));
                    }
                    // The boxed copy owns its heap leaves (see the capture
                    // boxing in RValue::Closure): release them, then the box.
                    // Only the box was freed, so every closure capturing a
                    // struct, enum or tuple leaked those (a struct whose enum
                    // field is not shareable keeps the old box-only free -- its
                    // payload was not shared at capture).
                    Some(MirType::Struct(sn)) => {
                        self.emit_line(&format!("  {cap_val} = load ptr, ptr {cap_ptr}"));
                        let sn = sn.clone();
                        if !self.copy_structs.contains(&sn) && self.struct_enum_fields_shareable(&sn, 0) {
                            self.emit_struct_drop(&cap_val, &sn, &dummy);
                        }
                        self.emit_line(&format!("  call void @kryos_free(ptr {cap_val})"));
                    }
                    Some(MirType::Enum(en)) => {
                        self.emit_line(&format!("  {cap_val} = load ptr, ptr {cap_ptr}"));
                        let en = en.clone();
                        if self.enum_shareable(&en) {
                            self.emit_enum_drop_payload(&cap_val, &en, &dummy);
                        }
                        self.emit_line(&format!("  call void @kryos_free(ptr {cap_val})"));
                    }
                    Some(MirType::Tuple(tes)) => {
                        self.emit_line(&format!("  {cap_val} = load ptr, ptr {cap_ptr}"));
                        let tty = mir_type_to_llvm(cap_ty.as_ref().unwrap());
                        if split_aggregate_fields(&tty).len() > 1 {
                            let tes = tes.clone();
                            self.emit_tuple_drop(&cap_val, &tty, &tes, &dummy);
                            self.emit_line(&format!("  call void @kryos_free(ptr {cap_val})"));
                        }
                    }
                    _ => {}
                }
            }

            self.emit_line("  ret void");
            self.emit_line("}");
            self.emit_blank();
        }
    }

    // -----------------------------------------------------------------------
    // Closure env-thunk functions
    // -----------------------------------------------------------------------

    /// Emit `{func_name}_env(ptr env, i64 arg0, ...)` thunks for each
    /// lambda used as a value.  The thunk loads captures from the env
    /// (offsets 1..=N) and forwards to the underlying function with the
    /// captures prepended to the user args.  This gives all function
    /// values a uniform env-based calling convention so CallIndirect can
    /// dispatch through `env[0]` regardless of how many captures the
    /// closure has.
    fn emit_closure_thunks(&mut self) {
        let sig_snapshot: Vec<(String, usize, String, Vec<Option<MirType>>)> = self
            .closure_user_sig
            .iter()
            .map(|(name, (n, ret))| {
                let caps = self
                    .closure_cap_types
                    .get(name)
                    .cloned()
                    .unwrap_or_default();
                (name.clone(), *n, ret.clone(), caps)
            })
            .collect();

        for (func_name, user_params, ret_ty, cap_types) in &sig_snapshot {
            let thunk_name = format!("{func_name}_env");
            self.emit_line(&format!("; Closure env-thunk for {func_name}"));

            // Build parameter list: ptr env, i64 arg0, i64 arg1, ...
            let mut params = String::from("ptr %env");
            for i in 0..*user_params {
                params.push_str(&format!(", i64 %u{i}"));
            }
            // The thunk always returns i64 (uniform slot).  Functions with
            // non-i64 returns are widened/coerced on the way out.
            self.emit_line(&format!(
                "define internal i64 @{thunk_name}({params}) {{"
            ));
            self.emit_line("entry:");

            // LEDGER item 7b (+ item 11(a) reentrancy fix): acquire the
            // closure's lock word (env slot `cap_types.len()`, i.e. offset
            // `(cap_types.len()+1)*8`) BEFORE touching any capture, so the
            // entire underlying-function call below -- including its own
            // Deref-at-entry / StoreDeref-before-return persistence
            // writeback -- runs under the lock. See `closure_needs_lock`'s
            // doc comment. Uses `kryos_closure_lock_acquire` (detects
            // same-thread self-reentry and panics loudly instead of
            // deadlocking), NOT the plain `kryos_mutex_lock` -- a closure
            // that reaches itself through its own stored value (map/struct
            // self-reference) must not silently hang.
            let lock_slot: Option<u32> = if self.closure_needs_lock.contains(func_name.as_str()) {
                Some(cap_types.len() as u32)
            } else {
                None
            };
            if let Some(slot) = lock_slot {
                let lock_ptr = self.next_temp();
                self.emit_line(&format!(
                    "  {lock_ptr} = getelementptr i64, ptr %env, i64 {}",
                    slot + 1
                ));
                let lock_i64 = self.next_temp();
                self.emit_line(&format!("  {lock_i64} = ptrtoint ptr {lock_ptr} to i64"));
                self.emit_line(&format!("  call void @kryos_closure_lock_acquire(i64 {lock_i64})"));
            }

            // Load each capture from env[i+1] (i64-typed slots).
            let mut call_args: Vec<String> = Vec::new();
            let underlying_params = self
                .func_param_types
                .get(func_name.as_str())
                .cloned()
                .unwrap_or_default();

            for (i, cap_ty) in cap_types.iter().enumerate() {
                let cap_ptr = self.next_temp();
                self.emit_line(&format!(
                    "  {cap_ptr} = getelementptr i64, ptr %env, i64 {}",
                    i + 1
                ));
                let expected_ty = underlying_params
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| "i64".to_string());
                // G4 round 46: a rebound str / array / map capture is passed
                // as the ADDRESS of its env slot (`heap_capture_addr_slots`).
                if self
                    .closure_heap_addr_slots
                    .get(func_name.as_str())
                    .is_some_and(|slots| slots.contains(&(i as u32)))
                {
                    // Round 47: an enum or tuple capture's slot holds a pointer
                    // to its boxed aggregate (the RValue::Closure box arm): that
                    // box is the storage the body loads from and writes back to.
                    let cap_ptr = if matches!(cap_ty, Some(MirType::Enum(_)) | Some(MirType::Tuple(_))) {
                        let b = self.next_temp();
                        self.emit_line(&format!("  {b} = load ptr, ptr {cap_ptr}"));
                        b
                    } else {
                        cap_ptr
                    };
                    if expected_ty == "ptr" {
                        call_args.push(format!("ptr {cap_ptr}"));
                    } else {
                        let a = self.next_temp();
                        self.emit_line(&format!("  {a} = ptrtoint ptr {cap_ptr} to i64"));
                        let coerced = self.coerce_value(&a, "i64", &expected_ty);
                        call_args.push(format!("{expected_ty} {coerced}"));
                    }
                    continue;
                }
                // Load using the storage type matching the capture kind.
                let raw = self.next_temp();
                match cap_ty {
                    Some(MirType::Str)
                    | Some(MirType::Array(_, _))
                    | Some(MirType::Function { .. })
                    | Some(MirType::Shared(_))
                    | Some(MirType::Struct(_))
                    | Some(MirType::Enum(_))
                    | Some(MirType::Tuple(_)) => {
                        self.emit_line(&format!("  {raw} = load ptr, ptr {cap_ptr}"));
                        // If the underlying fn expects a pointer-shaped
                        // param, pass as-is; otherwise coerce to i64.
                        if expected_ty == "ptr" {
                            call_args.push(format!("ptr {raw}"));
                        } else if (matches!(cap_ty, Some(MirType::Struct(_)))
                            && expected_ty.starts_with('%'))
                            || (matches!(cap_ty, Some(MirType::Tuple(_)))
                                && expected_ty.starts_with('{'))
                        {
                            // Struct/Tuple captures: the underlying function's
                            // aggregate param uses the byval-pointer ABI
                            // (`ptr byval(%Agg)` / `ptr byval({..})`, matching
                            // every other aggregate param -- see the user-arg
                            // loop below). `raw` is already the pointer to the
                            // heap-boxed struct/tuple copy (see the
                            // Struct/Enum/Tuple box arm in RValue::Closure),
                            // so pass it directly as byval instead of
                            // round-tripping through ptrtoint + coerce_value.
                            // The old path loaded the aggregate BY VALUE and
                            // passed it as a bare aggregate operand -- a
                            // call-site ABI mismatch against the
                            // byval-pointer callee that corrupted the
                            // argument registers/stack and segfaulted on
                            // AOT (the Cranelift JIT tolerated it). The Tuple
                            // arm was missing entirely until the generic
                            // closure-return-tuple-type-confusion fix gave a
                            // tuple-returning lambda a real (non-i64) return
                            // type -- before that, a tuple capture fell into
                            // the scalar `_` arm below and its garbage/lost-
                            // field symptom masked this separate capture-
                            // passing bug; fixing the return type alone
                            // turned the masked corruption into a clean
                            // segfault, which is what surfaced this.
                            //
                            // EXCEPTION: when this closure mutates this
                            // EXACT capture (`closure_struct_ptr_slot`),
                            // byval's implicit copy-on-entry is precisely
                            // the bug -- the callee would mutate its own
                            // private copy, discarded on return, so the
                            // mutation never reaches the persistent env
                            // block and the next call sees the stale
                            // original value (AOT-only: Cranelift already
                            // passes captures as raw pointers and mutates
                            // in place). Pass the pointer directly instead
                            // so a field write lands in the SAME heap block
                            // env[i+1] points at -- see `emit_function`'s
                            // matching non-byval signature/prologue for
                            // this same func_name+slot. (Tuple captures are
                            // never registered in `closure_struct_ptr_slot`
                            // today -- mutated-tuple-capture is a separate,
                            // untested surface -- so this check is a no-op
                            // for the Tuple arm and always takes the byval
                            // path; left shared for symmetry.)
                            if self
                                .closure_struct_ptr_slot
                                .get(func_name.as_str())
                                .is_some_and(|slots| slots.contains(&(i as u32)))
                            {
                                call_args.push(format!("ptr {raw}"));
                            } else {
                                call_args.push(format!("ptr byval({expected_ty}) {raw}"));
                            }
                        } else {
                            let i = self.next_temp();
                            self.emit_line(&format!(
                                "  {i} = ptrtoint ptr {raw} to i64"
                            ));
                            let coerced = self.coerce_value(&i, "i64", &expected_ty);
                            call_args.push(format!("{expected_ty} {coerced}"));
                        }
                    }
                    _ => {
                        self.emit_line(&format!("  {raw} = load i64, ptr {cap_ptr}"));
                        if expected_ty == "i64" {
                            call_args.push(format!("i64 {raw}"));
                        } else if expected_ty == "ptr" {
                            let p = self.next_temp();
                            self.emit_line(&format!(
                                "  {p} = inttoptr i64 {raw} to ptr"
                            ));
                            call_args.push(format!("ptr {p}"));
                        } else {
                            let coerced = self.coerce_value(&raw, "i64", &expected_ty);
                            call_args.push(format!("{expected_ty} {coerced}"));
                        }
                    }
                }
            }

            // Append user args (already i64 in the thunk's parameter list).
            let mut arg_boxes: Vec<String> = Vec::new();
            for i in 0..*user_params {
                let idx = cap_types.len() + i;
                let expected_ty = underlying_params
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| "i64".to_string());
                let raw = format!("%u{i}");
                if expected_ty == "i64" {
                    call_args.push(format!("i64 {raw}"));
                } else if expected_ty == "ptr" {
                    let p = self.next_temp();
                    self.emit_line(&format!(
                        "  {p} = inttoptr i64 {raw} to ptr"
                    ));
                    call_args.push(format!("ptr {p}"));
                } else if expected_ty.starts_with('{')
                    || expected_ty.starts_with('%')
                    || expected_ty.starts_with('[')
                {
                    // Aggregate param (e.g. a closure `fn(Rect) -> ...`): the
                    // underlying function takes it via the byval-pointer ABI
                    // (`ptr byval(%Agg)`, as emitted for every aggregate param),
                    // and the caller boxed it into the i64 slot. Forward the
                    // unboxed pointer directly as byval. Previously this loaded
                    // the aggregate and passed it BY VALUE (`%Agg %v`), which
                    // mismatched the callee's `ptr byval(%Agg)` param and
                    // crashed the AOT binary (the Cranelift JIT tolerated it).
                    let p = self.next_temp();
                    self.emit_line(&format!("  {p} = inttoptr i64 {raw} to ptr"));
                    // A Struct / Tuple param is byval-pointer; an ENUM param is the inline
                    // aggregate `{ i64, .. }` BY VALUE (`func_sig_aggs` is None for it), so
                    // load it out of the caller's box. Passing `ptr byval` to a by-value
                    // callee read the box address as the tag: every `|o: Option<T>|` closure
                    // called through its thunk matched the wrong arm.
                    let by_value_enum = self
                        .func_sig_aggs
                        .get(func_name.as_str())
                        .is_some_and(|(_, aggs)| aggs.get(idx).is_some_and(|a| a.is_none()));
                    if by_value_enum && expected_ty.starts_with('{') {
                        let v = self.next_temp();
                        self.emit_line(&format!("  {v} = load {expected_ty}, ptr {p}"));
                        call_args.push(format!("{expected_ty} {v}"));
                    } else {
                        call_args.push(format!("ptr byval({expected_ty}) {p}"));
                    }
                    // 1.4.1 (leak closure_struct_param_llvm): the caller's box
                    // (CallIndirect's aggregate-arg arm, a fresh
                    // kryos_arc_alloc) is only read here -- loaded by value or
                    // copied by `byval` -- so it is released after the call.
                    // An erased (`i64` / `ptr`) param keeps the pointer as the
                    // value itself and is not released.
                    arg_boxes.push(p);
                } else {
                    let coerced = self.coerce_value(&raw, "i64", &expected_ty);
                    call_args.push(format!("{expected_ty} {coerced}"));
                }
            }

            let arg_list = call_args.join(", ");
            let underlying_ret = self
                .func_ret_types
                .get(func_name.as_str())
                .cloned()
                .unwrap_or_else(|| ret_ty.clone());
            // Env-slot index (if any) whose stored value must be refreshed
            // with this call's return value -- see `closure_mutated_slot`
            // and `MirAttributes::mutated_capture_slot`. This is what makes
            // a mutating counter/accumulator closure's state persist across
            // calls instead of resetting to the initial capture value.
            let mutated_slot = self.closure_mutated_slot.get(func_name.as_str()).copied();

            // Does the underlying function return its aggregate through the
            // sret out-param ABI? `emit_function` lowers EVERY aggregate
            // (struct/tuple) return that way -- `define void @mk(ptr
            // sret(%W))` -- while `func_ret_types` keeps the LOGICAL type
            // (`%W`). The generic aggregate arm below trusted the logical
            // type and emitted `call %W @mk()`, a call with no sret argument
            // against a callee that writes through its first parameter: the
            // callee stored the struct through whatever happened to be in the
            // sret register, so `let f = mk  let w = f()` returned garbage (a
            // field read came back as a raw pointer reinterpreted as data)
            // or overran the stack, while a DIRECT `mk()` was correct and the
            // Cranelift JIT was correct on both forms. That is what made a
            // router storing handlers in a table and returning a `Response`
            // struct misbehave on `build --release`.
            //
            // Fix: honour the callee's real ABI. Allocate the heap box the
            // uniform thunk return already needs FIRST and hand it to the
            // callee AS the sret destination, so the aggregate is written
            // straight into the box with no intermediate copy, then return
            // the box pointer as i64 for `CallIndirect` to unbox
            // (inttoptr + load). Mirrors `emit_vtable_thunks`' sret handling
            // and `emit_user_agg_call`'s sret buffer.
            let ret_agg = self
                .func_sig_aggs
                .get(func_name.as_str())
                .and_then(|(r, _)| r.clone());

            if let Some(agg) = ret_agg {
                let size_ptr = self.next_temp();
                self.emit_line(&format!(
                    "  {size_ptr} = getelementptr {agg}, ptr null, i32 1"
                ));
                let size_i64 = self.next_temp();
                self.emit_line(&format!("  {size_i64} = ptrtoint ptr {size_ptr} to i64"));
                let buf = self.next_temp();
                self.emit_line(&format!(
                    "  {buf} = call ptr @kryos_arc_alloc(i64 {size_i64}, i64 8)"
                ));
                let sret_args = if arg_list.is_empty() {
                    format!("ptr sret({agg}) {buf}")
                } else {
                    format!("ptr sret({agg}) {buf}, {arg_list}")
                };
                self.emit_line(&format!("  call void @{func_name}({sret_args})"));
                let i = self.next_temp();
                self.emit_line(&format!("  {i} = ptrtoint ptr {buf} to i64"));
                self.emit_closure_thunk_return(mutated_slot, lock_slot, &arg_boxes, &i);
            } else if underlying_ret == "void" {
                self.emit_line(&format!(
                    "  call void @{func_name}({arg_list})"
                ));
                self.emit_closure_thunk_return(mutated_slot, lock_slot, &arg_boxes, "0");
            } else {
                let r = self.next_temp();
                self.emit_line(&format!(
                    "  {r} = call {underlying_ret} @{func_name}({arg_list})"
                ));
                if underlying_ret == "i64" {
                    self.emit_closure_thunk_return(mutated_slot, lock_slot, &arg_boxes, &r);
                } else if underlying_ret == "ptr" {
                    let i = self.next_temp();
                    self.emit_line(&format!("  {i} = ptrtoint ptr {r} to i64"));
                    self.emit_closure_thunk_return(mutated_slot, lock_slot, &arg_boxes, &i);
                } else if underlying_ret.starts_with('{')
                    || underlying_ret.starts_with('%')
                    || underlying_ret.starts_with('[')
                {
                    // Aggregate return (e.g. a closure `fn(Request) -> Response`):
                    // box on the heap and return the pointer as i64 through the
                    // uniform thunk ABI; the CallIndirect unboxes it. Without this
                    // `ret i64 %Response` mismatched the i64 thunk signature.
                    let size_ptr = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_ptr} = getelementptr {underlying_ret}, ptr null, i32 1"
                    ));
                    let size_i64 = self.next_temp();
                    self.emit_line(&format!("  {size_i64} = ptrtoint ptr {size_ptr} to i64"));
                    let buf = self.next_temp();
                    self.emit_line(&format!(
                        "  {buf} = call ptr @kryos_arc_alloc(i64 {size_i64}, i64 8)"
                    ));
                    self.emit_line(&format!("  store {underlying_ret} {r}, ptr {buf}"));
                    let i = self.next_temp();
                    self.emit_line(&format!("  {i} = ptrtoint ptr {buf} to i64"));
                    self.emit_closure_thunk_return(mutated_slot, lock_slot, &arg_boxes, &i);
                } else {
                    let coerced = self.coerce_value(&r, &underlying_ret, "i64");
                    self.emit_closure_thunk_return(mutated_slot, lock_slot, &arg_boxes, &coerced);
                }
            }
            self.emit_line("}");
            self.emit_blank();
        }
    }

    /// Emit the thunk's return, writing `val` (the i64-widened result of
    /// calling the underlying lambda function) back into the closure's env
    /// at `mutated_slot` first when present. Env layout is `[fn_ptr, cap0,
    /// cap1, ...]`, so capture index `slot` lives at `env[slot + 1]`. This
    /// is how a mutating counter/accumulator closure's new value survives
    /// past this call instead of the next call re-reading the stale
    /// original capture value.
    ///
    /// `lock_slot`, when present (LEDGER item 7b), releases the closure's
    /// lock word before returning -- this is the SOLE return point every
    /// path through `emit_closure_thunks` funnels through, so this is the
    /// one place that needs to unlock regardless of which branch produced
    /// `val`.
    fn emit_closure_thunk_return(
        &mut self,
        mutated_slot: Option<u32>,
        lock_slot: Option<u32>,
        arg_boxes: &[String],
        val: &str,
    ) {
        for b in arg_boxes {
            self.emit_line(&format!("  call void @kryos_arc_release(ptr {b})"));
        }
        if let Some(slot) = mutated_slot {
            let slot_ptr = self.next_temp();
            self.emit_line(&format!(
                "  {slot_ptr} = getelementptr i64, ptr %env, i64 {}",
                slot + 1
            ));
            self.emit_line(&format!("  store i64 {val}, ptr {slot_ptr}"));
        }
        if let Some(slot) = lock_slot {
            let lock_ptr = self.next_temp();
            self.emit_line(&format!(
                "  {lock_ptr} = getelementptr i64, ptr %env, i64 {}",
                slot + 1
            ));
            let lock_i64 = self.next_temp();
            self.emit_line(&format!("  {lock_i64} = ptrtoint ptr {lock_ptr} to i64"));
            self.emit_line(&format!("  call void @kryos_closure_lock_release(i64 {lock_i64})"));
        }
        self.emit_line(&format!("  ret i64 {val}"));
    }

    // -----------------------------------------------------------------------
    // Vtable dyn-thunks
    // -----------------------------------------------------------------------

    /// Emit `{method_name}_dyn(i64 self, i64 args...) -> i64` thunks for every
    /// trait method referenced from a vtable.  Each thunk:
    ///   1. inttoptr-converts the i64 self to a pointer to the concrete struct,
    ///   2. coerces each i64 user-arg to the underlying parameter's LLVM type,
    ///   3. calls the real method (forwarding aggregate self by `byval`),
    ///   4. widens the return value back to i64.
    ///
    /// This gives every method a uniform i64-only ABI suitable for indirect
    /// dispatch via the fat pointer, regardless of byval/sret usage.
    fn emit_vtable_thunks(&mut self) {
        // Collect unique method names across all vtables.
        let mut method_set: Vec<String> = Vec::new();
        for methods in self.trait_vtables.values() {
            for m in methods {
                if !method_set.iter().any(|x| x == m) {
                    method_set.push(m.clone());
                }
            }
        }

        for method_name in method_set {
            let param_types = match self.func_param_types.get(&method_name).cloned() {
                Some(v) => v,
                None => continue, // unknown method - skip
            };
            let ret_ty_llvm = self
                .func_ret_types
                .get(&method_name)
                .cloned()
                .unwrap_or_else(|| "void".to_string());
            let (ret_agg, param_aggs) = self
                .func_sig_aggs
                .get(&method_name)
                .cloned()
                .unwrap_or_else(|| (None, vec![None; param_types.len()]));

            let thunk_name = format!("{method_name}_dyn");
            self.emit_line(&format!("; Vtable dyn-thunk for {method_name}"));

            // Build parameter list: i64 self, i64 u1, i64 u2, ...
            let mut sig = String::new();
            for i in 0..param_types.len() {
                if !sig.is_empty() {
                    sig.push_str(", ");
                }
                sig.push_str(&format!("i64 %u{i}"));
            }
            self.emit_line(&format!(
                "define internal i64 @{thunk_name}({sig}) {{"
            ));
            self.emit_line("entry:");

            // Build the inner call's argument list, handling sret/byval ABI.
            let mut call_parts: Vec<String> = Vec::new();

            // If the underlying method returns an aggregate via sret, allocate
            // a slot and prepend a `ptr sret(%T) <slot>` arg.
            let sret_slot = if let Some(agg) = &ret_agg {
                let s = self.next_temp();
                self.emit_line(&format!("  {s} = alloca {agg}"));
                call_parts.push(format!("ptr sret({agg}) {s}"));
                Some((s, agg.clone()))
            } else {
                None
            };

            // Coerce each user-arg from i64 to its expected param ABI.
            for (i, p_ty) in param_types.iter().enumerate() {
                let u = format!("%u{i}");
                if let Some(agg) = param_aggs.get(i).and_then(|x| x.as_ref()) {
                    // Aggregate param: the i64 is a pointer to the aggregate.
                    let p = self.next_temp();
                    self.emit_line(&format!("  {p} = inttoptr i64 {u} to ptr"));
                    call_parts.push(format!("ptr byval({agg}) {p}"));
                } else {
                    // Scalar param: coerce i64 → p_ty.
                    let coerced = self.coerce_value(&u, "i64", p_ty);
                    call_parts.push(format!("{p_ty} {coerced}"));
                }
            }
            let arg_list = call_parts.join(", ");

            // Emit the call.  If the method uses sret, it returns void at the
            // ABI level - we load the aggregate, then widen its first slot to
            // i64 for the uniform dyn return.
            if let Some((slot, _)) = sret_slot {
                self.emit_line(&format!(
                    "  call void @{method_name}({arg_list})"
                ));
                // Load the first 8 bytes of the aggregate as a best-effort
                // return. Read as an i64 whatever the first field's type: an
                // `extractvalue` of a `ptr` (array) field returned as i64 was
                // invalid IR (1.4.1). A dyn call of an aggregate-returning
                // method is rejected at check time, so this is not observed.
                let first = self.next_temp();
                self.emit_line(&format!("  {first} = load i64, ptr {slot}"));
                self.emit_line(&format!("  ret i64 {first}"));
            } else if ret_ty_llvm == "void" {
                self.emit_line(&format!(
                    "  call void @{method_name}({arg_list})"
                ));
                self.emit_line("  ret i64 0");
            } else {
                let r = self.next_temp();
                self.emit_line(&format!(
                    "  {r} = call {ret_ty_llvm} @{method_name}({arg_list})"
                ));
                let widened = self.coerce_value(&r, &ret_ty_llvm, "i64");
                self.emit_line(&format!("  ret i64 {widened}"));
            }
            self.emit_line("}");
            self.emit_blank();
        }
    }

    // Type drop helpers
    // -----------------------------------------------------------------------

    /// `__kryos_drop_<T>` for a self-reaching type: runs `__kryos_dropb_<T>`
    /// through the runtime worklist (`kryos_drop_call`).
    fn emit_drop_wrapper(&mut self, name: &str) {
        self.emit_line(&format!("define internal void @__kryos_drop_{name}(ptr %p) {{"));
        self.emit_line("entry:");
        self.emit_line(&format!(
            "  call void @kryos_drop_call(ptr %p, ptr @__kryos_dropb_{name})"
        ));
        self.emit_line("  ret void");
        self.emit_line("}");
        self.emit_blank();
    }

    /// Emit named drop helper functions for struct/enum types with heap fields.
    /// `__kryos_drop_MyStruct(ptr)` recursively frees nested heap fields then
    /// frees the struct/enum allocation. Used by array element drop loops.
    fn emit_type_drop_helpers(&mut self) {
        let struct_defs: Vec<(String, Vec<(String, MirType)>)> = self
            .struct_defs
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let enum_defs: Vec<(String, Vec<EnumVariantDef>)> = self
            .enum_defs
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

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
                        | MirType::Tuple(_)
                )
            })
        };
        // Types that can reach themselves: their `__kryos_drop_<T>` is a thin
        // wrapper over `kryos_drop_call` (a runtime worklist) and the real body
        // is `__kryos_dropb_<T>`, so a 1M-deep chain never recurses natively.
        let rec_types = kryos_mir::ir::recursive_drop_types(&self.struct_defs, &self.enum_defs);

        // Struct drop helpers.
        for (name, fields) in &struct_defs {
            if name == "Map" {
                continue;
            }
            let drop_name = format!("__kryos_drop_{name}");
            // @copy structs are passed/copied by value with SHALLOW field
            // sharing (the LLVM aggregate copy duplicates the str/array handle
            // pointers, not the backing data). Their boxed bodies are also not
            // owned by any single copy. Freeing the fields OR the body in the
            // drop helper is therefore a use-after-free / invalid-free that a
            // sibling copy still references -- the dominant source of stage-1
            // codegen non-determinism (a freed Operand field is reused, so a
            // later read sees a garbage heap pointer). Matches the existing
            // "@copy structs share field pointers; the original owner frees"
            // design (drop_local for @copy is already a no-op). Emit an empty
            // helper so array/element drop call sites still link.
            if self.copy_structs.contains(name) {
                self.emit_line(&format!("define internal void @{drop_name}(ptr %ptr) {{"));
                self.emit_line("entry:");
                self.emit_line("  ret void");
                self.emit_line("}");
                self.emit_blank();
                continue;
            }
            if !has_heap_fields(fields) {
                // A struct with no heap FIELDS needs no per-field drop work, but
                // `__kryos_drop_<name>` is still the helper called on the
                // struct's own heap BOX -- e.g. emit_aggregate_array boxes every
                // aggregate array element via `kryos_calloc` (see
                // emit_aggregate_array's `{elem_ty} starts_with('{'|'['|'%')`
                // branch) and emit_array_drop calls this helper per element, and
                // enum-variant fields of Struct/Enum type are boxed the same way
                // and freed the same way (see the enum-variant field drop loop
                // above). Previously this branch emitted a bare `ret void`,
                // never freeing that box -- a leak for every all-scalar-field
                // struct used as an array element or boxed enum-variant payload
                // (confirmed via emitted IR: `kryos_calloc` per element paired
                // with an empty `__kryos_drop_<Flat>` stub, contrasted with a
                // struct that HAS heap fields, whose helper frees its own box
                // after dropping fields). Free the box here too -- there are no
                // fields to drop first, so this is just the final
                // `kryos_free(%ptr)` that the heap-fields branch below also
                // does. This is NOT called on stack allocas (drop_local calls
                // emit_struct_drop directly, not this helper -- see its callers)
                // and NOT called on @copy structs (handled by the branch above,
                // which is unconditionally a no-op since @copy fields are
                // shallow-shared), so there is no double-free/alloca-free risk.
                self.emit_line(&format!("define internal void @{drop_name}(ptr %ptr) {{"));
                self.emit_line("entry:");
                self.emit_line("  call void @kryos_free(ptr %ptr)");
                self.emit_line("  ret void");
                self.emit_line("}");
                self.emit_blank();
                continue;
            }
            self.emit_line(&format!("; Type drop helper for struct {name}"));
            let wrap = rec_types.contains(name);
            let drop_name = if wrap { format!("__kryos_dropb_{name}") } else { drop_name };
            self.emit_line(&format!("define internal void @{drop_name}(ptr %ptr) {{"));
            self.emit_line("entry:");
            // Null guard: unlike the enum-drop helpers below (which already
            // check `icmp eq ptr %ptr, null` before touching the pointer),
            // this struct helper unconditionally dereferenced %ptr to read
            // its first heap field -- a crash when called with a null/stale
            // box (e.g. a zero-initialized `Result<Struct, _>` payload slot
            // whose scope-exit drop fires on a control-flow path that never
            // constructed it this time -- see gotcha #23 / the F1 fix in
            // kryos-mir/src/lower.rs). Matching the enum helpers' guard here
            // makes a null-pointer call site a safe no-op instead of an
            // access violation, independent of that MIR-level fix.
            let struct_null_chk = self.next_temp();
            self.emit_line(&format!("  {struct_null_chk} = icmp eq ptr %ptr, null"));
            self.emit_line(&format!(
                "  br i1 {struct_null_chk}, label %struct_drop_ret_{name}, label %struct_drop_body_{name}"
            ));
            self.emit_line(&format!("struct_drop_body_{name}:"));
            // Shared-ownership bail-out, mirroring the Cranelift helper. A
            // struct box can have more than one owner (an array-of-structs dup
            // shares its elements), and this helper frees the struct's FIELDS
            // before the box -- so guarding only the box free let two owners
            // free the same `str`/array twice. `struct Tree { kids: [Tree] }`
            // corrupted the heap that way. Consume an extra owner and return.
            {
                let shared = self.next_temp();
                self.emit_line(&format!(
                    "  {shared} = call i64 @kryos_struct_release_shared(ptr %ptr)"
                ));
                let is_shared = self.next_temp();
                self.emit_line(&format!("  {is_shared} = icmp ne i64 {shared}, 0"));
                self.emit_line(&format!(
                    "  br i1 {is_shared}, label %struct_drop_ret_{name}, label %struct_drop_owned_{name}"
                ));
                self.emit_line(&format!("struct_drop_owned_{name}:"));
            }

            // Delegate to emit_struct_drop, which uses struct-indexed GEP
            // (`getelementptr %Name, ptr val, i32 0, i32 idx`) so multi-word
            // fields (inline enums, nested non-copy structs) are addressed at
            // their real byte offset -- and treats nested struct/enum fields
            // as the INLINE sub-objects they actually are, not boxed pointers.
            // This used to be a hand-rolled loop here with a flat i64-stride
            // GEP (wrong offset once any field is >1 slot) that ALSO loaded a
            // `ptr` for nested Struct fields and freed it as if it were a
            // separate allocation -- for `[Outer]` where `Outer` has a
            // non-copy nested struct field, that read the nested struct's own
            // field bytes (e.g. a str pointer) as a fake base pointer and
            // freed garbage, segfaulting at array-element teardown. Reusing
            // emit_struct_drop (already exercised by the arc-drop helpers)
            // fixes both the offset and the boxing bug in one place instead
            // of duplicating (and re-diverging) the field-drop logic.
            let dummy = MirFunction {
                name: String::new(),
                params: Vec::new(),
                ret_ty: MirType::I64,
                blocks: Vec::new(),
                locals: Vec::new(),
                attributes: MirAttributes::default(),
                source_file: None,
                source_line: 0,
            };
            self.emit_struct_drop("%ptr", name, &dummy);

            self.emit_line("  call void @kryos_free(ptr %ptr)");
            self.emit_line(&format!("  br label %struct_drop_ret_{name}"));
            self.emit_line(&format!("struct_drop_ret_{name}:"));
            self.emit_line("  ret void");
            self.emit_line("}");
            self.emit_blank();
            if wrap {
                self.emit_drop_wrapper(name);
            }
        }

        // Enum drop helpers.
        for (name, variants) in &enum_defs {
            // A tuple payload counts (1.4.1 round 10, finding 10): an array
            // element or field `Option<(str, [str])>` dropped through this
            // helper leaked the tuple, its leaves and the enum box.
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
            // Always emit a drop helper for every enum, even when no fields
            // need recursive cleanup. Array-of-enum drop loops call this
            // unconditionally; a missing symbol would break linking.
            let drop_name = format!("__kryos_drop_{name}");
            // A self-recursive enum (`Cons(i64, L)`) is dropped by a loop, not
            // by recursion: the last self-typed field of the active variant is
            // carried to the next iteration through a slot, so a 1M-node list
            // drops in constant stack instead of overflowing it (A9).
            let self_rec = has_droppable
                && variants
                    .iter()
                    .any(|v| v.fields.iter().any(|f| matches!(f, MirType::Enum(n) if n == name)));
            let wrap = has_droppable && rec_types.contains(name);
            let drop_name = if wrap { format!("__kryos_dropb_{name}") } else { drop_name };
            self.emit_line(&format!("; Type drop helper for enum {name}"));
            if self_rec {
                self.emit_line(&format!("define internal void @{drop_name}(ptr %ptr_in) {{"));
            } else {
                self.emit_line(&format!("define internal void @{drop_name}(ptr %ptr) {{"));
            }
            self.emit_line("entry:");

            if !has_droppable {
                // Stub: enum has no droppable fields. Release the buffer, which
                // is an ARC block on some paths and a `kryos_calloc` box on
                // others (an array literal's element): `kryos_arc_release`
                // alone ignored the latter, one box leaked per element (V38-7).
                let nck = self.next_temp();
                self.emit_line(&format!("  {nck} = icmp eq ptr %ptr, null"));
                self.emit_line(&format!(
                    "  br i1 {nck}, label %stub_ret_{name}, label %stub_rel_{name}"
                ));
                self.emit_line(&format!("stub_rel_{name}:"));
                self.emit_line("  call void @kryos_enum_box_release(ptr %ptr)");
                self.emit_line(&format!("  br label %stub_ret_{name}"));
                self.emit_line(&format!("stub_ret_{name}:"));
                self.emit_line("  ret void");
                self.emit_line("}");
                self.emit_blank();
                continue;
            }

            let uid = self.temp_counter;
            self.temp_counter += 1;
            if self_rec {
                self.emit_line(&format!("  %edrop_slot_{uid} = alloca ptr"));
                self.emit_line(&format!("  br label %edrop_loop_{uid}"));
                self.emit_line(&format!("edrop_loop_{uid}:"));
                self.emit_line(&format!(
                    "  %ptr = phi ptr [ %ptr_in, %entry ], [ %edrop_nx_{uid}, %edrop_merge_{uid} ]"
                ));
            }
            // Shared-ownership bail-out, same as the struct helper. An
            // array-of-enums dup (`T.N([T.Nm(..)])` copies its array payload
            // with kryos_array_dup, kind 4) retains each element BOX, so two
            // arrays own one box; without this both freed its payload.
            {
                let nck = self.next_temp();
                self.emit_line(&format!("  {nck} = icmp eq ptr %ptr, null"));
                self.emit_line(&format!(
                    "  br i1 {nck}, label %edrop_ret_{uid}, label %edrop_chk_{uid}"
                ));
                self.emit_line(&format!("edrop_chk_{uid}:"));
                let shared = self.next_temp();
                self.emit_line(&format!(
                    "  {shared} = call i64 @kryos_struct_release_shared(ptr %ptr)"
                ));
                let is_shared = self.next_temp();
                self.emit_line(&format!("  {is_shared} = icmp ne i64 {shared}, 0"));
                self.emit_line(&format!(
                    "  br i1 {is_shared}, label %edrop_ret_{uid}, label %edrop_body_{uid}"
                ));
                self.emit_line(&format!("edrop_ret_{uid}:"));
                self.emit_line("  ret void");
                self.emit_line(&format!("edrop_body_{uid}:"));
            }
            if self_rec {
                self.emit_line(&format!("  store ptr null, ptr %edrop_slot_{uid}"));
            }
            let tag_tmp = self.next_temp();
            self.emit_line(&format!("  {tag_tmp} = load i64, ptr %ptr"));

            let merge_label = format!("edrop_merge_{uid}");
            let mut prev_skip_label = String::new();

            for (idx, variant) in variants.iter().enumerate() {
                let droppable: Vec<(usize, &MirType)> = variant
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
                if droppable.is_empty() {
                    continue;
                }

                let var_label = format!("edrop_v{idx}_{uid}");
                let skip_label = format!("edrop_skip{idx}_{uid}");

                if !prev_skip_label.is_empty() {
                    // We're already in the previous skip block.
                } else {
                    // First variant check - we're in entry.
                }

                let cmp = self.next_temp();
                self.emit_line(&format!("  {cmp} = icmp eq i64 {tag_tmp}, {idx}"));
                self.emit_line(&format!(
                    "  br i1 {cmp}, label %{var_label}, label %{skip_label}"
                ));

                self.emit_line(&format!("{var_label}:"));
                let defer_fi = if self_rec {
                    droppable
                        .iter()
                        .rev()
                        .find(|(_, t)| matches!(t, MirType::Enum(n) if n == name))
                        .map(|(i, _)| *i)
                } else {
                    None
                };
                for (fi, fty) in &droppable {
                    let offset = fi + 1;
                    let fgep = self.next_temp();
                    self.emit_line(&format!(
                        "  {fgep} = getelementptr i64, ptr %ptr, i64 {offset}"
                    ));
                    let fval = self.next_temp();
                    match *fty {
                        MirType::Str => {
                            self.emit_line(&format!("  {fval} = load ptr, ptr {fgep}"));
                            self.emit_line(&format!("  call void @kryos_string_free(ptr {fval})"));
                        }
                        MirType::Array(ref elem, _) => {
                            // Element-aware, rc-guarded, like a local's array
                            // drop: a bare kryos_array_free leaked every
                            // element box of `T.Nm(s, [T.L(1)])`'s `[T]`.
                            self.emit_line(&format!("  {fval} = load ptr, ptr {fgep}"));
                            let dummy = MirFunction {
                                name: String::new(),
                                params: Vec::new(),
                                ret_ty: MirType::I64,
                                blocks: Vec::new(),
                                locals: Vec::new(),
                                attributes: MirAttributes::default(),
                                source_file: None,
                                source_line: 0,
                            };
                            self.emit_array_drop(&fval, elem, &dummy);
                        }
                        MirType::Map { key, value } => {
                            self.emit_line(&format!("  {fval} = load i64, ptr {fgep}"));
                            let (k, v) = (key.as_ref().clone(), value.as_ref().clone());
                            self.emit_map_free(&fval, &k, &v);
                        }
                        MirType::Function { .. } | MirType::Shared(_) | MirType::DynTrait(_) => {
                            self.emit_line(&format!("  {fval} = load ptr, ptr {fgep}"));
                            self.emit_line(&format!("  call void @kryos_arc_release(ptr {fval})"));
                        }
                        MirType::Enum(_) if defer_fi == Some(*fi) => {
                            self.emit_line(&format!("  {fval} = load ptr, ptr {fgep}"));
                            self.emit_line(&format!("  store ptr {fval}, ptr %edrop_slot_{uid}"));
                        }
                        // A tuple payload box: the last owner releases its
                        // leaves and frees it (as emit_enum_drop_inner does).
                        MirType::Tuple(ref tes) => {
                            let tty = self.sig_ty_to_llvm(fty);
                            if tty.starts_with('{') {
                                let tes = tes.clone();
                                self.emit_line(&format!("  {fval} = load ptr, ptr {fgep}"));
                                let sh = self.next_temp();
                                let is_sh = self.next_temp();
                                let tu = self.temp_counter;
                                self.temp_counter += 1;
                                let own = format!("etup_own_{tu}");
                                let end = format!("etup_end_{tu}");
                                self.emit_line(&format!("  {sh} = call i64 @kryos_struct_release_shared(ptr {fval})"));
                                self.emit_line(&format!("  {is_sh} = icmp ne i64 {sh}, 0"));
                                self.emit_line(&format!("  br i1 {is_sh}, label %{end}, label %{own}"));
                                self.emit_line(&format!("{own}:"));
                                let dummy = MirFunction {
                                    name: String::new(),
                                    params: Vec::new(),
                                    ret_ty: MirType::I64,
                                    blocks: Vec::new(),
                                    locals: Vec::new(),
                                    attributes: MirAttributes::default(),
                                    source_file: None,
                                    source_line: 0,
                                };
                                self.emit_tuple_drop(&fval, &tty, &tes, &dummy);
                                self.emit_line(&format!("  call void @kryos_free(ptr {fval})"));
                                self.emit_line(&format!("  br label %{end}"));
                                self.emit_line(&format!("{end}:"));
                            }
                        }
                        MirType::Struct(ref n) | MirType::Enum(ref n)
                            // Skip a nested field whose type is an UNRESOLVED
                            // generic placeholder (e.g. `Result<U, E>`
                            // monomorphized with U unbound because a closure --
                            // an untyped `fn` -- was passed as the mapping fn):
                            // `__kryos_drop_U` is never defined, so the call was
                            // an undefined symbol (AOT build fail). The field is
                            // carried as an opaque i64 slot with no drop helper.
                            if (self.struct_defs.contains_key(n)
                                || self.enum_defs.contains_key(n))
                            => {
                                let nested = format!("__kryos_drop_{n}");
                                self.emit_line(&format!("  {fval} = load ptr, ptr {fgep}"));
                                // V37-9: a plain enum's payload box is a
                                // `kryos_calloc` box the ARC stub ignores.
                                if matches!(*fty, MirType::Enum(_)) && self.enum_is_plain(n) {
                                    self.emit_line(&format!("  call void @kryos_free(ptr {fval})"));
                                } else {
                                    self.emit_line(&format!("  call void @{nested}(ptr {fval})"));
                                }
                            }
                        _ => {}
                    }
                }
                self.emit_line(&format!("  br label %{merge_label}"));

                self.emit_line(&format!("{skip_label}:"));
                prev_skip_label = skip_label;
            }

            self.emit_line(&format!("  br label %{merge_label}"));
            self.emit_line(&format!("{merge_label}:"));
            self.emit_line("  call void @kryos_free(ptr %ptr)");
            if self_rec {
                self.emit_line(&format!("  %edrop_nx_{uid} = load ptr, ptr %edrop_slot_{uid}"));
                self.emit_line(&format!("  %edrop_more_{uid} = icmp ne ptr %edrop_nx_{uid}, null"));
                self.emit_line(&format!(
                    "  br i1 %edrop_more_{uid}, label %edrop_loop_{uid}, label %edrop_end_{uid}"
                ));
                self.emit_line(&format!("edrop_end_{uid}:"));
            }
            self.emit_line("  ret void");
            self.emit_line("}");
            self.emit_blank();
            if wrap {
                self.emit_drop_wrapper(name);
            }
        }
    }

    /// Emit per-enum "dup fields" helpers: `__kryos_dup_fields_<Enum>(ptr)`
    /// gives an ALREADY-BOXED enum its own independent reference to any
    /// heap-typed (str/array) payload field of its CURRENT (runtime) active
    /// variant, by mutating the box's fields in place. Mirrors
    /// `__kryos_drop_<Enum>`'s tag-switch structure exactly (same field
    /// offsets, same per-variant reachability), but clones/dups instead of
    /// freeing, and stores the result back into the same slot instead of
    /// releasing it.
    ///
    /// Used at the ONE site (so far) that boxes an already-existing enum
    /// SSA aggregate value fresh onto the heap via a raw bit-copy with no
    /// per-field dup of its own: `push`'s aggregate-element path
    /// (`kryos-codegen-llvm`'s `"push"` builtin arm) boxes whatever `[Value]`
    /// element it is given via `kryos_calloc` + `store`, which -- unlike
    /// `RValue::EnumVariant` construction (5c611fa, which already dups
    /// heap-typed fields at the point a NEW variant is built) -- copies the
    /// aggregate's raw bytes untouched. If that aggregate came from a
    /// shared/unretained container read (e.g. `eval()` forwarding whatever
    /// `env_lookup` read out of an env-frame map, gotcha #23's "shared
    /// handle" policy) rather than a fresh construction, the payload pointer
    /// is now aliased by two independent owners with only one increment
    /// ever having happened -- LEDGER item 44's AOT residual. This helper
    /// closes that gap without needing to know which variant is active
    /// until runtime (unlike the construction-site fix, which knows the
    /// variant statically from `variant_idx`).
    fn emit_enum_dup_field_helpers(&mut self) {
        let enum_defs: Vec<(String, Vec<EnumVariantDef>)> = self
            .enum_defs
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        fn dupable_fields(fields: &[MirType]) -> Vec<(usize, &MirType)> {
            fields
                .iter()
                .enumerate()
                .filter(|(_, f)| matches!(f, MirType::Str | MirType::Array(_, _)))
                .collect()
        }

        for (name, variants) in &enum_defs {
            let has_dupable = variants
                .iter()
                .any(|v| !dupable_fields(&v.fields).is_empty());
            let dup_name = format!("__kryos_dup_fields_{name}");
            self.emit_line(&format!("; Enum dup-fields helper for {name}"));
            self.emit_line(&format!("define internal void @{dup_name}(ptr %ptr) {{"));
            self.emit_line("entry:");

            if !has_dupable {
                self.emit_line("  ret void");
                self.emit_line("}");
                self.emit_blank();
                continue;
            }

            let nck = self.next_temp();
            self.emit_line(&format!("  {nck} = icmp eq ptr %ptr, null"));
            self.emit_line(&format!(
                "  br i1 {nck}, label %edup_ret_{name}, label %edup_body_{name}"
            ));
            self.emit_line(&format!("edup_body_{name}:"));

            let uid = self.temp_counter;
            self.temp_counter += 1;
            let tag_tmp = self.next_temp();
            self.emit_line(&format!("  {tag_tmp} = load i64, ptr %ptr"));
            let merge_label = format!("edup_merge_{uid}");

            for (idx, variant) in variants.iter().enumerate() {
                let dupable = dupable_fields(&variant.fields);
                if dupable.is_empty() {
                    continue;
                }
                let var_label = format!("edup_v{idx}_{uid}");
                let skip_label = format!("edup_skip{idx}_{uid}");

                let cmp = self.next_temp();
                self.emit_line(&format!("  {cmp} = icmp eq i64 {tag_tmp}, {idx}"));
                self.emit_line(&format!(
                    "  br i1 {cmp}, label %{var_label}, label %{skip_label}"
                ));

                self.emit_line(&format!("{var_label}:"));
                for (fi, fty) in &dupable {
                    let offset = fi + 1;
                    let fgep = self.next_temp();
                    self.emit_line(&format!(
                        "  {fgep} = getelementptr i64, ptr %ptr, i64 {offset}"
                    ));
                    let fval = self.next_temp();
                    self.emit_line(&format!("  {fval} = load ptr, ptr {fgep}"));
                    let cloned = self.next_temp();
                    match *fty {
                        MirType::Str => {
                            self.emit_line(&format!(
                                "  {cloned} = call ptr @kryos_string_clone(ptr {fval})"
                            ));
                        }
                        MirType::Array(elem_ty, _) => {
                            let elem_kind = array_dup_kind(elem_ty.as_ref());
                            if elem_kind == 0 {
                                self.emit_line(&format!(
                                    "  {cloned} = call ptr @kryos_array_clone(ptr {fval})"
                                ));
                            } else {
                                self.emit_line(&format!(
                                    "  {cloned} = call ptr @kryos_array_dup(ptr {fval}, i64 {elem_kind})"
                                ));
                            }
                        }
                        _ => unreachable!("dupable_fields only yields Str/Array"),
                    }
                    self.emit_line(&format!("  store ptr {cloned}, ptr {fgep}"));
                }
                self.emit_line(&format!("  br label %{merge_label}"));
                self.emit_line(&format!("{skip_label}:"));
            }

            self.emit_line(&format!("  br label %{merge_label}"));
            self.emit_line(&format!("{merge_label}:"));
            self.emit_line(&format!("  br label %edup_ret_{name}"));
            self.emit_line(&format!("edup_ret_{name}:"));
            self.emit_line("  ret void");
            self.emit_line("}");
            self.emit_blank();
        }
    }

    /// The `__kryos_mapval_tdrop_<T>` helpers `emit_map_free` referenced: one
    /// reference to a tuple map value (an arc box holding the inline tuple),
    /// released like a replaced one (`DropIfNe` via_map): the last owner drops
    /// the elements, then the box. A helper's body can reference another.
    fn emit_mapval_tuple_drops(&mut self) {
        let dummy = MirFunction {
            name: String::new(),
            params: Vec::new(),
            ret_ty: MirType::I64,
            blocks: Vec::new(),
            locals: Vec::new(),
            attributes: MirAttributes::default(),
            source_file: None,
            source_line: 0,
        };
        while let Some(i) = self.mapval_tuple_drops.iter().position(|(_, _, done)| !done) {
            self.mapval_tuple_drops[i].2 = true;
            let (name, ty) = (self.mapval_tuple_drops[i].0.clone(), self.mapval_tuple_drops[i].1.clone());
            // A `shared` array / map payload's typed drop
            // (`kryos_mir::ir::arc_payload_typed_drop`): run by the arc's last
            // release, it drops the handle in the 8-byte slot the way a local
            // of that type is dropped; the arc frees the block itself.
            if let MirType::Shared(payload) = &ty {
                self.emit_line(&format!("define internal void @{name}(ptr %ptr) {{"));
                self.emit_line("entry:");
                match payload.as_ref() {
                    MirType::Array(e, _) => {
                        self.emit_line("  %h = load ptr, ptr %ptr");
                        let e = e.as_ref().clone();
                        self.emit_array_drop("%h", &e, &dummy);
                    }
                    MirType::Map { key, value } => {
                        self.emit_line("  %h = load i64, ptr %ptr");
                        let (k, v) = (key.as_ref().clone(), value.as_ref().clone());
                        self.emit_map_free("%h", &k, &v);
                    }
                    _ => {}
                }
                self.emit_line("  ret void");
                self.emit_line("}");
                self.emit_blank();
                continue;
            }
            // An array map value whose elements own memory (same predicate):
            // released like an array local of its type, each element dropped.
            if let MirType::Array(e, _) = &ty {
                self.emit_line(&format!("define internal void @{name}(ptr %ptr) {{"));
                self.emit_line("entry:");
                let e = e.as_ref().clone();
                self.emit_array_drop("%ptr", &e, &dummy);
                self.emit_line("  ret void");
                self.emit_line("}");
                self.emit_blank();
                continue;
            }
            // A map-of-structs (or enums / tuples) map value
            // (`kryos_mir::ir::map_value_map_needs_typed_drop`): released like
            // a map local of its type, so each inner value gets its own drop.
            if let MirType::Map { key, value } = &ty {
                self.emit_line(&format!("define internal void @{name}(ptr %ptr) {{"));
                self.emit_line("entry:");
                self.emit_line("  %h = ptrtoint ptr %ptr to i64");
                let (k, v) = (key.as_ref().clone(), value.as_ref().clone());
                self.emit_map_free("%h", &k, &v);
                self.emit_line("  ret void");
                self.emit_line("}");
                self.emit_blank();
                continue;
            }
            let MirType::Tuple(tes) = &ty else { continue };
            let tty = self.sig_ty_to_llvm(&ty);
            self.emit_line(&format!("define internal void @{name}(ptr %ptr) {{"));
            self.emit_line("entry:");
            self.emit_line("  %isnull = icmp eq ptr %ptr, null");
            self.emit_line("  br i1 %isnull, label %done, label %body");
            self.emit_line("body:");
            self.emit_line("  %rc = call i64 @kryos_arc_ref_count(ptr %ptr)");
            self.emit_line("  %last = icmp sle i64 %rc, 1");
            self.emit_line("  br i1 %last, label %elems, label %rel");
            self.emit_line("elems:");
            self.emit_tuple_drop("%ptr", &tty, tes, &dummy);
            self.emit_line("  br label %rel");
            self.emit_line("rel:");
            self.emit_line("  call void @kryos_arc_release(ptr %ptr)");
            self.emit_line("  br label %done");
            self.emit_line("done:");
            self.emit_line("  ret void");
            self.emit_line("}");
            self.emit_blank();
        }
    }

    /// Emit per-struct "arc drop" helpers: `__kryos_arc_drop_<Struct>(ptr)`
    /// drops the struct's heap-owning fields (recursively releasing `Shared`
    /// children, dropping inline `Option<Shared>` payloads, etc.) WITHOUT
    /// freeing the struct allocation itself. These are registered as the
    /// `drop_fn` on `shared <struct>` arc blocks via `kryos_arc_set_drop`, so
    /// `kryos_arc_release` recurses: releasing a tree's root cascades through
    /// its children. (Distinct from `__kryos_drop_<Struct>`, which ALSO frees
    /// the struct box and is used for heap-boxed array elements -- reusing that
    /// here would double-free, since arc_release frees the block afterward.)
    /// Only emitted/used by code that uses `shared <struct>`; the self-host
    /// compiler does not, so this path cannot affect the bootstrap.
    fn emit_arc_drop_helpers(&mut self) {
        let dummy = MirFunction {
            name: String::new(),
            params: Vec::new(),
            ret_ty: MirType::I64,
            blocks: Vec::new(),
            locals: Vec::new(),
            attributes: MirAttributes::default(),
            source_file: None,
            source_line: 0,
        };
        let names: Vec<String> = self
            .struct_defs
            .keys()
            .filter(|n| n.as_str() != "Map")
            .cloned()
            .collect();
        for name in names {
            let drop_name = format!("__kryos_arc_drop_{name}");
            self.emit_line(&format!("define internal void @{drop_name}(ptr %ptr) {{"));
            self.emit_line("entry:");
            // emit_struct_drop drops the fields (no free); for @copy structs it
            // is a no-op-equivalent (shallow shared fields), which is correct
            // here since we never want to free the inline arc payload's box.
            if !self.copy_structs.contains(&name) {
                self.emit_struct_drop("%ptr", &name, &dummy);
            }
            self.emit_line("  ret void");
            self.emit_line("}");
            self.emit_blank();
            // A MAP's struct value is an arc box holding the struct (see the
            // map-insert boxing); `kryos_map_free_with` releases each one
            // through this: the fields, then the box -- the same sequence a
            // map-slot overwrite (DropIfNe via_map) uses.
            // 1.4.1: the fields go only with the box's LAST reference. A box
            // shared by two maps (a `spawn` map snapshot retains its struct
            // values) had its fields freed once per map.
            self.emit_line(&format!("define internal void @__kryos_mapval_drop_{name}(ptr %ptr) {{"));
            self.emit_line("entry:");
            self.emit_line("  %isnull = icmp eq ptr %ptr, null");
            self.emit_line("  br i1 %isnull, label %done, label %body");
            self.emit_line("body:");
            self.emit_line("  %rc = call i64 @kryos_arc_ref_count(ptr %ptr)");
            self.emit_line("  %last = icmp sle i64 %rc, 1");
            self.emit_line("  br i1 %last, label %fields, label %rel");
            self.emit_line("fields:");
            self.emit_line(&format!("  call void @{drop_name}(ptr %ptr)"));
            self.emit_line("  br label %rel");
            self.emit_line("rel:");
            self.emit_line("  call void @kryos_arc_release(ptr %ptr)");
            self.emit_line("  br label %done");
            self.emit_line("done:");
            self.emit_line("  ret void");
            self.emit_line("}");
            self.emit_blank();
        }
        // The enum analog: a map's enum value is an arc box holding the
        // inline `{ tag, words.. }`; released like a map-slot overwrite
        // releases one (payload, then the box).
        let enum_names: Vec<String> = self.enum_defs.keys().cloned().collect();
        for name in enum_names {
            // `shared <enum>`: the arc block holds the inline `{ tag, words.. }`.
            // Its drop function releases the active variant's payload (a
            // `shared` child, a string, ...) and leaves the block itself to
            // the arc free, as the struct helper above does.
            self.emit_line(&format!("define internal void @__kryos_arc_drop_{name}(ptr %ptr) {{"));
            self.emit_line("entry:");
            self.emit_enum_drop_payload("%ptr", &name, &dummy);
            self.emit_line("  ret void");
            self.emit_line("}");
            self.emit_blank();
            self.emit_line(&format!("define internal void @__kryos_mapval_drop_{name}(ptr %ptr) {{"));
            self.emit_line("entry:");
            self.emit_line("  %isnull = icmp eq ptr %ptr, null");
            self.emit_line("  br i1 %isnull, label %done, label %body");
            self.emit_line("body:");
            self.emit_line("  %rc = call i64 @kryos_arc_ref_count(ptr %ptr)");
            self.emit_line("  %last = icmp sle i64 %rc, 1");
            self.emit_line("  br i1 %last, label %payload, label %rel");
            self.emit_line("payload:");
            self.emit_enum_drop_payload("%ptr", &name, &dummy);
            self.emit_line("  br label %rel");
            self.emit_line("rel:");
            self.emit_line("  call void @kryos_arc_release(ptr %ptr)");
            self.emit_line("  br label %done");
            self.emit_line("done:");
            self.emit_line("  ret void");
            self.emit_line("}");
            self.emit_blank();
        }
    }

    // Main wrapper
    // -----------------------------------------------------------------------

    fn emit_main_wrapper(&mut self) {
        self.emit_line("; C-compatible main() entry point");
        self.emit_line("define i32 @main() {");
        self.emit_line("entry:");
        self.emit_line("  call void @kryos_rt_init()");
        self.emit_line("  call void @_kryos_main()");
        // Drain + join actor threads, then wait for spawned threads (no-op if
        // none of either). Actors first so their handlers finish before exit.
        self.emit_line("  call void @kryos_actor_wait_all()");
        self.emit_line("  call void @kryos_spawn_wait_all()");
        self.emit_line("  ret i32 0");
        self.emit_line("}");
        self.emit_blank();
    }

    /// Emit a tiny no-op function `@__kryos_dwarf_anchor` that carries
    /// a `DISubprogram` (!6) + `DILocation` (!8). LLVM strips orphan
    /// `!DICompileUnit` nodes - i.e. CUs not referenced by any
    /// instruction's `!dbg` - leaving only `.debug_frame`. Anchoring
    /// the CU on this dummy function preserves `.debug_info`,
    /// `.debug_line`, `.debug_str`, etc., so addr2line and gdb see
    /// the user's `.kry` source path.
    ///
    /// We retain the function via `@llvm.used` so opt/LTO cannot DCE it,
    /// which would also drop the metadata.
    fn emit_dwarf_anchor_fn(&mut self) {
        self.emit_blank();
        self.emit_line("; DWARF metadata anchor - keeps !DICompileUnit live.");
        self.emit_line("define internal void @__kryos_dwarf_anchor() !dbg !6 {");
        self.emit_line("entry:");
        self.emit_line("  ret void, !dbg !8");
        self.emit_line("}");
        self.emit_line(
            "@llvm.used = appending global [1 x ptr] [ptr @__kryos_dwarf_anchor], section \"llvm.metadata\"",
        );
        self.emit_blank();
    }

    // -----------------------------------------------------------------------
    // Pre-scan
    // -----------------------------------------------------------------------

    /// Walk a function to discover string constants and ARC usage.
    fn prescan_function(&mut self, func: &MirFunction) {
        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::Assign { value, .. } => self.prescan_rvalue(value),
                    Instruction::ArcRetain { .. } | Instruction::ArcRelease { .. } => {
                        self.needs_arc_runtime = true;
                    }
                    Instruction::Spawn { args, .. } => {
                        for a in args {
                            self.prescan_operand(a);
                        }
                    }
                    Instruction::ActorSpawn { state, .. } => {
                        self.prescan_operand(state);
                    }
                    Instruction::ActorSend { args, .. } => {
                        for a in args {
                            self.prescan_operand(a);
                        }
                    }
                    Instruction::ActorStateStore { value, .. } => {
                        self.prescan_operand(value);
                    }
                    Instruction::ActorStateLoad { .. } => {}
                    Instruction::StoreDeref { ptr, value } => {
                        self.prescan_operand(ptr);
                        self.prescan_operand(value);
                    }
                    Instruction::StoreField { object, value, .. } => {
                        self.prescan_operand(object);
                        self.prescan_operand(value);
                    }
                    Instruction::DropIfNe { new, .. } => {
                        self.prescan_operand(new);
                    }
                    Instruction::Drop { .. }
                    | Instruction::Nop
                    | Instruction::DebugLine(_)
                    | Instruction::Send { .. }
                    | Instruction::Receive { .. } => {}
                }
            }
            // Also scan terminator operands for constants (rare, but possible).
            self.prescan_terminator(&block.terminator);
        }
    }

    fn prescan_rvalue(&mut self, rv: &RValue) {
        match rv {
            RValue::ConstString(s) => {
                self.intern_string(s);
            }
            RValue::ArcAlloc { .. } => {
                self.needs_arc_runtime = true;
            }
            RValue::BinOp { left, right, .. } => {
                self.prescan_operand(left);
                self.prescan_operand(right);
            }
            RValue::UnOp { operand, .. } => self.prescan_operand(operand),
            RValue::Use(op) => self.prescan_operand(op),
            RValue::Call { func: fname, args } => {
                // `type_of` is resolved at emit time to an interned type-name
                // string constant (see the RValue::Call emission). Its string
                // globals are only emitted for names interned during THIS
                // prescan pass, so intern the full fixed set up front -- the
                // prescan has no `func`, so it can't resolve the one specific
                // name, and an emit-time intern would leave the global
                // undefined (`use of undefined value '@.str.N.hdr'`).
                if fname == "type_of" {
                    for name in TYPE_OF_NAMES {
                        self.intern_string(name);
                    }
                }
                for arg in args {
                    self.prescan_operand(arg);
                }
            }
            RValue::CallIndirect { callee, args } => {
                self.prescan_operand(callee);
                for arg in args {
                    self.prescan_operand(arg);
                }
            }
            RValue::Array(ops) | RValue::Tuple(ops) => {
                for op in ops {
                    self.prescan_operand(op);
                }
            }
            RValue::Struct { fields, .. } => {
                for (_, op) in fields {
                    self.prescan_operand(op);
                }
            }
            RValue::Field { object, .. } => self.prescan_operand(object),
            RValue::Index { object, index } => {
                self.prescan_operand(object);
                self.prescan_operand(index);
            }
            RValue::Cast { operand, .. } => self.prescan_operand(operand),
            RValue::EnumVariant { fields, .. } => {
                for op in fields {
                    self.prescan_operand(op);
                }
            }
            RValue::EnumTag { operand } => self.prescan_operand(operand),
            RValue::EnumPayload { operand, .. } => self.prescan_operand(operand),
            RValue::Closure { captures, .. } => {
                for cap in captures {
                    self.prescan_operand(cap);
                }
            }
            RValue::Map(entries) => {
                for (k, v) in entries {
                    self.prescan_operand(k);
                    self.prescan_operand(v);
                }
            }
            RValue::StringConcat(parts) => {
                for p in parts {
                    self.prescan_operand(p);
                }
            }
            RValue::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.prescan_operand(s);
                }
                if let Some(e) = end {
                    self.prescan_operand(e);
                }
            }
            RValue::AddrOf { .. } => {}
            RValue::Deref { operand } => self.prescan_operand(operand),
            RValue::Comptime(inner) => self.prescan_rvalue(inner),
            RValue::MakeTraitObject { value, .. } => self.prescan_operand(value),
            RValue::VtableCall { object, args, .. } => {
                self.prescan_operand(object);
                for arg in args {
                    self.prescan_operand(arg);
                }
            }
            RValue::ConstInt(_)
            | RValue::ConstFloat(_)
            | RValue::ConstBool(_)
            | RValue::ConstNone => {}
        }
    }

    fn prescan_operand(&mut self, op: &Operand) {
        if let Operand::Constant(Constant::Str(s)) = op {
            self.intern_string(s);
        }
    }

    fn prescan_terminator(&mut self, term: &Terminator) {
        match term {
            Terminator::Return(Some(op)) => self.prescan_operand(op),
            Terminator::Branch { cond, .. } => self.prescan_operand(cond),
            Terminator::Switch { value, .. } => self.prescan_operand(value),
            _ => {}
        }
    }

    /// Intern a string constant, returning its global name (e.g. `@.str.0`).
    fn intern_string(&mut self, s: &str) -> String {
        if let Some(name) = self.string_constants.get(s) {
            return name.clone();
        }
        let name = format!("@.str.{}", self.string_counter);
        self.string_counter += 1;
        self.string_constants.insert(s.to_string(), name.clone());
        name
    }

    // -----------------------------------------------------------------------
    // Function emission
    // -----------------------------------------------------------------------

    fn emit_function(&mut self, func: &MirFunction) -> Result<(), CodegenError> {
        self.emit_function_as(func, &func.name.clone())
    }

    /// Walk an MIR Operand and append any referenced LocalId to `acc`.
    fn collect_operand(op: &Operand, acc: &mut HashSet<u32>) {
        if let Operand::Local(id) = op {
            acc.insert(id.0);
        }
    }

    /// Walk an MIR RValue's operands.
    fn collect_rvalue_locals(rv: &RValue, acc: &mut HashSet<u32>) {
        match rv {
            RValue::Use(op) => Self::collect_operand(op, acc),
            RValue::BinOp { left, right, .. } => {
                Self::collect_operand(left, acc);
                Self::collect_operand(right, acc);
            }
            RValue::UnOp { operand, .. } => Self::collect_operand(operand, acc),
            RValue::Call { args, .. } => {
                for a in args {
                    Self::collect_operand(a, acc);
                }
            }
            RValue::CallIndirect { callee, args } => {
                Self::collect_operand(callee, acc);
                for a in args {
                    Self::collect_operand(a, acc);
                }
            }
            RValue::Tuple(elems) | RValue::Array(elems) => {
                for e in elems {
                    Self::collect_operand(e, acc);
                }
            }
            RValue::Struct { fields, .. } => {
                for (_, op) in fields {
                    Self::collect_operand(op, acc);
                }
            }
            RValue::StringConcat(parts) => {
                for p in parts {
                    Self::collect_operand(p, acc);
                }
            }
            RValue::Field { object, .. } => Self::collect_operand(object, acc),
            RValue::Index { object, index } => {
                Self::collect_operand(object, acc);
                Self::collect_operand(index, acc);
            }
            RValue::Cast { operand, .. } => Self::collect_operand(operand, acc),
            // The variants below MUST be enumerated exhaustively: the escape
            // analysis in `compute_stackable_locals` treats "not referenced by
            // this rvalue" as "does not escape here". A missing operand-bearing
            // arm would let an array escape (into a map / enum / closure / &ref)
            // undetected and be wrongly stack-promoted -> use-after-return UB.
            // No blanket `_` arm: a future RValue variant must fail to compile
            // until it is handled here.
            RValue::Map(pairs) => {
                for (k, v) in pairs {
                    Self::collect_operand(k, acc);
                    Self::collect_operand(v, acc);
                }
            }
            RValue::EnumVariant { fields, .. } => {
                for op in fields {
                    Self::collect_operand(op, acc);
                }
            }
            RValue::EnumTag { operand } => Self::collect_operand(operand, acc),
            RValue::EnumPayload { operand, .. } => Self::collect_operand(operand, acc),
            RValue::Closure { captures, .. } => {
                for op in captures {
                    Self::collect_operand(op, acc);
                }
            }
            RValue::ArcAlloc { inner } => Self::collect_operand(inner, acc),
            RValue::Deref { operand } => Self::collect_operand(operand, acc),
            RValue::AddrOf { local, .. } => {
                acc.insert(local.0);
            }
            RValue::Range { start, end, .. } => {
                if let Some(s) = start {
                    Self::collect_operand(s, acc);
                }
                if let Some(e) = end {
                    Self::collect_operand(e, acc);
                }
            }
            RValue::Comptime(inner) => Self::collect_rvalue_locals(inner, acc),
            RValue::MakeTraitObject { value, .. } => Self::collect_operand(value, acc),
            RValue::VtableCall { object, args, .. } => {
                Self::collect_operand(object, acc);
                for op in args {
                    Self::collect_operand(op, acc);
                }
            }
            // Operand-free variants (no locals referenced).
            RValue::ConstInt(_)
            | RValue::ConstFloat(_)
            | RValue::ConstBool(_)
            | RValue::ConstString(_)
            | RValue::ConstNone => {}
        }
    }

    /// Walk an MIR Instruction's operands.
    fn collect_operand_locals(inst: &Instruction, acc: &mut HashSet<u32>) {
        match inst {
            Instruction::Assign { value, .. } => Self::collect_rvalue_locals(value, acc),
            Instruction::ArcRetain { ptr } | Instruction::ArcRelease { ptr } => {
                acc.insert(ptr.0);
            }
            Instruction::Drop { local } => {
                acc.insert(local.0);
            }
            Instruction::DropIfNe { old, new, .. } => {
                acc.insert(old.0);
                Self::collect_operand(new, acc);
            }
            Instruction::StoreField { object, value, .. } => {
                Self::collect_operand(object, acc);
                Self::collect_operand(value, acc);
            }
            Instruction::StoreDeref { ptr, value } => {
                Self::collect_operand(ptr, acc);
                Self::collect_operand(value, acc);
            }
            Instruction::Spawn { args, .. } => {
                for a in args {
                    Self::collect_operand(a, acc);
                }
            }
            Instruction::Send { channel, value } => {
                acc.insert(channel.0);
                acc.insert(value.0);
            }
            Instruction::Receive { channel, .. } => {
                acc.insert(channel.0);
            }
            Instruction::ActorSpawn { state, .. } => Self::collect_operand(state, acc),
            Instruction::ActorSend { actor, args, .. } => {
                acc.insert(actor.0);
                for a in args {
                    Self::collect_operand(a, acc);
                }
            }
            Instruction::ActorStateLoad { state_ptr, .. } => {
                acc.insert(state_ptr.0);
            }
            Instruction::ActorStateStore { state_ptr, value, .. } => {
                acc.insert(state_ptr.0);
                Self::collect_operand(value, acc);
            }
            Instruction::Nop | Instruction::DebugLine(_) => {}
        }
    }

    /// Walk an MIR Terminator's operands.
    fn collect_terminator_locals(term: &Terminator, acc: &mut HashSet<u32>) {
        match term {
            Terminator::Return(Some(op)) => Self::collect_operand(op, acc),
            Terminator::Branch { cond, .. } => Self::collect_operand(cond, acc),
            Terminator::Switch { value, .. } => {
                Self::collect_operand(value, acc);
            }
            _ => {}
        }
    }

    /// Compute the set of locals that are safe to stack-promote.
    ///
    /// A local L is stackable iff ALL of:
    ///   1. MirType::Array(_, Some(n)) with n <= 64.
    ///   2. Assigned exactly once via RValue::Array literal.
    ///   3. Every reference to L in any instruction is one of the strictly
    ///      allowed forms (see body). Any other reference = escape = not stackable.
    ///   4. No terminator references L.
    fn compute_stackable_locals(func: &MirFunction) -> HashSet<u32> {
        // Step 1: find candidates - fixed-size array locals with n <= 64
        // that are assigned exactly once with an Array literal.
        let mut candidates: HashSet<u32> = HashSet::new();
        // Track size n for each candidate.
        let mut cand_sizes: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();

        // First pass: find singly-assigned Array-literal locals of fixed size.
        let mut assign_count: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
        let mut is_array_literal: std::collections::HashMap<u32, bool> = std::collections::HashMap::new();

        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::Assign { dest, value: RValue::Array(_) } = inst {
                    *assign_count.entry(dest.0).or_insert(0) += 1;
                    is_array_literal.insert(dest.0, true);
                } else if let Instruction::Assign { dest, .. } = inst {
                    *assign_count.entry(dest.0).or_insert(0) += 1;
                }
            }
        }

        for local in &func.locals {
            let id = local.id.0;
            // Must be fixed-size array type.
            // Scalar elements only: a stack array's Drop is skipped entirely,
            // so heap elements (`[p, p]` of a struct, each slot holding its own
            // reference) were never released.
            let n = match &local.ty {
                MirType::Array(elem, Some(n))
                    if *n <= 64
                        && matches!(
                            elem.as_ref(),
                            MirType::I64
                                | MirType::I32
                                | MirType::I16
                                | MirType::I8
                                | MirType::U64
                                | MirType::U32
                                | MirType::U16
                                | MirType::U8
                                | MirType::F64
                                | MirType::F32
                                | MirType::Bool
                        ) =>
                {
                    *n
                }
                _ => continue,
            };
            // Must be assigned exactly once with an Array literal.
            if assign_count.get(&id).copied() != Some(1) {
                continue;
            }
            if !is_array_literal.get(&id).copied().unwrap_or(false) {
                continue;
            }
            candidates.insert(id);
            cand_sizes.insert(id, n);
        }

        if candidates.is_empty() {
            return HashSet::new();
        }

        // Step 2: scan every instruction for references to each candidate.
        // For each reference, check it is in an allowed position; otherwise
        // remove the candidate from the stackable set.
        let mut disqualified: HashSet<u32> = HashSet::new();

        for block in &func.blocks {
            for inst in &block.instructions {
                // Collect ALL locals referenced by this instruction.
                let mut refs: HashSet<u32> = HashSet::new();
                Self::collect_operand_locals(inst, &mut refs);

                // For each candidate that appears in this instruction, verify
                // the instruction is in one of the strictly allowed forms.
                for &cand in refs.iter().filter(|id| candidates.contains(*id)) {
                    if disqualified.contains(&cand) {
                        continue;
                    }
                    let allowed = Self::is_allowed_array_use(inst, cand);
                    if !allowed {
                        disqualified.insert(cand);
                    }
                }
            }
            // No terminator may reference a candidate.
            let mut term_refs: HashSet<u32> = HashSet::new();
            Self::collect_terminator_locals(&block.terminator, &mut term_refs);
            for &cand in term_refs.iter().filter(|id| candidates.contains(*id)) {
                disqualified.insert(cand);
            }
        }

        candidates
            .into_iter()
            .filter(|id| !disqualified.contains(id))
            .collect()
    }

    /// Returns true if `inst` references local `cand` only in an allowed
    /// position for a stack-promoted array.  The allowed positions are:
    ///   - The defining `Assign { dest: cand, value: Array(_) }`
    ///   - Index read: `Assign { _, RValue::Index { object: Local(cand), index } }`
    ///     where index != cand.
    ///   - Array set: `Assign { _, RValue::Call { func: "kryos_array_set",
    ///     args: [Local(cand), idx, val] } }` where idx != cand and val != cand.
    ///   - Len: `Assign { _, RValue::Call { func: "len" | "kryos_array_len",
    ///     args: [Local(cand)] } }`
    ///   - Drop: `Instruction::Drop { local: cand }`
    ///   - ArcRetain/ArcRelease: `{ ptr: cand }`
    fn is_allowed_array_use(inst: &Instruction, cand: u32) -> bool {
        match inst {
            // Defining assignment: allowed.
            Instruction::Assign {
                dest,
                value: RValue::Array(_),
            } if dest.0 == cand => true,

            // Index read: allowed only if cand is the object, not the index.
            Instruction::Assign {
                value: RValue::Index { object, index },
                ..
            } => {
                // cand must appear only as object, not as index.
                let obj_is_cand = matches!(object, Operand::Local(id) if id.0 == cand);
                let idx_is_cand = matches!(index, Operand::Local(id) if id.0 == cand);
                // If cand is referenced here, it must be the object only.
                obj_is_cand && !idx_is_cand
            }

            // kryos_array_set: allowed only if cand is args[0].
            Instruction::Assign {
                value: RValue::Call { func, args },
                ..
            } if func == "kryos_array_set" => {
                // args[0] must be cand; args[1] and args[2] must not be cand.
                let arg0_is_cand = args
                    .first()
                    .map(|a| matches!(a, Operand::Local(id) if id.0 == cand))
                    .unwrap_or(false);
                let other_args_cand = args
                    .iter()
                    .skip(1)
                    .any(|a| matches!(a, Operand::Local(id) if id.0 == cand));
                arg0_is_cand && !other_args_cand
            }

            // len / kryos_array_len: allowed if the single arg is cand.
            Instruction::Assign {
                value: RValue::Call { func, args },
                ..
            } if func == "len" || func == "kryos_array_len" => {
                args.len() == 1
                    && matches!(args[0], Operand::Local(id) if id.0 == cand)
            }

            // Drop: allowed (we suppress the free).
            Instruction::Drop { local } if local.0 == cand => true,

            // ArcRetain/ArcRelease: allowed (we suppress).
            Instruction::ArcRetain { ptr } | Instruction::ArcRelease { ptr }
                if ptr.0 == cand =>
            {
                true
            }

            // Any other instruction that references cand = escape.
            _ => false,
        }
    }

    fn emit_function_as(&mut self, func: &MirFunction, name: &str) -> Result<(), CodegenError> {
        self.cur_emit_fn = name.to_string();
        // Compute stack-promotable locals before any emission so we can gate
        // on `self.stackable_locals` inside emit_aggregate_array, Drop, etc.
        self.stackable_locals = Self::compute_stackable_locals(func);
        self.owned_copy_locals =
            kryos_mir::copy_own::owned_copy_locals(func, &self.copy_structs, &self.struct_defs);

        let fn_text_start = self.output.len();
        // Build the local type map for this function.
        self.local_types.clear();
        self.value_types.clear();
        for local in &func.locals {
            let llvm_ty = match &local.ty {
                MirType::Enum(name) => {
                    let max = self.enum_max_fields(name);
                    self.enum_llvm_type(name, max)
                }
                // A `Struct(name)` that actually names an ENUM (array-element and
                // some inferred locals carry an enum value as Struct) must render
                // as the enum aggregate `{ i64, <payloads> }`, not the bare named
                // `%name` -- which is never declared, so `load %E` / `extractvalue
                // %E` fail ("not a first class type"). enum_tag/enum_payload and
                // the array-element unbox all read this via operand_type.
                MirType::Struct(name) if self.enum_defs.contains_key(name) => {
                    let max = self.enum_max_fields(name);
                    self.enum_llvm_type(name, max)
                }
                other => mir_type_to_llvm(other),
            };
            self.local_types.insert(local.id.0, llvm_ty);
        }

        // Detect which locals need alloca/store/load: mutable, assigned >1 time,
        // OR used in a block other than the one they are defined in. The last
        // case is required for SSA validity -- a directly-named `%_N` value
        // defined in block A but used in block B that A does not dominate fails
        // LLVM's "instruction does not dominate all uses" (e.g. a value produced
        // in one match arm and consumed after the merge). Spilling it to an
        // `%_N.addr` alloca (store at def, load at each use) sidesteps dominance.
        self.mutable_locals.clear();
        self.global_struct_ptrs.clear();
        let mut assign_counts: HashMap<u32, u32> = HashMap::new();
        let mut def_block: HashMap<u32, usize> = HashMap::new();
        let mut use_blocks: HashMap<u32, HashSet<usize>> = HashMap::new();
        for (bi, block) in func.blocks.iter().enumerate() {
            for inst in &block.instructions {
                if let Instruction::Assign { dest, .. } = inst {
                    *assign_counts.entry(dest.0).or_insert(0) += 1;
                    def_block.entry(dest.0).or_insert(bi);
                }
                let mut used = HashSet::new();
                Self::collect_operand_locals(inst, &mut used);
                for u in used {
                    use_blocks.entry(u).or_default().insert(bi);
                }
            }
            let mut tused = HashSet::new();
            Self::collect_terminator_locals(&block.terminator, &mut tused);
            for u in tused {
                use_blocks.entry(u).or_default().insert(bi);
            }
        }
        for local in &func.locals {
            let id = local.id.0;
            let count = assign_counts.get(&id).copied().unwrap_or(0);
            let cross_block = match (def_block.get(&id), use_blocks.get(&id)) {
                (Some(&db), Some(ubs)) => ubs.iter().any(|&ub| ub != db),
                _ => false,
            };
            // A function PARAMETER's first "definition" comes from the ABI
            // entry (no MIR `Assign` instruction backs it), so `count` only
            // tallies REASSIGNMENTS after entry. For an ordinary local, one
            // Assign is the initial definition (fine as a plain SSA value);
            // for a param, that same single Assign redefines the register
            // the entry already bound -- e.g. a closure's captured-by-move
            // mutable variable becomes a synthesized param that the lambda
            // body reassigns (`count = count + 1`), which emitted `%_0 =
            // add i64 %_0, 1` and failed LLVM verification with "multiple
            // definition of local value" on `build --release`. Any
            // reassigned param needs the alloca/store/load treatment
            // regardless of how many times it's reassigned.
            let is_reassigned_param =
                count > 0 && func.params.iter().any(|p| p.local.0 == id);
            if local.mutable || count > 1 || cross_block || is_reassigned_param {
                self.mutable_locals.insert(id);
            }
        }
        // Aggregate (byval) parameters always get an alloca: params have no
        // body Assign so they never qualify above, and StoreField on a
        // non-mutable aggregate falls to the invalid `inttoptr %AggType`
        // path (param field mutation failed to compile). The alloca also
        // prevents an SSA double-definition when the body reassigns the
        // whole param (`p = S{..}` after the byval entry load).
        for p in &func.params {
            if self.param_agg_ty(name, &p.ty).is_some() {
                self.mutable_locals.insert(p.local.0);
            }
        }
        // Same for ANY aggregate-typed local that is the object of a
        // StoreField - e.g. the MIR inliner turns a callee's mutated param
        // into a single-assign temp copy, which the count-based rule above
        // leaves immutable; the store path then emits `inttoptr %AggType`.
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::StoreField {
                    object: Operand::Local(id),
                    ..
                } = inst
                {
                    let is_agg = func
                        .locals
                        .iter()
                        .find(|l| l.id == *id)
                        .is_some_and(|l| self.aggregate_llvm_ty(&l.ty).is_some());
                    if is_agg {
                        self.mutable_locals.insert(id.0);
                    }
                }
                // 1.4.1 round 32: a local whose `&mut` is taken is written
                // through the reference, so it lives in its alloca. A
                // single-assign `let x` got the temp-copy AddrOf path: the
                // write landed in the copy (`inc(&mut x)` left x at 1), and a
                // `str` store through it freed the text the local still read
                // and dropped again (a double free). JIT and Cranelift
                // already wrote the local itself.
                if let Instruction::Assign { value: RValue::AddrOf { local, mutable: true }, .. } = inst {
                    self.mutable_locals.insert(local.0);
                }
            }
        }

        let ret_agg = self.aggregate_llvm_ty(&func.ret_ty);
        let ret = if ret_agg.is_some() {
            "void".to_string()
        } else {
            self.sig_ty_to_llvm(&func.ret_ty)
        };
        let mut param_strs: Vec<String> = Vec::new();
        if let Some(ref agg) = ret_agg {
            param_strs.push(format!("ptr sret({agg}) %_sret"));
        }
        for (i, p) in func.params.iter().enumerate() {
            if let Some(agg) = self.param_agg_ty(name, &p.ty) {
                if func.attributes.mutated_capture_ptr_slots.contains(&(i as u32)) {
                    // Mutated struct capture: plain pointer, no `byval` --
                    // see `mutated_capture_ptr_slots`' doc comment and the
                    // matching non-copy prologue below. This function is
                    // only ever reached through its own `_env` thunk
                    // (mutating closures are excluded from the
                    // `closure_locals` direct-call path in kryos-mir), so
                    // changing this one param's ABI cannot affect any other
                    // caller.
                    param_strs.push(format!("ptr %_{}_arg", p.local.0));
                } else if name.starts_with("__spawn_") || name.starts_with("__coopspawn_") {
                    // Spawn wrappers are invoked ONLY by the runtime, which
                    // transmutes the function pointer and passes each captured
                    // env slot as one pointer-sized WORD. `ptr byval(T)` does
                    // not mean "pointer in a register" -- it is the by-value
                    // aggregate ABI, so on x86-64 SysV the aggregate travels
                    // in MEMORY and consumes no integer register. The callee
                    // then read its 16-byte enum from the stack (garbage) and
                    // took the NEXT declared param from the first integer
                    // register -- i.e. env slot 0, the boxed enum POINTER.
                    // `spawn { match spmsg { .. => send(spch, v) } }` therefore
                    // called `kryos_chan_send_i64` with the enum box address as
                    // its channel handle:
                    //
                    //   Invalid read of size 1 at kryos_chan_send
                    //     by kryos_chan_send_i64  by __spawn_6
                    //   Address is 28 bytes before a block of size 16
                    //
                    // and the matching `recv` blocked forever. A plain `ptr`
                    // is the ABI the runtime actually calls with: the boxed
                    // pointer arrives in a register and the prologue below
                    // loads the aggregate through it (which is what the body
                    // already expected). Keep this param OUT of
                    // `ptr_slot_local_ids` so that prologue load still runs.
                    param_strs.push(format!("ptr %_{}_arg", p.local.0));
                } else {
                    param_strs.push(format!("ptr byval({agg}) %_{}_arg", p.local.0));
                }
            } else {
                param_strs.push(format!("{} %_{}", self.sig_ty_to_llvm(&p.ty), p.local.0));
            }
        }
        let params = param_strs.join(", ");

        // Per-function DISubprogram emission. Each user function gets a
        // DISubprogram so addr2line and debugger backtraces resolve to
        // Kryos source file:line. We attach `!dbg !<dbg_md>` to the
        // `define` header and a matching `!dbg !<loc_md>` to every call
        // and ret inside via `dbg_suffix()`.
        let dbg_suffix_for_define: String =
            if self.should_emit_dwarf() {
                self.emitted_function_names.push(name.to_string());
                self.emitted_function_lines.push(func.source_line.max(1));
                // Reserve two consecutive metadata ids per function: one for
                // the DISubprogram and one for its DILocation. We compute
                // their final ids in `emit_dwarf_metadata`, but we need a
                // forward reference here. Encode as `subprogram_id`.
                // Layout (matches emit_dwarf_metadata):
                //   per function k (0-indexed in emitted_function_names):
                //     subprogram_md_id = 200 + 2*k
                //     location_md_id   = 200 + 2*k + 1
                // Base 200: ids !100-!104 are the FIXED TBAA nodes; starting
                // debug ids at 100 collided with them under -g ("Metadata id
                // is already used" -- the CodeView smoke failure).
                let k = self.emitted_function_names.len() - 1;
                let sub_id = 200 + 2 * k as u32;
                let loc_id = sub_id + 1;
                self.current_fn_dbg_md = Some(sub_id);
                self.current_fn_loc_md = Some(loc_id);
                format!(" !dbg !{}", sub_id)
            } else {
                self.current_fn_dbg_md = None;
                self.current_fn_loc_md = None;
                String::new()
            };
        // User functions get `internal` linkage so their names cannot collide
        // with libc / system DLL symbols. Without this, Kryos stdlib names
        // like `connect`, `bind`, `exit`, `read`, `write` (all valid Kryos
        // function names) clash with the C runtime at link time:
        //   error LNK2005: connect already defined in foo.o
        //                  (ws2_32.dll already exports `connect`)
        // `main` is the program entry point and must stay external. Everything
        // else is module-local; the Kryos compiler emits the whole program
        // as a single LLVM module so internal linkage doesn't break cross-fn
        // references.
        let linkage = if name == "main" { "" } else { "internal " };
        // A user function that shares a name with a C library function
        // (`sin`, `cos`, `pow`, `abs`, ...) with the same signature is
        // recognised by LLVM as that libfunc and its calls are constant
        // folded / simplified to the REAL libm result (`fn sin(x) { return
        // 42.0 }` then `sin(1.0)` printed 0.8414... on AOT, 42 on JIT).
        // `nobuiltin` on the definition stops LLVM treating it as a library
        // builtin; it is a no-op for every name that is not a libfunc.
        let no_builtin = if name == "main" { "" } else { " nobuiltin" };
        self.emit_line(&format!(
            "define {linkage}{ret} @{name}({params}){no_builtin}{dbg_suffix_for_define} {{"
        ));

        // Detect TCO loops: if any other block branches back to bb0, we must
        // emit the param-spill + alloca init in a separate `entry:` block
        // (which falls through to bb0). Otherwise the back-edge re-executes
        // the `store %_0, ptr %_0.addr` and overwrites the updated value.
        let entry_id = func.blocks[0].id;
        let has_back_edge_to_entry = func.blocks.iter().skip(1).any(|b| match &b.terminator {
            Terminator::Goto(t) => *t == entry_id,
            Terminator::Branch { then_block, else_block, .. } => {
                *then_block == entry_id || *else_block == entry_id
            }
            _ => false,
        });

        let first_block = &func.blocks[0];
        if has_back_edge_to_entry {
            self.emit_line("entry:");
        } else {
            self.emit_line(&format!("bb{}:", first_block.id.0));
        }

        // Local ids of the mutated-struct-capture params (if any) whose
        // `.addr` must each ALIAS the incoming pointer instead of getting a
        // fresh alloca -- see `mutated_capture_ptr_slots`' doc comment.
        // Allocating (and, worse, zero-initializing -- see the match below)
        // a private slot for one would immediately stomp the caller's
        // persistent env block before the body ever reads the real
        // captured value.
        let ptr_slot_local_ids: HashSet<u32> = func
            .attributes
            .mutated_capture_ptr_slots
            .iter()
            .filter_map(|&idx| func.params.get(idx as usize))
            .map(|p| p.local.0)
            .collect();

        // Emit allocas for all mutable locals at the top of the entry block.
        // Use the resolved local_types so enums/aggregates get the correct
        // backing storage size (e.g. `alloca { i64, i64 }`, not `alloca i64`).
        let _param_ids: HashSet<u32> = func.params.iter().map(|p| p.local.0).collect();
        for local in &func.locals {
            if ptr_slot_local_ids.contains(&local.id.0) {
                self.emit_line(&format!(
                    "  %_{}.addr = getelementptr i8, ptr %_{}_arg, i64 0",
                    local.id.0, local.id.0
                ));
                continue;
            }
            if self.mutable_locals.contains(&local.id.0) {
                let mut ty = self.local_type(local.id);
                // A local whose MIR-declared type is `void` normally gets no
                // slot here -- there is nothing to back. But a void-typed
                // local can still be MUTABLE (assigned on more than one path,
                // e.g. a match-desugaring placeholder that's set in several
                // mutually-exclusive arms/fallback blocks and read once at
                // the merge point) and `emit_assign`'s `RValue::Use` arm
                // recovers a REAL LLVM type from the source operand for a
                // void dest (its `effective_dest_ty`), then stores through
                // `%_N.addr` when the local is mutable. If we skip the alloca
                // here because the DECLARED type is void, that store targets
                // a slot that was never allocated -- LLVM's "use of
                // undefined value '%_N.addr'" on `build --release` (JIT
                // never validates SSA/dominance so it never sees this).
                // Resolve the same effective type statically (from MIR
                // operand types only -- no codegen has run yet, so this
                // mirrors but does not depend on `emit_assign`) and back the
                // local with a real alloca instead of dropping it.
                let mut recovered_from_void = false;
                if ty == "void" {
                    if let Some(effective) = self.void_local_effective_type(local.id.0, func) {
                        ty = effective;
                        recovered_from_void = true;
                    }
                }
                if ty != "void" {
                    self.emit_line(&format!("  %_{}.addr = alloca {ty}", local.id.0));
                    // A void-declared local whose slot we recovered (pointer or
                    // aggregate) can be left unwritten on a diverging path (the
                    // throw arm of `let r = match {..}`); zero-init so a scope-end
                    // drop reads null, not garbage. The MirType-keyed block below
                    // can't see this (local.ty is Void), so handle it here.
                    if recovered_from_void
                        && (ty == "ptr" || ty.starts_with('{') || ty.starts_with('['))
                    {
                        self.emit_line(&format!(
                            "  store {ty} zeroinitializer, ptr %_{}.addr",
                            local.id.0
                        ));
                    }
                    // Zero-init mutable HEAP/pointer-typed locals so the
                    // reassignment release helpers see null/0 on the first
                    // store, AND so a scope-end Drop of a local that was never
                    // assigned (e.g. `let r = make_value()` where make_value()
                    // THROWS, so r's slot is never written) reads null instead
                    // of alloca GARBAGE. Reading garbage there segfaulted on
                    // Linux glibc AOT (the enum/struct drop deref'd a bad
                    // pointer past its null guard) while Windows/macOS happened
                    // to get a zero slot. Enum/Struct/Ptr/Shared/Function were
                    // previously omitted -- that was the Linux-AOT exception
                    // segfault (test_exception_unwind_soundness, exit 139).
                    // `zeroinitializer` is valid for EVERY type: null for a
                    // pointer, 0 for i64, and all-zero for an aggregate enum/
                    // struct slot (`{ i64, i64 }`), where `store ... null`
                    // would be invalid IR.
                    // An `i64` slot too: a `json_*` node handle lives in a plain
                    // `i64` local, and the ownership pass releases it at the
                    // function's end whether or not a branch ever assigned it
                    // (0 releases nothing).
                    match &local.ty {
                        MirType::Str
                        | MirType::Array(..)
                        | MirType::Map { .. }
                        | MirType::Enum(_)
                        | MirType::Struct(_)
                        | MirType::Ptr(_)
                        | MirType::Shared(_)
                        | MirType::I64
                        | MirType::Function { .. } => {
                            self.emit_line(&format!(
                                "  store {ty} zeroinitializer, ptr %_{}.addr",
                                local.id.0
                            ));
                        }
                        _ => {}
                    }
                }
            }
        }
        // Emit stack header + data allocas for stack-promotable array locals.
        // Layout mirrors the heap KryosArray header so the existing inline
        // get/set helpers work unchanged:
        //   { i64 len, i64 cap, i64 elem_size, i64 ref_count, ptr data }
        // elem_size is always 8 (all Kryos values are i64-sized slots).
        // ref_count is set to 1_000_000 so an accidental arc_release is a
        // no-op decrement; but we also suppress Drop/ArcRelease for these
        // locals, so the sentinel should never be hit in practice.
        {
            // Collect stackable locals in stable order for deterministic IR.
            let mut stack_locals: Vec<(u32, u64)> = Vec::new();
            for local in &func.locals {
                if let MirType::Array(_, Some(n)) = &local.ty {
                    if self.stackable_locals.contains(&local.id.0) {
                        stack_locals.push((local.id.0, *n));
                    }
                }
            }
            for (id, n) in stack_locals {
                // Emit: %_N.stk_hdr = alloca { i64, i64, i64, i64, ptr }
                //        %_N.stk_dat = alloca [n x i64]
                self.emit_line(&format!(
                    "  %_{id}.stk_hdr = alloca {{ i64, i64, i64, i64, ptr }}"
                ));
                self.emit_line(&format!(
                    "  %_{id}.stk_dat = alloca [{n} x i64]"
                ));
            }
        }
        // 1.4.1 round 63: the exception early return below
        // (emit_post_call_exception_check) released nothing, so every owned
        // local live at a call that threw out of a function with no `try`
        // leaked on this backend. Each cleanup local gets a `%_N.excl` slot of
        // its own type holding its value after each assignment, and a
        // `%_N.exf` flag: false at entry and after its Drop (round 64: the
        // slot was a `ptr`, so struct and enum aggregates had none).
        self.exc_cleanup_locals = if self.module_can_throw {
            self.exception_cleanup_locals(func)
        } else {
            Vec::new()
        };
        self.exc_cleanup_fn = func.name.clone();
        for (id, _) in self.exc_cleanup_locals.clone() {
            let lty = self.local_type(LocalId(id));
            self.emit_line(&format!("  %_{id}.excl = alloca {lty}"));
            self.emit_line(&format!("  %_{id}.exf = alloca i1"));
            self.emit_line(&format!("  store i1 false, ptr %_{id}.exf"));
        }
        // For aggregate (byval) params: load the aggregate from the byval ptr
        // into the SSA value `%_N`, or into the alloca if mutable.
        for p in &func.params {
            if ptr_slot_local_ids.contains(&p.local.0) {
                // Already aliased to `%_N_arg` directly above -- no byval
                // copy-in exists to load from (its param is a plain `ptr`).
                continue;
            }
            if let Some(agg) = self.param_agg_ty(name, &p.ty) {
                if self.mutable_locals.contains(&p.local.0) {
                    let tmp = self.next_temp();
                    self.emit_line(&format!("  {tmp} = load {agg}, ptr %_{}_arg", p.local.0));
                    self.emit_line(&format!("  store {agg} {tmp}, ptr %_{}.addr", p.local.0));
                } else {
                    self.emit_line(&format!(
                        "  %_{} = load {agg}, ptr %_{}_arg",
                        p.local.0, p.local.0
                    ));
                }
                // A spawn wrapper's aggregate arrives in the arc box `Spawn`
                // allocated for it; the value now lives in `%_N`, so the box
                // is released here (1.4.1: one box leaked per capture).
                if name.starts_with("__spawn_") || name.starts_with("__coopspawn_") {
                    self.emit_line(&format!("  call void @kryos_arc_release(ptr %_{}_arg)", p.local.0));
                }
            }
        }
        // Store parameter values into their allocas (non-aggregate params only).
        for param in &func.params {
            if self.param_agg_ty(name, &param.ty).is_some() {
                continue;
            }
            if self.mutable_locals.contains(&param.local.0) {
                // Use the resolved local type (from `self.local_types`, built
                // up-front in emit_function_as), NOT the raw `mir_type_to_llvm`
                // mapping. `mir_type_to_llvm` falls back to a bare "i64" for
                // MirType::Enum (it has no enum-def context to size the
                // payload), while the alloca just above (and the incoming
                // %_N SSA value itself) use the real enum aggregate type
                // (e.g. `{ i64, i64, i64, i64 }` for a 3-field variant). A
                // mutable enum-typed parameter -- e.g. the recursion subject
                // of a function that calls itself with a nested match binding
                // (BST inorder-traversal style) -- hit this exact mismatch:
                // `store i64 %_0, ptr %_0.addr` where both %_0 and %_0.addr
                // were actually the 4-field aggregate, an AOT-only build
                // failure (JIT has no such type-string mismatch).
                let ty = self.local_type(param.local);
                if ty != "void" {
                    self.emit_line(&format!(
                        "  store {ty} %_{}, ptr %_{}.addr",
                        param.local.0, param.local.0
                    ));
                }
            }
        }
        // Round 64: a parameter the function owns (an `exception_hold_locals`
        // entry: its owner is taken at entry, before any call) is live from
        // here, so a throw out of a later call releases it.
        for param in &func.params {
            self.mirror_exc_slot(param.local, func);
        }

        // Defensive zero-init pass for locals referenced as Operands but
        // never bound via Instruction::Assign and not declared as a param.
        // The MIR layer occasionally elides a producing Cast (observed in
        // Command__arg / test_process: local 3 referenced as i64 form of
        // .arguments without an emit_assign generating it, and not present
        // in func.locals either). Without this pre-init, the LLVM IR uses
        // `%_N` undef and clang rejects the IR with "use of undefined
        // value '%_N'".
        //
        // Zero-init is the LEAST-WRONG behavior: it lets the IR link and
        // run; tests relying on the elided value will fail loudly at
        // runtime instead of a misleading link-time error that masks the
        // underlying MIR bug.
        let param_ids_set: HashSet<u32> =
            func.params.iter().map(|p| p.local.0).collect();
        let mut assigned: HashSet<u32> = HashSet::new();
        let mut referenced: HashSet<u32> = HashSet::new();
        for block in &func.blocks {
            for inst in &block.instructions {
                // Every instruction that BINDS a local counts as a definition - 
                // otherwise the defensive pass zero-inits it and collides with
                // the real def (observed for ActorStateLoad / ActorSpawn dests).
                match inst {
                    Instruction::Assign { dest, .. }
                    | Instruction::ActorStateLoad { dest, .. }
                    | Instruction::ActorSpawn { dest, .. } => {
                        assigned.insert(dest.0);
                    }
                    _ => {}
                }
                Self::collect_operand_locals(inst, &mut referenced);
            }
            Self::collect_terminator_locals(&block.terminator, &mut referenced);
        }
        // Build the union of `referenced` and `func.locals` ids - local 3 in
        // the test_process bug is referenced but not in func.locals.
        let mut candidate_ids: Vec<u32> = referenced.iter().copied().collect();
        for local in &func.locals {
            candidate_ids.push(local.id.0);
        }
        candidate_ids.sort_unstable();
        candidate_ids.dedup();
        for id in candidate_ids {
            if param_ids_set.contains(&id) {
                continue;
            }
            if self.mutable_locals.contains(&id) {
                continue;
            }
            if assigned.contains(&id) {
                continue;
            }
            let ty = self
                .local_types
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "i64".to_string());
            let init = match ty.as_str() {
                "void" => continue,
                "ptr" => format!("  %_{id} = inttoptr i64 0 to ptr"),
                "double" => format!("  %_{id} = fadd double 0.0, 0.0"),
                "float" => format!("  %_{id} = fadd float 0.0, 0.0"),
                "i1" => format!("  %_{id} = icmp ne i64 0, 0"),
                t if t.starts_with('{') => {
                    format!("  %_{id} = select i1 true, {t} undef, {t} undef")
                }
                t if t.starts_with('%') => {
                    format!("  %_{id} = select i1 true, {t} undef, {t} undef")
                }
                t => format!("  %_{id} = add {t} 0, 0"),
            };
            self.emit_line(&init);
            self.track_type(&format!("%_{id}"), &ty);
        }

        // Panic-stack-trace instrumentation, -g only. The JIT registers every
        // frame via kryos_trace_enter so a panic prints the Kryos call stack;
        // AOT binaries emitted nothing, so the same panic printed only the
        // message line. Release builds stay untraced (a per-call runtime hook
        // is a real cost in hot loops); `kryos build -g` now matches the JIT.
        // Placed BEFORE the TCO br/label below so a self-looping function
        // registers its frame once, not on every back-edge iteration.
        if self.options.debug_info {
            let fn_name_global = self.intern_string(&func.name);
            let fn_name_len = func.name.len();
            let file = func.source_file.clone().unwrap_or_default();
            let file_global = self.intern_string(&file);
            let file_len = file.len();
            let line = func.source_line.max(1);
            self.emit_line(&format!(
                "  call void @kryos_trace_enter(ptr {fn_name_global}, i64 {fn_name_len}, ptr {file_global}, i64 {file_len}, i32 {line})"
            ));
        }

        // If we emitted a separate `entry:` block for TCO, branch into bb0 now
        // so the param-spill happens exactly once.
        if has_back_edge_to_entry {
            self.emit_line(&format!("  br label %bb{}", first_block.id.0));
            self.emit_line(&format!("bb{}:", first_block.id.0));
        }

        // Emit the entry block's instructions and terminator (label already emitted).
        for (i, inst) in first_block.instructions.iter().enumerate() {
            self.next_is_mir_exc_check = matches!(
                first_block.instructions.get(i + 1),
                Some(Instruction::Assign { value: RValue::Call { func: f, .. }, .. })
                    if f == "kryos_exception_check"
            );
            self.emit_instruction(inst, func)?;
        }
        self.next_is_mir_exc_check = false;
        self.emit_terminator(&first_block.terminator, func)?;

        // Emit remaining blocks.
        for (i, block) in func.blocks.iter().enumerate() {
            if i == 0 {
                continue; // Already emitted above.
            }
            if i > 0 {
                self.emit_blank();
            }
            self.emit_block(block, func)?;
        }

        self.emit_line("}");
        self.emit_blank();

        // Clear DI tracking so subsequent module-level helpers (closure
        // thunks, drop helpers, etc.) emit without auto-tagging calls.
        self.current_fn_dbg_md = None;
        self.current_fn_loc_md = None;

        // LLVM only treats ENTRY-BLOCK allocas as static frame slots; an
        // alloca in a loop body bumps the stack pointer on every iteration
        // and releases only at function return, so a hot loop that spills an
        // aggregate (e.g. for a struct drop) grows the stack unboundedly --
        // a 65k-iteration loop was measured eating megabytes, and ~250k
        // iterations would overflow the 8 MB Windows stack outright. Hoist
        // every static alloca in this function's body into the entry block
        // (the slot is then reused per iteration; every spill stores before
        // it reads, so reuse is safe). Dynamically-sized allocas reference
        // SSA operands and cannot move.
        let hoisted = Self::hoist_static_allocas(&self.output[fn_text_start..]);
        self.output.truncate(fn_text_start);
        self.output.push_str(&hoisted);

        Ok(())
    }

    /// Move static `alloca`s that appear after the first basic-block label
    /// up into the function's entry block. `text` must contain exactly one
    /// `define ... {` function.
    fn hoist_static_allocas(text: &str) -> String {
        let mut entry: Vec<&str> = Vec::new();
        let mut body: Vec<&str> = Vec::new();
        let mut hoist: Vec<&str> = Vec::new();
        let mut seen_define = false;
        let mut seen_label = false;
        for line in text.lines() {
            if !seen_define {
                entry.push(line);
                if line.starts_with("define ") {
                    seen_define = true;
                }
                continue;
            }
            if !seen_label && !line.starts_with(' ') && line.trim_end().ends_with(':') {
                seen_label = true;
            }
            if seen_label {
                let trimmed = line.trim_start();
                if let Some(rest) = trimmed
                    .split_once(" = alloca ")
                    .map(|(_, r)| r)
                    .filter(|_| trimmed.starts_with('%'))
                {
                    // Static allocas only: a dynamic count (`alloca i8, i64 %n`)
                    // references an SSA value and must stay put. Only a comma
                    // OUTSIDE the type's brackets starts an operand: the comma
                    // inside `{ %P, %P }` made every literal-struct alloca look
                    // dynamic, so tuple scratch slots stayed in loop bodies and
                    // grew the stack every iteration (AOT stack overflow).
                    let mut depth = 0i32;
                    let mut operand: Option<&str> = None;
                    for (ci, ch) in rest.char_indices() {
                        match ch {
                            '{' | '[' | '<' | '(' => depth += 1,
                            '}' | ']' | '>' | ')' => depth -= 1,
                            ',' if depth == 0 => {
                                operand = Some(&rest[ci + 1..]);
                                break;
                            }
                            _ => {}
                        }
                    }
                    let dynamic = operand.is_some_and(|o| o.contains('%'));
                    // (`alloca %Struct` has '%' as the TYPE; only a trailing
                    // `, <ty> %reg` operand makes it dynamic.)
                    if !dynamic {
                        hoist.push(line);
                        continue;
                    }
                }
                body.push(line);
            } else {
                entry.push(line);
            }
        }
        // Place the hoisted allocas at the TOP of the entry block. When the
        // body opens with instructions (implicit entry block), that is right
        // after the `define` line. When it opens with a label (`bb0:` IS the
        // entry block), allocas must go after that label -- emitting them
        // between `define` and the label would create an implicit entry
        // block with no terminator, which the IR parser rejects.
        let entry_has_insts = entry
            .iter()
            .skip_while(|l| !l.starts_with("define "))
            .skip(1)
            .any(|l| !l.trim().is_empty());
        let mut out = String::with_capacity(text.len());
        let mut pending = !hoist.is_empty();
        for line in &entry {
            out.push_str(line);
            out.push('\n');
            if pending && entry_has_insts && line.starts_with("define ") {
                for h in &hoist {
                    out.push_str(h);
                    out.push('\n');
                }
                pending = false;
            }
        }
        for line in &body {
            out.push_str(line);
            out.push('\n');
            if pending && !line.starts_with(' ') && line.trim_end().ends_with(':') {
                for h in &hoist {
                    out.push_str(h);
                    out.push('\n');
                }
                pending = false;
            }
        }
        out
    }

    // -----------------------------------------------------------------------
    // Block emission
    // -----------------------------------------------------------------------

    fn emit_block(&mut self, block: &BasicBlock, func: &MirFunction) -> Result<(), CodegenError> {
        self.emit_line(&format!("bb{}:", block.id.0));

        for (i, inst) in block.instructions.iter().enumerate() {
            self.next_is_mir_exc_check = matches!(
                block.instructions.get(i + 1),
                Some(Instruction::Assign { value: RValue::Call { func: f, .. }, .. })
                    if f == "kryos_exception_check"
            );
            self.emit_instruction(inst, func)?;
        }
        self.next_is_mir_exc_check = false;

        self.emit_terminator(&block.terminator, func)?;

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Instruction emission
    // -----------------------------------------------------------------------

    fn emit_instruction(
        &mut self,
        inst: &Instruction,
        func: &MirFunction,
    ) -> Result<(), CodegenError> {
        match inst {
            Instruction::Assign { dest, value } => {
                self.emit_assign(*dest, value, func)?;
                // Check the thread-local exception state after every user
                // function call and return early to propagate the unwind
                // toward the nearest try/catch up the call stack. Skipped
                // only when the MIR placed its own check right after this
                // call (throwing call inside a try) - that check routes to
                // the catch block instead (mirrors the Cranelift backend).
                // The dest's cleanup slot is filled only after the check
                // (1.4.1): a call that threw produced no value, and its
                // exception exit must release what the slot held before.
                if self.module_can_throw
                    && !self.next_is_mir_exc_check
                    && post_call_exception_check_applies(value)
                {
                    self.emit_post_call_exception_check(*dest, func);
                }
                self.mirror_exc_slot(*dest, func);
            }
            Instruction::ArcRetain { ptr } => {
                // Stack-promoted arrays must not be retain'd (they are not refcounted).
                // Round 29: through `operand_to_llvm`, so a local kept in a stack
                // slot (address-taken: `bump(&mut h)` with `h` shared) is loaded;
                // `%_N` was undefined for it and the LLVM build failed.
                if !self.stackable_locals.contains(&ptr.0) {
                    let v = self.operand_to_llvm(&Operand::Local(*ptr), func);
                    self.emit_line(&format!("  call void @kryos_arc_retain(ptr {v})"));
                }
            }
            Instruction::ArcRelease { ptr } => {
                // Stack-promoted arrays must not be release'd (they are stack memory).
                if !self.stackable_locals.contains(&ptr.0) {
                    let v = self.operand_to_llvm(&Operand::Local(*ptr), func);
                    self.emit_line(&format!("  call void @kryos_arc_release(ptr {v})"));
                }
            }
            Instruction::Drop { local } => {
                // Stack-promoted arrays are freed by unwinding the stack frame;
                // do NOT call kryos_array_free on them.
                if self.stackable_locals.contains(&local.0) {
                    return Ok(());
                }
                if self.exc_slot_of(*local, func) {
                    self.emit_line(&format!("  store i1 false, ptr %_{}.exf", local.0));
                }
                let val = if self.mutable_locals.contains(&local.0) {
                    // Load using the local's actual LLVM type, not always `ptr`.
                    // Aggregate locals (enum/struct stored in alloca) must be
                    // loaded as the aggregate type so subsequent emit_*_drop
                    // calls operate on the correct shape.
                    let load_ty = self.local_type(*local);
                    let tmp = self.next_temp();
                    self.emit_line(&format!(
                        "  {tmp} = load {load_ty}, ptr %_{}.addr",
                        local.0
                    ));
                    tmp
                } else {
                    format!("%_{}", local.0)
                };
                self.emit_local_drop_value(*local, &val, func);
            }
            Instruction::DropIfNe { old, new, ty, via_map, .. } => {
                // Guarded drop for an overwritten container slot / struct
                // field holding a Struct/Enum value (LEDGER item 49). `old`
                // is a plain I64 local holding the raw handle read back
                // before the store; comparison is a raw i64 inequality
                // against `new` (the handle now occupying the slot).
                // Also a replaced TUPLE array element (a counted box) and a
                // replaced array of tuples (a `ptr` local, not an i64 handle).
                // A replaced map too (lower.rs `type_array_releases`): its typed
                // drop releases the keys and values the untyped release left.
                if matches!(ty, MirType::Struct(_) | MirType::Enum(_) | MirType::Map { .. })
                    || kryos_mir::ir::tuple_array_elem_releasable(ty)
                    || matches!(ty, MirType::Array(e, _) if kryos_mir::ir::array_overwrite_elem_releasable(e))
                {
                    let old_raw = self.operand_to_llvm(&Operand::Local(*old), func);
                    let old_raw_ty = self.operand_type(&Operand::Local(*old), func);
                    let old_val = self.coerce_value(&old_raw, &old_raw_ty, "i64");
                    let new_val = self.operand_to_llvm(new, func);
                    let new_ty = self.operand_type(new, func);
                    let new_i64 = self.coerce_value(&new_val, &new_ty, "i64");
                    let uid = self.temp_counter;
                    self.temp_counter += 1;
                    let ne_label = format!("dropifne_body_{uid}");
                    let nn_label = format!("dropifne_nonnull_{uid}");
                    let skip_label = format!("dropifne_skip_{uid}");
                    let cmp = self.next_temp();
                    self.emit_line(&format!("  {cmp} = icmp ne i64 {old_val}, {new_i64}"));
                    self.emit_line(&format!(
                        "  br i1 {cmp}, label %{ne_label}, label %{skip_label}"
                    ));
                    self.emit_line(&format!("{ne_label}:"));
                    let old_ptr = self.coerce_value(&old_val, "i64", "ptr");
                    // Guard the drop itself against a null OLD handle (a
                    // first write into a previously-empty slot/key
                    // legitimately reads back 0) -- emit_enum_drop already
                    // null-checks internally, but emit_struct_drop does
                    // not, so guard both here uniformly.
                    let is_null = self.next_temp();
                    self.emit_line(&format!("  {is_null} = icmp eq ptr {old_ptr}, null"));
                    self.emit_line(&format!(
                        "  br i1 {is_null}, label %{skip_label}, label %{nn_label}"
                    ));
                    self.emit_line(&format!("{nn_label}:"));
                    match ty {
                        MirType::Struct(name)
                            if !self.copy_structs.contains(name) => {
                                if !*via_map {
                                    // A kryos_calloc box can have other owners
                                    // (`let mut b = a` of an array of structs
                                    // retains every element box). Only the
                                    // last owner releases the fields; the
                                    // others just give up their reference, or
                                    // the box still held by the sibling is left
                                    // with freed str / array / map fields.
                                    let sh = self.next_temp();
                                    let shared = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {sh} = call i64 @kryos_struct_release_shared(ptr {old_ptr})"
                                    ));
                                    self.emit_line(&format!("  {shared} = icmp ne i64 {sh}, 0"));
                                    let own_label = format!("dropifne_own_{uid}");
                                    self.emit_line(&format!(
                                        "  br i1 {shared}, label %{skip_label}, label %{own_label}"
                                    ));
                                    self.emit_line(&format!("{own_label}:"));
                                }
                                self.emit_struct_drop(&old_ptr, name, func);
                                if *via_map {
                                    // Boxed via kryos_arc_alloc_i64 (map
                                    // value), not kryos_calloc -- release
                                    // through the matching ARC allocator.
                                    self.emit_line(&format!(
                                        "  call void @kryos_arc_release(ptr {old_ptr})"
                                    ));
                                } else {
                                    self.emit_line(&format!(
                                        "  call void @kryos_free(ptr {old_ptr})"
                                    ));
                                }
                            }
                        MirType::Enum(name) => {
                            if *via_map {
                                self.emit_enum_drop_payload(&old_ptr, name, func);
                                self.emit_line(&format!(
                                    "  call void @kryos_arc_release(ptr {old_ptr})"
                                ));
                            } else {
                                self.emit_enum_drop(&old_ptr, name, func);
                            }
                        }
                        // A replaced tuple MAP value: an arc box holding the
                        // inline tuple (the `release_tuple_box` layout, for
                        // the shapes its flat kinds cannot describe). The last
                        // owner releases the elements, then the box.
                        MirType::Tuple(tes) if *via_map => {
                            let tty = self.sig_ty_to_llvm(ty);
                            let tes = tes.clone();
                            let rc = self.next_temp();
                            self.emit_line(&format!("  {rc} = call i64 @kryos_arc_ref_count(ptr {old_ptr})"));
                            let last = self.next_temp();
                            self.emit_line(&format!("  {last} = icmp sle i64 {rc}, 1"));
                            let tdrop = format!("dropifne_mtuple_{uid}");
                            let trel = format!("dropifne_mtuple_rel_{uid}");
                            self.emit_line(&format!("  br i1 {last}, label %{tdrop}, label %{trel}"));
                            self.emit_line(&format!("{tdrop}:"));
                            self.emit_tuple_drop(&old_ptr, &tty, &tes, func);
                            self.emit_line(&format!("  br label %{trel}"));
                            self.emit_line(&format!("{trel}:"));
                            self.emit_line(&format!("  call void @kryos_arc_release(ptr {old_ptr})"));
                        }
                        // The replaced tuple element: a counted box, so only
                        // its last owner releases the elements and the box.
                        MirType::Tuple(tes) => {
                            let tty = self.sig_ty_to_llvm(ty);
                            let tes = tes.clone();
                            let sh = self.next_temp();
                            self.emit_line(&format!(
                                "  {sh} = call i64 @kryos_struct_release_shared(ptr {old_ptr})"
                            ));
                            let last = self.next_temp();
                            self.emit_line(&format!("  {last} = icmp eq i64 {sh}, 0"));
                            let tdrop = format!("dropifne_tuple_{uid}");
                            self.emit_line(&format!(
                                "  br i1 {last}, label %{tdrop}, label %{skip_label}"
                            ));
                            self.emit_line(&format!("{tdrop}:"));
                            self.emit_tuple_drop(&old_ptr, &tty, &tes, func);
                            self.emit_line(&format!("  call void @kryos_free(ptr {old_ptr})"));
                        }
                        // The replaced array of tuples (its last owner
                        // releases the tuples it holds).
                        MirType::Array(elem, _) => {
                            let elem = elem.as_ref().clone();
                            self.emit_array_drop(&old_ptr, &elem, func);
                        }
                        // A replaced map: the typed free (a map handle is an i64).
                        MirType::Map { key, value } => {
                            let (key, value) = (key.as_ref().clone(), value.as_ref().clone());
                            self.emit_map_free(&old_val, &key, &value);
                        }
                        _ => {}
                    }
                    self.emit_line(&format!("  br label %{skip_label}"));
                    self.emit_line(&format!("{skip_label}:"));
                }
            }
            Instruction::StoreDeref { ptr, value } => {
                // Store through a reference/pointer.
                let ptr_val = self.operand_to_llvm(ptr, func);
                let ptr_ty = self.operand_type(ptr, func);
                let val = self.operand_to_llvm(value, func);
                let val_ty = self.operand_type(value, func);
                // Coerce to ptr if not already. Void-typed sources (e.g. ARC ptrs
                // whose MIR type was lost) are already raw ptrs at the LLVM level.
                let real_ptr = if ptr_ty == "ptr" || ptr_ty == "void" {
                    ptr_val
                } else {
                    let tmp = self.next_temp();
                    self.emit_line(&format!("  {tmp} = inttoptr {ptr_ty} {ptr_val} to ptr"));
                    tmp
                };
                let (store_val_ty, store_val) = if val_ty == "void" {
                    ("i64".to_string(), "0".to_string())
                } else {
                    (val_ty, val)
                };
                self.emit_line(&format!("  store {store_val_ty} {store_val}, ptr {real_ptr}"));
            }
            Instruction::Nop => {}
            // The source-level debugger runs only on the Cranelift JIT path;
            // the LLVM (AOT) backend never sees a DebugLine marker, so it is a
            // no-op here.
            Instruction::DebugLine(_) => {}
            Instruction::Spawn {
                func: spawn_fn,
                args,
            } => {
                // Get function pointer.
                let tmp_fptr = self.next_temp();
                self.emit_line(&format!("  {tmp_fptr} = ptrtoint ptr @{spawn_fn} to i64"));
                // Cooperative tasks (from `coop_spawn`, `__coopspawn_` prefix)
                // route to the cooperative executor so `await`/`coop_yield`
                // interleave them, instead of `kryos_spawn`'s OS thread.
                // Coop tasks route to the cooperative executor; both entry
                // points now share the (fn_ptr, args_ptr, count) ABI, so ALL
                // captures are packed and marshalled by arity. (The coop path
                // used to thread only args[0] - 2+ captures were garbage,
                // backlog #114.)
                let spawn_target = if spawn_fn.starts_with("__coopspawn_") {
                    "kryos_coop_spawn"
                } else {
                    "kryos_spawn"
                };
                if args.is_empty() {
                    self.emit_line(&format!(
                        "  call i64 @{spawn_target}(i64 {tmp_fptr}, ptr null, i64 0)"
                    ));
                } else {
                    // Alloca for args array.
                    let arr = self.next_temp();
                    self.emit_line(&format!("  {arr} = alloca i64, i32 {}", args.len()));
                    for (i, arg) in args.iter().enumerate() {
                        let val = self.operand_to_llvm(arg, func);
                        let gep = self.next_temp();
                        self.emit_line(&format!("  {gep} = getelementptr i64, ptr {arr}, i32 {i}"));
                        // Clone heap-typed args for thread ownership.
                        let arg_ty = match arg {
                            Operand::Local(id) => func
                                .locals
                                .iter()
                                .find(|l| l.id == *id)
                                .map(|l| l.ty.clone()),
                            _ => None,
                        };
                        // The spawn env is a uniform `[i64]` slot array, so every
                        // captured value is marshalled to i64. The pointer-shaped
                        // captures (str/array clone results, and a retained
                        // closure/shared handle) are `ptr` SSA values -- they must
                        // be `ptrtoint`'d to i64 or the trailing `store i64` fails
                        // LLVM verification (`'%_N' defined with type 'ptr' but
                        // expected 'i64'` -> AOT build fail; JIT is untyped so it
                        // slipped through). The wrapper reads each slot back as
                        // i64 and inttoptr's it. Map/Struct/Tuple/Enum already
                        // yield i64 (map_clone returns i64; aggregates box to a
                        // ptrtoint'd i64 below).
                        let store_val = match arg_ty.as_ref() {
                            Some(MirType::Str) => {
                                let cl = self.next_temp();
                                self.emit_line(&format!(
                                    "  {cl} = call ptr @kryos_string_clone(ptr {val})"
                                ));
                                let ci = self.next_temp();
                                self.emit_line(&format!("  {ci} = ptrtoint ptr {cl} to i64"));
                                ci
                            }
                            Some(MirType::Array(elem, _)) => {
                                // Deep dup (elements cloned per kind), not a
                                // bare header clone: the parent's elem-typed
                                // release could otherwise free element strings/
                                // arrays the spawned OS thread still reads.
                                // `kryos_array_dup`'s own encoding. G4 round 7: this
                                // used 2 for an array element (an ARC-box retain on an
                                // array header) and 3 for a map element (no retain).
                                let elem_kind: i64 = array_dup_kind(elem.as_ref());
                                let cl = self.next_temp();
                                self.emit_line(&format!(
                                    "  {cl} = call ptr @kryos_array_dup(ptr {val}, i64 {elem_kind})"
                                ));
                                let ci = self.next_temp();
                                self.emit_line(&format!("  {ci} = ptrtoint ptr {cl} to i64"));
                                ci
                            }
                            // 1.4.1: an unnamed map argument of a spawn-block
                            // wrapper is the thread snapshot MIR just made for
                            // it (deep, owned by nobody else); the parent
                            // releases its reference after the spawn, so the
                            // thread takes one. A second, shallow snapshot here
                            // shared the deep one's value boxes, which both maps
                            // then freed.
                            Some(MirType::Map { .. })
                                if spawn_fn.starts_with("__spawn_")
                                    && matches!(arg, Operand::Local(id) if func
                                        .locals
                                        .iter()
                                        .any(|l| l.id == *id && l.name.is_none())) =>
                            {
                                let cl = self.next_temp();
                                self.emit_line(&format!("  {cl} = call i64 @kryos_map_clone(i64 {val})"));
                                cl
                            }
                            Some(MirType::Map { key, value }) => {
                                // A real SNAPSHOT, not kryos_map_clone (a
                                // retain): a map shared with an OS thread
                                // violated the spawn isolation contract (the
                                // spawned `m[k] = v` was visible to the
                                // parent while array/struct captures were
                                // not) and raced the non-atomic bucket table.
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
                                let kk = kind_of(key.as_ref());
                                let vk = kind_of(value.as_ref());
                                let cl = self.next_temp();
                                self.emit_line(&format!(
                                    "  {cl} = call i64 @kryos_map_snapshot(i64 {val}, i64 {kk}, i64 {vk})"
                                ));
                                cl
                            }
                            Some(MirType::Function { .. }) | Some(MirType::Shared(_)) => {
                                self.emit_line(&format!(
                                    "  call void @kryos_arc_retain(ptr {val})"
                                ));
                                let fi = self.next_temp();
                                self.emit_line(&format!("  {fi} = ptrtoint ptr {val} to i64"));
                                fi
                            }
                            Some(t @ (MirType::Struct(_) | MirType::Tuple(_) | MirType::Enum(_))) => {
                                // Box an aggregate capture: heap-copy the struct/
                                // tuple/enum and store the pointer as i64 in the
                                // spawn env. The wrapper unboxes it (inttoptr+load).
                                // Without this, `store i64 %Router` mismatched the
                                // %Router aggregate value.
                                let agg = self.sig_ty_to_llvm(t);
                                // For STRUCT captures, the byte-box alone still
                                // SHARED the heap-field pointers with the
                                // spawning frame's local -- a per-iteration
                                // capture was freed by the loop's scope-end
                                // drop before the thread ran (corrupt array
                                // headers / segfaults at 10+ threads; the
                                // canonical WaitGroup idiom). Clone heap
                                // fields into the box (nested structs stay
                                // shared, so an AtomicInt inside keeps its
                                // shared cell) so the THREAD owns them.
                                let boxed_val = if let MirType::Struct(sname) = t {
                                    let sname = sname.clone();
                                    self.deep_copy_struct_index_clone(&val, &sname, &agg)
                                } else {
                                    val.clone()
                                };
                                let size_ptr = self.next_temp();
                                self.emit_line(&format!(
                                    "  {size_ptr} = getelementptr {agg}, ptr null, i32 1"
                                ));
                                let size_i64 = self.next_temp();
                                self.emit_line(&format!(
                                    "  {size_i64} = ptrtoint ptr {size_ptr} to i64"
                                ));
                                let buf = self.next_temp();
                                self.emit_line(&format!(
                                    "  {buf} = call ptr @kryos_arc_alloc(i64 {size_i64}, i64 8)"
                                ));
                                self.emit_line(&format!("  store {agg} {boxed_val}, ptr {buf}"));
                                // A tuple / enum is copied by value: the box
                                // shares every heap leaf with the spawning
                                // frame's value, so each leaf gets one more
                                // reference for the thread (released by the
                                // wrapper's drop of the parameter), and the
                                // frame releases its own (1.4.1).
                                match t {
                                    MirType::Tuple(elems) if agg.starts_with('{') => {
                                        let elems = elems.clone();
                                        self.emit_tuple_share(&buf, &agg, &elems);
                                    }
                                    MirType::Enum(n) if agg.starts_with('{') => {
                                        let n = n.clone();
                                        self.emit_enum_share_payload(&buf, &n);
                                    }
                                    _ => {}
                                }
                                let t2 = self.next_temp();
                                self.emit_line(&format!("  {t2} = ptrtoint ptr {buf} to i64"));
                                t2
                            }
                            _ => val,
                        };
                        self.emit_line(&format!("  store i64 {store_val}, ptr {gep}"));
                    }
                    self.emit_line(&format!(
                        "  call i64 @{spawn_target}(i64 {tmp_fptr}, ptr {arr}, i64 {})",
                        args.len()
                    ));
                }
            }
            Instruction::Send { channel, value } => {
                let ch_op = Operand::Local(*channel);
                let val_op = Operand::Local(*value);
                let ch = self.operand_to_llvm(&ch_op, func);
                let val = self.operand_to_llvm(&val_op, func);

                // Clone heap-typed values before sending to prevent double-free.
                let val_ty = func
                    .locals
                    .iter()
                    .find(|l| l.id == *value)
                    .map(|l| l.ty.clone());

                let send_val = match val_ty.as_ref() {
                    Some(MirType::Str) => {
                        let cloned = self.next_temp();
                        self.emit_line(&format!(
                            "  {cloned} = call ptr @kryos_string_clone(ptr {val})"
                        ));
                        cloned
                    }
                    // An array of tuples: the receiver's copy owns its own
                    // reference to each tuple.
                    Some(MirType::Array(elem, _)) if kryos_mir::ir::tuple_array_elem_releasable(elem) => {
                        let cloned = self.next_temp();
                        let kind = array_dup_kind(elem.as_ref());
                        self.emit_line(&format!(
                            "  {cloned} = call ptr @kryos_array_dup(ptr {val}, i64 {kind})"
                        ));
                        cloned
                    }
                    Some(MirType::Array(_, _)) => {
                        let cloned = self.next_temp();
                        self.emit_line(&format!(
                            "  {cloned} = call ptr @kryos_array_clone(ptr {val})"
                        ));
                        cloned
                    }
                    Some(MirType::Map { .. }) => {
                        let cloned = self.next_temp();
                        self.emit_line(&format!(
                            "  {cloned} = call i64 @kryos_map_clone(i64 {val})"
                        ));
                        cloned
                    }
                    Some(MirType::Function { .. }) | Some(MirType::Shared(_)) => {
                        self.emit_line(&format!("  call void @kryos_arc_retain(ptr {val})"));
                        val
                    }
                    _ => val,
                };

                self.emit_line(&format!(
                    "  call i64 @kryos_chan_send_i64(i64 {ch}, i64 {send_val})"
                ));
            }
            Instruction::Receive { dest, channel } => {
                let ch_op = Operand::Local(*channel);
                let ch = self.operand_to_llvm(&ch_op, func);
                let is_mutable = self.mutable_locals.contains(&dest.0);
                if is_mutable {
                    let tmp = self.next_temp();
                    self.emit_line(&format!(
                        "  {tmp} = call i64 @kryos_chan_recv_i64(i64 {ch})"
                    ));
                    self.emit_line(&format!("  store i64 {tmp}, ptr %_{}.addr", dest.0));
                } else {
                    self.emit_line(&format!(
                        "  %_{} = call i64 @kryos_chan_recv_i64(i64 {ch})",
                        dest.0
                    ));
                }
            }
            Instruction::ActorSpawn {
                dest,
                dispatch_fn,
                state,
            } => {
                // Get dispatch function pointer.
                let fptr = self.next_temp();
                self.emit_line(&format!("  {fptr} = ptrtoint ptr @{dispatch_fn} to i64"));
                let state_val = self.operand_to_llvm(state, func);
                let is_mutable = self.mutable_locals.contains(&dest.0);
                if is_mutable {
                    let tmp = self.next_temp();
                    self.emit_line(&format!(
                        "  {tmp} = call i64 @kryos_actor_spawn_i64(i64 {fptr}, i64 {state_val})"
                    ));
                    self.emit_line(&format!("  store i64 {tmp}, ptr %_{}.addr", dest.0));
                } else {
                    self.emit_line(&format!(
                        "  %_{} = call i64 @kryos_actor_spawn_i64(i64 {fptr}, i64 {state_val})",
                        dest.0
                    ));
                }
            }
            Instruction::ActorSend {
                actor,
                handler_tag,
                args,
            } => {
                let actor_op = Operand::Local(*actor);
                let actor_val = self.operand_to_llvm(&actor_op, func);
                // Lock to prevent message interleaving.
                self.emit_line(&format!(
                    "  call i64 @kryos_actor_lock_i64(i64 {actor_val})"
                ));
                // Send handler tag.
                self.emit_line(&format!(
                    "  call i64 @kryos_actor_send_i64(i64 {actor_val}, i64 {handler_tag})"
                ));
                // Send each argument (clone heap-typed values to prevent double-free).
                for arg in args {
                    let val = self.operand_to_llvm(arg, func);
                    let arg_ty = match arg {
                        Operand::Local(id) => func
                            .locals
                            .iter()
                            .find(|l| l.id == *id)
                            .map(|l| l.ty.clone()),
                        // A string LITERAL arg is a Constant, not a Local; it is
                        // still a pointer that must be cloned + ptrtoint'd.
                        Operand::Constant(Constant::Str(_)) => Some(MirType::Str),
                        _ => None,
                    };
                    // Produce a `(value, is_pointer)` pair; pointer-typed
                    // messages are ptrtoint'd to i64 before the mailbox send
                    // (kryos_actor_send_i64 takes an i64 -- a raw ptr operand is
                    // rejected by the verifier).
                    let (send_val, is_ptr) = match arg_ty.as_ref() {
                        Some(MirType::Str) => {
                            let cloned = self.next_temp();
                            self.emit_line(&format!(
                                "  {cloned} = call ptr @kryos_string_clone(ptr {val})"
                            ));
                            (cloned, true)
                        }
                        Some(MirType::Array(elem, _)) if kryos_mir::ir::tuple_array_elem_releasable(elem) => {
                            let cloned = self.next_temp();
                            let kind = array_dup_kind(elem.as_ref());
                            self.emit_line(&format!(
                                "  {cloned} = call ptr @kryos_array_dup(ptr {val}, i64 {kind})"
                            ));
                            (cloned, true)
                        }
                        // 1.4.1 round 11 (finding 5): the message's array takes
                        // its own reference to every element, so the sender may
                        // release its snapshot (a shallow clone shared them).
                        Some(MirType::Array(elem, _)) => {
                            let cloned = self.next_temp();
                            let kind = array_dup_kind(elem.as_ref());
                            self.emit_line(&format!(
                                "  {cloned} = call ptr @kryos_array_dup(ptr {val}, i64 {kind})"
                            ));
                            (cloned, true)
                        }
                        Some(MirType::Map { .. }) => {
                            let cloned = self.next_temp();
                            self.emit_line(&format!(
                                "  {cloned} = call i64 @kryos_map_clone(i64 {val})"
                            ));
                            (cloned, false)
                        }
                        Some(MirType::Function { .. }) | Some(MirType::Shared(_)) => {
                            self.emit_line(&format!("  call void @kryos_arc_retain(ptr {val})"));
                            (val, true)
                        }
                        Some(
                            t @ (MirType::Struct(_) | MirType::Tuple(_) | MirType::Enum(_)),
                        ) => {
                            // Aggregate message argument: box on the heap and
                            // send the pointer as i64 (the mailbox carries i64
                            // slots; the handler's erased-i64 param reads fields
                            // by inttoptr'ing the slot, same as JIT where every
                            // aggregate is already a pointer). Without this,
                            // `kryos_actor_send_i64(i64, i64 %Struct)` passed a
                            // first-class aggregate where an i64 was expected ->
                            // AOT build fail (`%Point ... but expected i64`).
                            let agg = self.sig_ty_to_llvm(t);
                            let size_ptr = self.next_temp();
                            self.emit_line(&format!(
                                "  {size_ptr} = getelementptr {agg}, ptr null, i32 1"
                            ));
                            let size_i64 = self.next_temp();
                            self.emit_line(&format!(
                                "  {size_i64} = ptrtoint ptr {size_ptr} to i64"
                            ));
                            let buf = self.next_temp();
                            self.emit_line(&format!(
                                "  {buf} = call ptr @kryos_arc_alloc(i64 {size_i64}, i64 8)"
                            ));
                            self.emit_line(&format!("  store {agg} {val}, ptr {buf}"));
                            (buf, true)
                        }
                        _ => (val, false),
                    };
                    let send_i64 = if is_ptr {
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = ptrtoint ptr {send_val} to i64"));
                        t
                    } else if self.operand_type(arg, func) == "double" {
                        // f64 message argument: the mailbox carries raw i64
                        // slots -- bit-reinterpret (a double literal/SSA value
                        // is invalid as an i64 call argument).
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = bitcast double {send_val} to i64"));
                        t
                    } else if let ty @ ("i1" | "i8" | "i16" | "i32") = self.operand_type(arg, func).as_str() {
                        // V39-6: a `bool` (i1) or narrow integer message
                        // argument is widened to the mailbox's i64 slot (an
                        // `i1` variable as an i64 call argument failed to build).
                        // V40-3: by the value's own signedness, as Cranelift
                        // does - an unannotated handler parameter reached
                        // through a generic is a full i64 and sees the slot as
                        // is (a sign-extended `u8` 200 read as -56).
                        let t = self.next_temp();
                        let signed = matches!(
                            arg_ty,
                            Some(MirType::I8 | MirType::I16 | MirType::I32)
                        );
                        let op = if signed { "sext" } else { "zext" };
                        self.emit_line(&format!("  {t} = {op} {ty} {send_val} to i64"));
                        t
                    } else {
                        send_val
                    };
                    self.emit_line(&format!(
                        "  call i64 @kryos_actor_send_i64(i64 {actor_val}, i64 {send_i64})"
                    ));
                }
                // Unlock.
                self.emit_line(&format!(
                    "  call i64 @kryos_actor_unlock_i64(i64 {actor_val})"
                ));
            }
            Instruction::ActorStateLoad {
                dest,
                state_ptr,
                field_offset,
            } => {
                // Load from state_ptr + field_offset * 8.
                // Convert i64 state_ptr to a real pointer, GEP to field, then load.
                // State slots are raw i64; a ptr-typed field (str/array state --
                // e.g. `buf: str`) must inttoptr the slot back to ptr, and an f64
                // field bitcasts, else the SSA def's type mismatches its uses
                // ("'%_N' defined with type 'ptr' but expected 'i64'").
                let ptr_local = self.operand_to_llvm(&Operand::Local(*state_ptr), func);
                let ptr_tmp = self.next_temp();
                self.emit_line(&format!("  {ptr_tmp} = inttoptr i64 {ptr_local} to ptr"));
                let field_ptr = self.next_temp();
                self.emit_line(&format!(
                    "  {field_ptr} = getelementptr i64, ptr {ptr_tmp}, i32 {field_offset}"
                ));
                // Match the def's type to the local's DECLARED LLVM type (the
                // type every use-site renders with), not the raw i64 slot.
                let dest_llvm = self.local_type(*dest);
                let is_mutable = self.mutable_locals.contains(&dest.0);
                let dest_is_agg = dest_llvm.starts_with('{') || dest_llvm.starts_with('%');
                if dest_is_agg {
                    // Aggregate state field (struct/enum/tuple): the slot holds
                    // a boxed pointer (see the ActorStateStore box + the zeroed
                    // box the constructor installs) -- unbox to the aggregate.
                    let slot = self.next_temp();
                    self.emit_line(&format!("  {slot} = load i64, ptr {field_ptr}"));
                    let bp = self.next_temp();
                    self.emit_line(&format!("  {bp} = inttoptr i64 {slot} to ptr"));
                    if is_mutable {
                        let tmp = self.next_temp();
                        self.emit_line(&format!("  {tmp} = load {dest_llvm}, ptr {bp}"));
                        self.emit_line(&format!(
                            "  store {dest_llvm} {tmp}, ptr %_{}.addr",
                            dest.0
                        ));
                    } else {
                        self.emit_line(&format!("  %_{} = load {dest_llvm}, ptr {bp}", dest.0));
                    }
                } else if is_mutable {
                    let tmp = self.next_temp();
                    self.emit_line(&format!("  {tmp} = load i64, ptr {field_ptr}"));
                    // Opaque-pointer stores through the alloca are
                    // bit-compatible for ptr/f64 slots on LP64.
                    self.emit_line(&format!("  store i64 {tmp}, ptr %_{}.addr", dest.0));
                } else if dest_llvm == "ptr" {
                    let tmp = self.next_temp();
                    self.emit_line(&format!("  {tmp} = load i64, ptr {field_ptr}"));
                    self.emit_line(&format!("  %_{} = inttoptr i64 {tmp} to ptr", dest.0));
                } else if dest_llvm == "double" {
                    let tmp = self.next_temp();
                    self.emit_line(&format!("  {tmp} = load i64, ptr {field_ptr}"));
                    self.emit_line(&format!("  %_{} = bitcast i64 {tmp} to double", dest.0));
                } else {
                    self.emit_line(&format!("  %_{} = load i64, ptr {field_ptr}", dest.0));
                }
            }
            Instruction::ActorStateStore {
                state_ptr,
                field_offset,
                value,
            } => {
                // Store value to state_ptr + field_offset * 8. State slots are
                // raw i64: ptr-typed values (str/array state) ptrtoint first,
                // f64 bitcasts (mirrors the ActorSend argument coercion).
                // AGGREGATE values (struct/enum/tuple state fields) are boxed
                // to a heap copy and the pointer stored -- `store i64 %Point`
                // was invalid IR (AOT build failure). Mirrors the spawn-env
                // aggregate capture box; the load side unboxes.
                let ptr_local = self.operand_to_llvm(&Operand::Local(*state_ptr), func);
                let val = self.operand_to_llvm(value, func);
                // Coerce by the value's RENDERED LLVM type (a str-concat dest is
                // declared ptr even when its MIR local says i64).
                let val_ty = self.operand_type(value, func);
                let val = match val_ty.as_str() {
                    "ptr" => {
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = ptrtoint ptr {val} to i64"));
                        t
                    }
                    "double" => {
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = bitcast double {val} to i64"));
                        t
                    }
                    agg if agg.starts_with('{') || agg.starts_with('%') => {
                        let size_ptr = self.next_temp();
                        self.emit_line(&format!(
                            "  {size_ptr} = getelementptr {agg}, ptr null, i32 1"
                        ));
                        let size_i64 = self.next_temp();
                        self.emit_line(&format!(
                            "  {size_i64} = ptrtoint ptr {size_ptr} to i64"
                        ));
                        // A `kryos_calloc` box, like a global's: an owned
                        // struct / enum / tuple slot's overwrite releases the
                        // old box through the same `DropIfNe` (1.4.1 round 11;
                        // the arc box was never freed, one per store).
                        let buf = self.next_temp();
                        self.emit_line(&format!(
                            "  {buf} = call ptr @kryos_calloc(i64 1, i64 {size_i64})"
                        ));
                        self.emit_line(&format!("  store {agg} {val}, ptr {buf}"));
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = ptrtoint ptr {buf} to i64"));
                        t
                    }
                    _ => val,
                };
                let ptr_tmp = self.next_temp();
                self.emit_line(&format!("  {ptr_tmp} = inttoptr i64 {ptr_local} to ptr"));
                let field_ptr = self.next_temp();
                self.emit_line(&format!(
                    "  {field_ptr} = getelementptr i64, ptr {ptr_tmp}, i32 {field_offset}"
                ));
                self.emit_line(&format!("  store i64 {val}, ptr {field_ptr}"));
            }
            Instruction::StoreField {
                object,
                field,
                value,
            } => {
                // Store a value into a struct field at its computed offset.
                // The object is a pointer to the struct; we GEP to the field
                // index and store the value.
                let val = self.operand_to_llvm(value, func);
                let field_idx = self.resolve_field_index(object, field, func);

                // Compute the base pointer of the struct. A by-value aggregate
                // (struct/tuple) local lives in its own `%_N.addr` alloca; GEP
                // into that directly. `operand_to_llvm` would instead LOAD the
                // aggregate VALUE, which then cannot be inttoptr'd (it is not an
                // integer) - the cause of invalid `inttoptr %Struct ... to ptr`
                // IR that clang rejects. Heap structs (i64 handle) and ptr-typed
                // objects still go through the load + inttoptr path.
                let ptr_tmp = match object {
                    Operand::Local(id) if self.global_struct_ptrs.contains_key(&id.0) => {
                        self.global_struct_ptrs[&id.0].clone()
                    }
                    Operand::Local(id)
                        if self.mutable_locals.contains(&id.0) && {
                            let lt = self.local_type(*id);
                            lt.starts_with('%') || lt.starts_with('{')
                        } =>
                    {
                        format!("%_{}.addr", id.0)
                    }
                    _ => {
                        let obj_val = self.operand_to_llvm(object, func);
                        let obj_ty = self.operand_type(object, func);
                        // Coerce object to ptr if not already. Treat void-typed
                        // values as already-ptr (from runtime calls returning ptr).
                        if obj_ty == "ptr" || obj_ty == "void" {
                            obj_val
                        } else {
                            let tmp = self.next_temp();
                            self.emit_line(&format!(
                                "  {tmp} = inttoptr {obj_ty} {obj_val} to ptr"
                            ));
                            tmp
                        }
                    }
                };
                // Address the field. When we know the struct type, use a
                // struct-INDEXED GEP (`getelementptr %S, ptr, i32 0, i32 idx`)
                // so the byte offset honours the real field layout. The old
                // i64-stride GEP (`getelementptr i64, ptr, i32 idx`) assumed
                // every field is 8 bytes and silently mis-addressed any field
                // declared AFTER a >8-byte aggregate field (tuple/nested struct)
                // -- a real AOT miscompile. For all-8-byte structs the two GEPs
                // yield identical offsets, so this is a no-op there.
                let struct_name = self.resolve_struct_name(object, func);
                let field_llvm_ty: Option<String> = struct_name
                    .as_ref()
                    .and_then(|n| self.struct_defs.get(n))
                    .and_then(|fs| fs.get(field_idx))
                    .map(|(_, t)| t.clone())
                    .map(|t| self.sig_ty_to_llvm(&t));
                let field_ptr = self.next_temp();
                match (&struct_name, &field_llvm_ty) {
                    (Some(sn), Some(fty)) => {
                        self.emit_line(&format!(
                            "  {field_ptr} = getelementptr %{sn}, ptr {ptr_tmp}, i32 0, i32 {field_idx}"
                        ));
                        // Aggregate fields ({..}/%Name/[..]) are wider than 8 bytes,
                        // so store the full value with its real type. Scalar 8-byte
                        // fields (i64/ptr/double) keep the opaque `store i64`
                        // (same 8 bytes; avoids re-typing proven scalar stores).
                        if fty.starts_with('{') || fty.starts_with('%') || fty.starts_with('[') {
                            let val_ty = self.operand_type(value, func);
                            let coerced = self.coerce_value(&val, &val_ty, fty);
                            self.emit_line(&format!("  store {fty} {coerced}, ptr {field_ptr}"));
                        } else if fty == "i64" || fty == "ptr" || fty == "double" {
                            // The slot is stored as i64 but the value's SSA type
                            // may be ptr (str constant), double, or i1 - coerce
                            // to the slot first (`store i64 <ptr>` is invalid IR).
                            let val_ty = self
                                .actual_type(&val)
                                .unwrap_or_else(|| self.operand_type(value, func));
                            let val_i64 = if val_ty == "i64" {
                                val.clone()
                            } else {
                                self.coerce_value(&val, &val_ty, "i64")
                            };
                            self.emit_line(&format!("  store i64 {val_i64}, ptr {field_ptr}"));
                        } else {
                            // NARROW scalar field (i8/i16/i32/i1 -- u8/i8/u16/i16/
                            // u32/i32/bool at the source level). Unlike i64/ptr/
                            // double, the LLVM struct type reserves exactly this
                            // field's real width here, not a padded 8 bytes (a
                            // single-narrow-field struct, or the LAST narrow field
                            // with nothing wider after it to force alignment
                            // padding, has NO trailing space at all). Blindly
                            // doing `store i64` here writes past the end of the
                            // alloca -- undefined behavior that LLVM's optimizer
                            // at -O2/-O3 (implied by --release) is free to treat
                            // as unreachable and eliminate, silently dropping the
                            // mutation (verified: `struct Ctr { v: u8 }` then
                            // `c.v = c.v + 10` left `c.v` at its ORIGINAL value on
                            // AOT while JIT wrapped correctly) -- or, when a
                            // narrower field follows without enough padding to
                            // absorb it, overwrites that neighbor's bytes with
                            // garbage (verified: `struct Three { x: u8, y: u8, z:
                            // i64 }` then `t.y = 42` corrupted `z` from 999999 to
                            // 999936). Truncate to the field's real width first so
                            // the store touches only its own bytes.
                            let val_ty = self
                                .actual_type(&val)
                                .unwrap_or_else(|| self.operand_type(value, func));
                            let val_i64 = if val_ty == "i64" {
                                val.clone()
                            } else {
                                self.coerce_value(&val, &val_ty, "i64")
                            };
                            let narrow = self.next_temp();
                            self.emit_line(&format!(
                                "  {narrow} = trunc i64 {val_i64} to {fty}"
                            ));
                            self.emit_line(&format!("  store {fty} {narrow}, ptr {field_ptr}"));
                        }
                    }
                    _ if ptr_tmp.ends_with(".addr") && self.tuple_elem_llvm_ty(object, field_idx, func).is_some() => {
                        // `t.1 = v` on a `let mut` tuple: the tuple is an inline
                        // aggregate in its alloca, so address the element by
                        // the tuple's own layout and store it whole. The i64-
                        // stride fallback boxed a struct element and wrote the
                        // box pointer over the struct's first field.
                        let (tuple_ty, elem_ty) = self.tuple_elem_llvm_ty(object, field_idx, func).unwrap();
                        self.emit_line(&format!(
                            "  {field_ptr} = getelementptr {tuple_ty}, ptr {ptr_tmp}, i32 0, i32 {field_idx}"
                        ));
                        let val_ty = self
                            .actual_type(&val)
                            .unwrap_or_else(|| self.operand_type(value, func));
                        let coerced = self.coerce_value(&val, &val_ty, &elem_ty);
                        self.emit_line(&format!("  store {elem_ty} {coerced}, ptr {field_ptr}"));
                    }
                    _ => {
                        // Unknown struct (heap handle without a resolvable type):
                        // fall back to the legacy i64-stride store.
                        self.emit_line(&format!(
                            "  {field_ptr} = getelementptr i64, ptr {ptr_tmp}, i32 {field_idx}"
                        ));
                        let val_ty = self
                            .actual_type(&val)
                            .unwrap_or_else(|| self.operand_type(value, func));
                        let val_i64 = if val_ty == "i64" {
                            val.clone()
                        } else {
                            self.coerce_value(&val, &val_ty, "i64")
                        };
                        self.emit_line(&format!("  store i64 {val_i64}, ptr {field_ptr}"));
                    }
                }
                // 1.4.1 verifier round 66 (V66-1): a by-value struct local's
                // cleanup slot holds a copy of the whole aggregate, taken at
                // its last assignment. After a field store that copy still
                // names the old field value (already released by the store's
                // `release_if_ne`), so a later throw released it again and
                // leaked the new one. Refresh the slot from the stored place.
                if let Operand::Local(id) = object {
                    if !self.global_struct_ptrs.contains_key(&id.0) {
                        self.mirror_exc_slot(*id, func);
                    }
                }
            }
        }
        Ok(())
    }

    /// Byte size of an LLVM type string as emitted by `sig_ty_to_llvm` /
    /// `mir_type_to_llvm` for a struct field (scalars, named structs, and
    /// inline tuple aggregates -- the only shapes that appear there).
    /// Recurses through named struct types so a single-field wrapper struct
    /// whose own field is exactly one scalar slot (e.g. `Nest<T>` erased to
    /// `Nest___i64 = { i64 }`) is correctly sized at 8 bytes, NOT treated as
    /// "wide" merely because its LLVM spelling is a named `%Type` rather than
    /// a bare scalar -- that distinction (spelling vs real size) is exactly
    /// what `needs_field_repack` must get right.
    fn llvm_type_byte_size(&self, ty: &str) -> u64 {
        match ty {
            "i64" | "ptr" | "double" => 8,
            "i32" => 4,
            "i16" => 2,
            "i8" | "i1" => 1,
            _ => {
                if let Some(name) = ty.strip_prefix('%') {
                    self.struct_defs
                        .get(name)
                        .map(|fields| {
                            fields
                                .iter()
                                .map(|(_, t)| {
                                    let fty = self.sig_ty_to_llvm(t);
                                    self.llvm_type_byte_size(&fty)
                                })
                                .sum()
                        })
                        .unwrap_or(8)
                } else if let Some(inner) =
                    ty.strip_prefix('{').and_then(|s| s.strip_suffix('}'))
                {
                    inner
                        .split(',')
                        .map(|p| self.llvm_type_byte_size(p.trim()))
                        .sum()
                } else {
                    // Unknown/array spelling -- conservatively assume pointer-sized.
                    8
                }
            }
        }
    }

    /// True when `actual_ty` (a real, monomorphized struct) and `agg_ty` (the
    /// callee's declared aggregate param type -- typically a generically
    /// ERASED self/param type where every field is a uniform i64 slot) have
    /// the same field COUNT but differ in per-field REAL BYTE SIZE at some
    /// position: the real struct has a genuinely wide (>8-byte, multi-slot)
    /// field where the erased target expects a single 8-byte slot. That
    /// mismatch is the precise signature of a monomorphized generic struct
    /// whose OWN generic argument resolves to a multi-field aggregate
    /// (`Pair<Pair<i64,i64>, i64>` -- the `first` field is 16 bytes, but the
    /// erased template's `first` slot is one i64). A named struct field that
    /// happens to be exactly 8 bytes (e.g. `Nest<T>`'s single-field wrapper)
    /// is NOT wide despite its `%Name` spelling, and genuinely identical-
    /// layout cases (e.g. a forward-declared struct name vs its literal body)
    /// never trip this either, since sizes match at every position.
    fn needs_field_repack(&self, actual_ty: &str, agg_ty: &str) -> bool {
        let Some(a_name) = actual_ty.strip_prefix('%') else {
            return false;
        };
        let Some(e_name) = agg_ty.strip_prefix('%') else {
            return false;
        };
        let Some(a_fields) = self.struct_defs.get(a_name) else {
            return false;
        };
        let Some(e_fields) = self.struct_defs.get(e_name) else {
            return false;
        };
        if a_fields.len() != e_fields.len() {
            return false;
        }
        a_fields.iter().zip(e_fields.iter()).any(|((_, aty), (_, ety))| {
            let a_llvm = self.sig_ty_to_llvm(aty);
            let e_llvm = self.sig_ty_to_llvm(ety);
            self.llvm_type_byte_size(&a_llvm) > 8 && self.llvm_type_byte_size(&e_llvm) <= 8
        })
    }

    /// Return-side twin of `needs_field_repack`. A generic impl method whose
    /// return type is a bare generic param (`-> A`) is compiled ONCE with
    /// that param erased to a scalar (`i64` in the overwhelming common
    /// case) -- its `define` really returns a narrow scalar. When the CALL
    /// SITE resolves `A` to a genuinely wide (>8-byte, multi-slot)
    /// aggregate, the callee's returned scalar is not the value itself but
    /// a boxed POINTER into the callee's caller-side argument storage
    /// (mirroring the boxing `emit_repacked_erased_arg` already does for
    /// wide byval fields). Returns the callee's real (narrow) LLVM return
    /// type when this applies, so the call site can use the CORRECT scalar
    /// ABI and then unbox, instead of emitting a `call <wide-agg-ty>` that
    /// doesn't match what the callee actually returns (the ABI-mismatch
    /// silent miscompile). Byte-size gated, not name-gated, so single-slot
    /// wrapper generics (`Nest<T>` erased to `{ i64 }`, whose resolved
    /// non-wide return already flows through the normal scalar path) are
    /// NOT affected.
    fn needs_return_unbox(&self, fname: &str, dest_ty: &str) -> Option<String> {
        let callee_ret = self.func_ret_types.get(fname)?;
        // Erasure always flattens an unresolved generic param to `i64` (see
        // `emit_repacked_erased_arg`'s field-slot convention) -- restrict to
        // that exact shape so `inttoptr` below is always well-typed and this
        // never misfires on a callee that genuinely returns some other
        // narrow scalar (e.g. a real `-> bool`/`-> i32` function, which is
        // not an erased-generic boundary and must keep the normal path).
        if callee_ret != "i64" {
            return None;
        }
        if self.llvm_type_byte_size(dest_ty) > 8 {
            Some(callee_ret.clone())
        } else {
            None
        }
    }

    /// Repack a real (possibly wider) aggregate value field-by-field into a
    /// freshly allocated buffer shaped like the callee's erased `agg_ty`,
    /// boxing any field that is itself an aggregate (>8 bytes in the real
    /// struct) into a pointer slot instead of raw-reinterpreting bytes.
    /// Returns the new buffer's SSA name (a `ptr`) to pass as the byval arg.
    fn emit_repacked_erased_arg(&mut self, val: &str, actual_ty: &str, agg_ty: &str) -> String {
        let a_name = actual_ty.strip_prefix('%').unwrap_or(actual_ty).to_string();
        let e_name = agg_ty.strip_prefix('%').unwrap_or(agg_ty).to_string();
        let rbuf = self.next_temp();
        self.emit_line(&format!("  {rbuf} = alloca {actual_ty}"));
        self.emit_line(&format!("  store {actual_ty} {val}, ptr {rbuf}"));
        let ebuf = self.next_temp();
        self.emit_line(&format!("  {ebuf} = alloca {agg_ty}"));
        let a_field_llvm_tys: Vec<String> = self
            .struct_defs
            .get(&a_name)
            .map(|fs| fs.iter().map(|(_, t)| self.sig_ty_to_llvm(t)).collect())
            .unwrap_or_default();
        let e_field_llvm_tys: Vec<String> = self
            .struct_defs
            .get(&e_name)
            .map(|fs| fs.iter().map(|(_, t)| self.sig_ty_to_llvm(t)).collect())
            .unwrap_or_default();
        let field_count = a_field_llvm_tys.len();
        #[allow(clippy::needless_range_loop)] // i also indexes the expected-type fields
        for i in 0..field_count {
            let a_fty = a_field_llvm_tys[i].clone();
            let e_fty = e_field_llvm_tys
                .get(i)
                .cloned()
                .unwrap_or_else(|| "i64".to_string());
            let fptr = self.next_temp();
            self.emit_line(&format!(
                "  {fptr} = getelementptr {actual_ty}, ptr {rbuf}, i32 0, i32 {i}"
            ));
            let is_wide = self.llvm_type_byte_size(&a_fty) > 8;
            let slot_val = if is_wide {
                // Box: the erased slot holds a POINTER to the field's storage,
                // which lives inside rbuf -- valid for the synchronous
                // duration of the call about to be emitted.
                let p = self.next_temp();
                self.emit_line(&format!("  {p} = ptrtoint ptr {fptr} to i64"));
                p
            } else if matches!(a_fty.as_str(), "i64" | "ptr" | "double" | "i1")
                || (!a_fty.starts_with('%')
                    && !a_fty.starts_with('{')
                    && !a_fty.starts_with('['))
            {
                let loaded = self.next_temp();
                self.emit_line(&format!("  {loaded} = load {a_fty}, ptr {fptr}"));
                match a_fty.as_str() {
                    "i64" => loaded,
                    "ptr" => {
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = ptrtoint ptr {loaded} to i64"));
                        t
                    }
                    "double" => {
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = bitcast double {loaded} to i64"));
                        t
                    }
                    "i1" => {
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = zext i1 {loaded} to i64"));
                        t
                    }
                    _ => {
                        // Narrow ints (i8/i16/i32): widen to the uniform i64
                        // slot the erased generic representation expects.
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = sext {a_fty} {loaded} to i64"));
                        t
                    }
                }
            } else {
                // A named struct / inline-tuple field that is narrow (<=8
                // bytes total, e.g. a single-field wrapper like `Nest<T>`
                // erased to `{ i64 }`) is bit-for-bit compatible with the
                // erased i64 slot -- read the underlying bytes directly as
                // i64 rather than through its own (aggregate) LLVM type,
                // which cannot be sign-extended.
                let t = self.next_temp();
                self.emit_line(&format!("  {t} = load i64, ptr {fptr}"));
                t
            };
            let eptr = self.next_temp();
            self.emit_line(&format!(
                "  {eptr} = getelementptr {agg_ty}, ptr {ebuf}, i32 0, i32 {i}"
            ));
            // The erased field is declared i64 in the overwhelming common
            // case (every unresolved generic param erases to I64); coerce
            // defensively if the callee's own struct_defs disagrees.
            if e_fty == "i64" {
                self.emit_line(&format!("  store i64 {slot_val}, ptr {eptr}"));
            } else {
                let coerced = self.coerce_value(&slot_val, "i64", &e_fty);
                self.emit_line(&format!("  store {e_fty} {coerced}, ptr {eptr}"));
            }
        }
        ebuf
    }

    /// Emit a call to a user-defined function that uses byval/sret aggregate ABI.
    /// `ret_agg`: Some(llvm_ty) if return is aggregate (callee uses sret).
    /// `param_aggs[i]`: Some(llvm_ty) if arg i should be passed byval.
    #[allow(clippy::too_many_arguments)]
    fn emit_aggregate_call(
        &mut self,
        fname: &str,
        args: &[Operand],
        dest: LocalId,
        dest_ty: &str,
        is_mutable: bool,
        ret_agg: Option<String>,
        param_aggs: Vec<Option<String>>,
        func: &MirFunction,
    ) {
        let mut arg_parts: Vec<String> = Vec::new();
        // Mailbox boxes of an actor dispatch call (see
        // `MirAttributes::actor_dispatch`), released after the call.
        let mut mailbox_boxes: Vec<String> = Vec::new();

        // Allocate sret buffer if returning aggregate.
        let sret_buf = if let Some(ref agg) = ret_agg {
            let buf = self.next_temp();
            self.emit_line(&format!("  {buf} = alloca {agg}"));
            // A callee that throws returns without writing its result, so the
            // buffer is zeroed at every call (1.4.1): the result read after an
            // unwinding call is a null value the exception cleanup skips, never
            // the previous call's or uninitialized contents.
            self.emit_line(&format!("  store {agg} zeroinitializer, ptr {buf}"));
            arg_parts.push(format!("ptr sret({agg}) {buf}"));
            Some((buf, agg.clone()))
        } else {
            None
        };

        // Emit each arg, allocating + storing byval aggregates.
        let callee_param_types = self.func_param_types.get(fname).cloned();
        for (i, a) in args.iter().enumerate() {
            let actual_ty = self.operand_type(a, func);
            let val = self.operand_to_llvm(a, func);
            let agg = param_aggs.get(i).cloned().flatten();
            if let Some(agg_ty) = agg {
                if actual_ty == agg_ty {
                    // Value is the aggregate by value: spill to a byval buffer.
                    let buf = self.next_temp();
                    self.emit_line(&format!("  {buf} = alloca {agg_ty}"));
                    self.emit_line(&format!("  store {agg_ty} {val}, ptr {buf}"));
                    arg_parts.push(format!("ptr byval({agg_ty}) {buf}"));
                } else if self.needs_field_repack(&actual_ty, &agg_ty) {
                    // Passing a REAL (possibly-inlined-aggregate) monomorphized
                    // struct into a generically-ERASED callee param (e.g. a
                    // generic impl method's `self: Pair<A, B>`, compiled ONCE
                    // with every field flattened to a uniform i64 slot). When
                    // a generic argument itself resolves to a multi-slot
                    // aggregate (`Pair<Pair<i64,i64>, i64>`'s `first` field),
                    // the real struct is WIDER than the erased target and the
                    // two layouts are NOT byte-compatible -- naively spilling
                    // under the real type and reinterpreting via the erased
                    // byval annotation reads a TRAILING field at the wrong
                    // offset (silently returns an inner field's value instead
                    // -- AOT-only miscompile; JIT is correct because Cranelift
                    // always represents an aggregate struct field as a single
                    // boxed pointer slot, never inlined). Repack field-by-field
                    // into a fresh erased-shape buffer, boxing any field that
                    // is itself an aggregate into a pointer slot -- the same
                    // idiom already used for every other generic-erasure
                    // boundary (returns, HOF closures, array elements).
                    let buf = self.emit_repacked_erased_arg(&val, &actual_ty, &agg_ty);
                    arg_parts.push(format!("ptr byval({agg_ty}) {buf}"));
                } else if actual_ty.starts_with('%')
                    || actual_ty.starts_with('{')
                    || actual_ty.starts_with('[')
                {
                    // Aggregate VALUE under a different type spelling (named
                    // %Parser vs the literal body - layouts identical): spill
                    // with the value's own type; the byval annotation keeps
                    // the callee-declared type. The boxed-handle branch below
                    // would emit `inttoptr %Agg` (invalid IR).
                    let buf = self.next_temp();
                    self.emit_line(&format!("  {buf} = alloca {actual_ty}"));
                    self.emit_line(&format!("  store {actual_ty} {val}, ptr {buf}"));
                    arg_parts.push(format!("ptr byval({agg_ty}) {buf}"));
                } else {
                    // Value is a boxed handle (i64/ptr) -- e.g. a struct captured
                    // into a spawn env i64 slot. The box IS a pointer to the
                    // aggregate; pass it directly as byval (the callee copies).
                    // Without this, `store %Agg <i64>` mismatched (`i64 but
                    // expected %Router`).
                    let p = if actual_ty == "ptr" {
                        val
                    } else {
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = inttoptr {actual_ty} {val} to ptr"));
                        t
                    };
                    arg_parts.push(format!("ptr byval({agg_ty}) {p}"));
                    if func.attributes.actor_dispatch {
                        mailbox_boxes.push(p);
                    }
                }
            } else {
                let expected_ty = callee_param_types
                    .as_ref()
                    .and_then(|pts| pts.get(i))
                    .cloned()
                    .unwrap_or_else(|| actual_ty.clone());
                if func.attributes.actor_dispatch && actual_ty == "i64" && expected_ty.starts_with('{') {
                    // A by-value enum message argument: load it out of the
                    // mailbox box `ActorSend` allocated, then release the box.
                    let p = self.next_temp();
                    self.emit_line(&format!("  {p} = inttoptr i64 {val} to ptr"));
                    let v = self.next_temp();
                    self.emit_line(&format!("  {v} = load {expected_ty}, ptr {p}"));
                    arg_parts.push(format!("{expected_ty} {v}"));
                    mailbox_boxes.push(p);
                    continue;
                }
                let coerced = self.coerce_value(&val, &actual_ty, &expected_ty);
                arg_parts.push(format!("{expected_ty} {coerced}"));
            }
        }
        let arg_list = arg_parts.join(", ");

        if let Some((buf, agg)) = sret_buf {
            self.emit_line(&format!("  call void @{fname}({arg_list})"));
            // Load result into %_dest (or store into alloca for mutable dest).
            if is_mutable {
                let tmp = self.next_temp();
                self.emit_line(&format!("  {tmp} = load {agg}, ptr {buf}"));
                self.emit_line(&format!("  store {agg} {tmp}, ptr %_{}.addr", dest.0));
            } else {
                self.emit_line(&format!("  %_{} = load {agg}, ptr {buf}", dest.0));
            }
        } else if dest_ty == "void" {
            self.emit_line(&format!("  call void @{fname}({arg_list})"));
        } else if self
            .func_ret_types
            .get(fname)
            .is_some_and(|t| t == "void")
        {
            // The CALLEE returns void but the call site bound a (non-void) dest
            // -- e.g. an actor dispatch assigns every handler call to a temp,
            // and a void handler (`fn show(p: Point)`) taking an aggregate arg
            // reached this path. Naming a void call (`%t = call void @f(..)`) is
            // invalid IR. Emit the void call unnamed; the dest is unused.
            self.emit_line(&format!("  call void @{fname}({arg_list})"));
            // Ownership round K: a `-> !` callee bound to a value (`let n: i64 = g()`) is void
            // too, and its dest IS read after the call (never at run time: the callee panics
            // before returning). Define it, or the IR names an undefined value.
            if is_mutable {
                self.emit_line(&format!("  store {dest_ty} zeroinitializer, ptr %_{}.addr", dest.0));
            } else {
                self.emit_line(&format!("  %_{} = freeze {dest_ty} zeroinitializer", dest.0));
            }
        } else if let Some(callee_ret_ty) = self.needs_return_unbox(fname, dest_ty) {
            // The callee's actual `define` returns a narrow erased scalar
            // (`callee_ret_ty`), but the call site's resolved `dest_ty` is a
            // wide aggregate -- call with the callee's REAL scalar ABI (not
            // `dest_ty`, which would mismatch the callee's true signature),
            // then unbox: the returned scalar is a pointer into the
            // caller's own byval-repack buffer (`emit_repacked_erased_arg`'s
            // `rbuf`, alloca'd above for this same call), valid through this
            // call and this immediate load. Load copies the aggregate out of
            // that buffer into the destination right away, before `rbuf`
            // could be reused.
            let raw = self.next_temp();
            self.emit_line(&format!(
                "  {raw} = call {callee_ret_ty} @{fname}({arg_list})"
            ));
            let ptr_tmp = self.next_temp();
            self.emit_line(&format!(
                "  {ptr_tmp} = inttoptr {callee_ret_ty} {raw} to ptr"
            ));
            if is_mutable {
                let tmp = self.next_temp();
                self.emit_line(&format!("  {tmp} = load {dest_ty}, ptr {ptr_tmp}"));
                self.emit_line(&format!("  store {dest_ty} {tmp}, ptr %_{}.addr", dest.0));
            } else {
                self.emit_line(&format!("  %_{} = load {dest_ty}, ptr {ptr_tmp}", dest.0));
            }
        } else if self
            .func_ret_types
            .get(fname)
            .is_some_and(|t| t != dest_ty)
        {
            // Narrow-return twin of the `needs_return_unbox` case above. A
            // generic impl method with a bare `-> T` return is compiled ONCE
            // with `T` erased to a scalar `i64` slot -- its `define` really
            // returns `i64` (RAX). When a chained/doubly-nested call site
            // resolves `T` to a DIFFERENT narrow (<=8-byte) type -- `f64`
            // (returned in XMM0, not RAX) or a single-field newtype struct
            // wrapping one -- `dest_ty` diverges from the callee's true
            // return type without being "wide" enough to trip
            // `needs_return_unbox`. Emitting `call dest_ty @fname(...)`
            // directly (the old fallback below) asks LLVM to fetch the
            // return value from the ABI location for `dest_ty`, which the
            // callee never wrote: on AOT this silently read stale/zeroed
            // XMM0 instead of the real bits in RAX (`Box<Box<f64>>.get()
            // .get()` printed `0` instead of `3.5`; the JIT was unaffected
            // since Cranelift always dispatches on the call site's own
            // type). Call with the callee's REAL scalar return type, then
            // reinterpret via `coerce_value` (bitcast for float, an
            // insertvalue rebuild for a narrow single-field struct) so the
            // actual returned bits are what get read, not a different
            // register.
            let actual_ret_ty = self.func_ret_types.get(fname).cloned().unwrap();
            let raw = self.next_temp();
            self.emit_line(&format!(
                "  {raw} = call {actual_ret_ty} @{fname}({arg_list})"
            ));
            let coerced = self.coerce_value(&raw, &actual_ret_ty, dest_ty);
            if is_mutable {
                self.emit_line(&format!(
                    "  store {dest_ty} {coerced}, ptr %_{}.addr",
                    dest.0
                ));
            } else {
                let name = format!("%_{}", dest.0);
                self.emit_identity_copy(&name, dest_ty, &coerced);
            }
        } else if is_mutable {
            let tmp = self.next_temp();
            self.emit_line(&format!("  {tmp} = call {dest_ty} @{fname}({arg_list})"));
            self.emit_line(&format!("  store {dest_ty} {tmp}, ptr %_{}.addr", dest.0));
        } else {
            self.emit_line(&format!(
                "  %_{} = call {dest_ty} @{fname}({arg_list})",
                dest.0
            ));
        }
        for b in &mailbox_boxes {
            self.emit_line(&format!("  call void @kryos_arc_release(ptr {b})"));
        }
    }

    #[allow(clippy::if_same_then_else)]
    fn emit_assign(
        &mut self,
        dest: LocalId,
        value: &RValue,
        func: &MirFunction,
    ) -> Result<(), CodegenError> {
        let dest_ty = self.local_type(dest);
        let is_mutable = self.mutable_locals.contains(&dest.0);

        match value {
            // ----- Simple use / copy -----
            RValue::Use(op) => {
                let val = self.operand_to_llvm(op, func);
                let mut val_ty = self.operand_type(op, func);
                // If MIR reports void but we have a real SSA value, recover the
                // actual LLVM type from the value tracker. This avoids substituting
                // null/0 for legitimate pointer/integer values whose MIR type was
                // lost (e.g. ARC handles assigned to `let b = a`).
                if val_ty == "void" {
                    if let Some(real_ty) = self.actual_type(&val) {
                        if real_ty != "void" {
                            val_ty = real_ty;
                        }
                    }
                }
                // If the destination MIR type is void, fall back to the source's
                // LLVM type (or ptr) so we still produce a usable SSA value.
                let effective_dest_ty = if dest_ty == "void" {
                    if val_ty == "void" {
                        "ptr".to_string()
                    } else {
                        val_ty.clone()
                    }
                } else {
                    dest_ty.clone()
                };
                // Coerce value to the destination type if they differ.
                let mut coerced = self.coerce_value(&val, &val_ty, &effective_dest_ty);
                // @copy struct with heap fields: clone the heap fields so each
                // copy owns its own data - same semantics as the Cranelift
                // backend's deep copy on `let c = b` (gotcha #23 unification).
                if let Operand::Local(src_id) = op {
                    coerced = self.maybe_deep_copy_struct_fields(
                        &coerced,
                        *src_id,
                        func,
                        &effective_dest_ty,
                    );
                }
                if is_mutable {
                    // For mutable locals: compute value, store to alloca.
                    let tmp = self.next_temp();
                    self.emit_identity_copy(&tmp, &effective_dest_ty, &coerced);
                    self.emit_line(&format!(
                        "  store {effective_dest_ty} {tmp}, ptr %_{}.addr",
                        dest.0
                    ));
                } else {
                    let name = format!("%_{}", dest.0);
                    self.emit_identity_copy(&name, &effective_dest_ty, &coerced);
                }
            }

            // ----- Binary ops -----
            RValue::BinOp { op, left, right } => {
                // String operations: dispatch to runtime instead of integer ops.
                let is_string =
                    Self::operand_is_string(left, func) || Self::operand_is_string(right, func);
                // Unsigned if either operand is an unsigned integer type - 
                // drives unsigned div/rem, comparison, and logical shr below.
                let is_unsigned = Self::operand_is_unsigned(left, func)
                    || Self::operand_is_unsigned(right, func);

                if is_string && *op == MirBinOp::Add {
                    let left_val = self.operand_to_llvm(left, func);
                    let left_ty = self.operand_type(left, func);
                    let right_val = self.operand_to_llvm(right, func);
                    let right_ty = self.operand_type(right, func);
                    // Coerce to ptr if operands are i64 (string handles).
                    let left_ptr = self.coerce_value(&left_val, &left_ty, "ptr");
                    let right_ptr = self.coerce_value(&right_val, &right_ty, "ptr");
                    if is_mutable {
                        let tmp = self.next_temp();
                        self.emit_line(&format!(
                            "  {tmp} = call ptr @kryos_string_concat(ptr {left_ptr}, ptr {right_ptr})"
                        ));
                        self.emit_line(&format!("  store ptr {tmp}, ptr %_{}.addr", dest.0));
                    } else {
                        self.emit_line(&format!(
                            "  %_{} = call ptr @kryos_string_concat(ptr {left_ptr}, ptr {right_ptr})",
                            dest.0
                        ));
                        // The dest is DEFINED as ptr here even when its
                        // declared local type is the erased i64 slot (a
                        // generic lambda body's `x + suffix` at T=str).
                        // Track the real SSA type so downstream consumers --
                        // notably the `ret` coercion -- see ptr and ptrtoint
                        // into an i64-declared return instead of emitting
                        // invalid `ret i64 %ptr`.
                        self.track_type(&format!("%_{}", dest.0), "ptr");
                    }
                } else if is_string
                    && matches!(
                        op,
                        MirBinOp::Lt | MirBinOp::Gt | MirBinOp::LtEq | MirBinOp::GtEq
                    )
                {
                    // String ordering: kryos_string_compare(a, b) -> -1/0/+1,
                    // then an integer compare against 0. Without this arm the
                    // generic path compared the HANDLE POINTERS ("a" < "b"
                    // was whichever allocated lower - Cranelift has had the
                    // dispatch since v1).
                    let left_val = self.operand_to_llvm(left, func);
                    let left_ty = self.operand_type(left, func);
                    let right_val = self.operand_to_llvm(right, func);
                    let right_ty = self.operand_type(right, func);
                    let left_ptr = self.coerce_value(&left_val, &left_ty, "ptr");
                    let right_ptr = self.coerce_value(&right_val, &right_ty, "ptr");
                    let cmp = self.next_temp();
                    self.emit_line(&format!(
                        "  {cmp} = call i64 @kryos_string_compare(ptr {left_ptr}, ptr {right_ptr})"
                    ));
                    let pred = match op {
                        MirBinOp::Lt => "slt",
                        MirBinOp::Gt => "sgt",
                        MirBinOp::LtEq => "sle",
                        _ => "sge",
                    };
                    let res = if is_mutable {
                        self.next_temp()
                    } else {
                        format!("%_{}", dest.0)
                    };
                    self.emit_line(&format!("  {res} = icmp {pred} i64 {cmp}, 0"));
                    self.track_type(&res, "i1");
                    if is_mutable {
                        self.emit_line(&format!("  store i1 {res}, ptr %_{}.addr", dest.0));
                    }
                } else if is_string && (*op == MirBinOp::Eq || *op == MirBinOp::Neq) {
                    let left_val = self.operand_to_llvm(left, func);
                    let left_ty = self.operand_type(left, func);
                    let right_val = self.operand_to_llvm(right, func);
                    let right_ty = self.operand_type(right, func);
                    // Coerce to ptr if operands are i64 (string handles).
                    let left_ptr = self.coerce_value(&left_val, &left_ty, "ptr");
                    let right_ptr = self.coerce_value(&right_val, &right_ty, "ptr");
                    let eq_tmp = self.next_temp();
                    self.emit_line(&format!(
                        "  {eq_tmp} = call i1 @kryos_string_eq(ptr {left_ptr}, ptr {right_ptr})"
                    ));
                    if *op == MirBinOp::Neq {
                        let neq_tmp = if is_mutable {
                            self.next_temp()
                        } else {
                            format!("%_{}", dest.0)
                        };
                        self.emit_line(&format!("  {neq_tmp} = xor i1 {eq_tmp}, 1"));
                        if is_mutable {
                            self.emit_line(&format!("  store i1 {neq_tmp}, ptr %_{}.addr", dest.0));
                        }
                    } else if is_mutable {
                        self.emit_line(&format!("  store i1 {eq_tmp}, ptr %_{}.addr", dest.0));
                    } else {
                        // eq_tmp is a temp, need to assign to dest
                        self.emit_line(&format!("  %_{} = xor i1 {eq_tmp}, 0", dest.0));
                    }
                } else {
                    let mut left_val = self.operand_to_llvm(left, func);
                    let mut right_val = self.operand_to_llvm(right, func);
                    let is_float = self.operand_is_float(left, func);
                    let mut operand_ty = self.operand_type(left, func);
                    let mut right_ty = self.operand_type(right, func);
                    {
                        let bits_of = |t: &str| -> u32 {
                            match t {
                                "i8" => 8,
                                "i16" => 16,
                                "i32" => 32,
                                "i1" => 1,
                                _ => 64,
                            }
                        };
                        let (lb, rb) = (bits_of(&operand_ty), bits_of(&right_ty));
                        let (lu, ru) = (Self::operand_is_unsigned(left, func), Self::operand_is_unsigned(right, func));
                        let op_unsigned = if lb > rb { lu } else if rb > lb { ru } else { lu || ru };
                        let dest_shape = func.locals.iter().find(|l| l.id == dest).and_then(|l| ll_int_shape(&l.ty));
                        // Two constants carry no signedness of their own: the slot's decides.
                        let op_unsigned = match dest_shape {
                            Some((_, du)) if matches!(left, Operand::Constant(_)) && matches!(right, Operand::Constant(_)) => du,
                            _ => op_unsigned,
                        };
                        self.pending_arith = Some((dest_shape, op_unsigned, lb));
                    }
                    // Mixed integer widths widen to the WIDEST side (never
                    // truncate): coercing an i64 mask constant down to the
                    // i8 of a u8 operand made `x & 255` a no-op and defined
                    // the dest at the wrong width vs its declared i64 local.
                    let int_w = |t: &str| -> Option<u8> {
                        match t {
                            "i8" => Some(1),
                            "i16" => Some(2),
                            "i32" => Some(3),
                            "i64" => Some(4),
                            _ => None,
                        }
                    };
                    if !is_float {
                        if let (Some(lw), Some(rw)) = (int_w(&operand_ty), int_w(&right_ty)) {
                            if lw != rw {
                                // Widen the narrower operand to the wider width.
                                // Each operand extends per ITS OWN signedness: a
                                // u8 must zero-extend (`u8 200 >> 1` = 100, not the
                                // arithmetic-shift 228 a sign-extend produced) --
                                // AOT diverged from the JIT on every narrow-unsigned
                                // bitwise/shift op (Pass-18).
                                let left_unsigned = Self::operand_is_unsigned(left, func);
                                let right_unsigned = Self::operand_is_unsigned(right, func);
                                let wide = if lw > rw { operand_ty.clone() } else { right_ty.clone() };
                                if operand_ty != wide {
                                    left_val = self.coerce_value_ext(&left_val, &operand_ty, &wide, left_unsigned);
                                    operand_ty = wide.clone();
                                }
                                if right_ty != wide {
                                    right_val = self.coerce_value_ext(&right_val, &right_ty, &wide, right_unsigned);
                                    right_ty = wide;
                                }
                            }
                        }
                    }
                    // Both operands must share LLVM type for `add`/`sub`/etc.
                    // The left operand defines the canonical type; coerce
                    // right to match. This catches the common case of mixing
                    // i64 locals with i32 function returns (e.g. score + bool_to_int(...)).
                    if right_ty != operand_ty {
                        right_val = self.coerce_value(&right_val, &right_ty, &operand_ty);
                    }
                    // If left is bool (i1) and we are doing an arithmetic op,
                    // widen both to i64 so the add/sub is well-typed.
                    if operand_ty == "i1" && matches!(op,
                        MirBinOp::Add | MirBinOp::Sub | MirBinOp::Mul | MirBinOp::Div |
                        MirBinOp::Mod | MirBinOp::BitAnd | MirBinOp::BitOr | MirBinOp::BitXor |
                        MirBinOp::Shl | MirBinOp::Shr
                    ) {
                        left_val = self.coerce_value(&left_val, "i1", "i64");
                        right_val = self.coerce_value(&right_val, "i1", "i64");
                        let operand_ty_w = "i64".to_string();
                        if is_mutable {
                            let tmp = self.next_temp();
                            self.emit_binop_to(&tmp, *op, &left_val, &right_val, &operand_ty_w, is_float, is_unsigned)?;
                            // Bring result to dest_ty before store; widening/narrowing
                            // mismatch (e.g. i64 -> i32 local) would otherwise emit
                            // a verifier error.
                            let coerced = self.coerce_value(&tmp, &operand_ty_w, &dest_ty);
                            self.emit_line(&format!("  store {dest_ty} {coerced}, ptr %_{}.addr", dest.0));
                        } else {
                            self.emit_binop(dest, *op, &left_val, &right_val, &operand_ty_w, is_float, is_unsigned)?;
                        }
                    } else if is_mutable {
                        let tmp = self.next_temp();
                        self.emit_binop_to(
                            &tmp,
                            *op,
                            &left_val,
                            &right_val,
                            &operand_ty,
                            is_float,
                            is_unsigned,
                        )?;
                        // Operand-type result may differ from dest_ty (e.g. an i64
                        // subtraction stored into an i32 local). Coerce before
                        // storing so the verifier accepts the IR.
                        let coerced = self.coerce_value(&tmp, &operand_ty, &dest_ty);
                        self.emit_line(&format!("  store {dest_ty} {coerced}, ptr %_{}.addr", dest.0));
                    } else {
                        // Immutable dest: when the (possibly widened) op type
                        // differs from the declared local type, compute into a
                        // temp and define %_N at dest_ty - otherwise call
                        // sites that pass %_N at its declared width emit
                        // mismatched IR. Comparisons always produce i1 and
                        // match a bool dest.
                        let is_cmp = matches!(
                            op,
                            MirBinOp::Eq
                                | MirBinOp::Neq
                                | MirBinOp::Lt
                                | MirBinOp::Gt
                                | MirBinOp::LtEq
                                | MirBinOp::GtEq
                        );
                        if !is_cmp && operand_ty != dest_ty {
                            let tmp = self.next_temp();
                            self.emit_binop_to(&tmp, *op, &left_val, &right_val, &operand_ty, is_float, is_unsigned)?;
                            let coerced = self.coerce_value(&tmp, &operand_ty, &dest_ty);
                            let name = format!("%_{}", dest.0);
                            self.emit_identity_copy(&name, &dest_ty, &coerced);
                        } else {
                            self.emit_binop(dest, *op, &left_val, &right_val, &operand_ty, is_float, is_unsigned)?;
                        }
                    }
                }
            }

            // ----- Unary ops -----
            RValue::UnOp { op, operand } => {
                let val = self.operand_to_llvm(operand, func);
                let operand_ty = self.operand_type(operand, func);
                let is_float = self.operand_is_float(operand, func);
                self.pending_neg_unsigned = Some(Self::operand_is_unsigned(operand, func));

                if is_mutable {
                    let tmp = self.next_temp();
                    self.emit_unop_to(&tmp, *op, &val, &operand_ty, is_float)?;
                    self.emit_line(&format!("  store {dest_ty} {tmp}, ptr %_{}.addr", dest.0));
                } else {
                    self.emit_unop(dest, *op, &val, &operand_ty, is_float)?;
                }
            }

            // ----- Struct share (one more owner; see kryos_mir::ir::STRUCT_SHARE_FN) -----
            RValue::Call { func: fname, args }
                if fname == kryos_mir::ir::STRUCT_SHARE_FN && args.len() == 1 =>
            {
                if let Operand::Local(src) = &args[0] {
                    let mir_ty = func.locals.iter().find(|l| l.id == *src).map(|l| l.ty.clone());
                    if let Some(MirType::Struct(name)) = mir_ty {
                        let val = self.operand_to_llvm(&args[0], func);
                        let llvm_ty = self.local_type(*src);
                        if llvm_ty.starts_with('%') {
                            // Inline aggregate: the copies share each heap
                            // leaf, so each leaf gets one more reference.
                            let buf = self.next_temp();
                            self.emit_line(&format!("  {buf} = alloca {llvm_ty}"));
                            self.emit_line(&format!("  store {llvm_ty} {val}, ptr {buf}"));
                            self.emit_struct_share(&buf, &name);
                        } else {
                            // Boxed: one more owner of the box; the boxed
                            // Drop path below checks it before freeing.
                            let p = self.coerce_value(&val, &llvm_ty, "ptr");
                            self.emit_line(&format!("  call ptr @kryos_struct_retain(ptr {p})"));
                        }
                    } else if let Some(MirType::Tuple(elems)) = mir_ty.clone() {
                        // Inline tuple: one more reference on every heap leaf
                        // (the mirror of emit_tuple_drop).
                        let val = self.operand_to_llvm(&args[0], func);
                        let llvm_ty = self.local_type(*src);
                        if llvm_ty.starts_with('{') {
                            let buf = self.next_temp();
                            self.emit_line(&format!("  {buf} = alloca {llvm_ty}"));
                            self.emit_line(&format!("  store {llvm_ty} {val}, ptr {buf}"));
                            self.emit_tuple_share(&buf, &llvm_ty, &elems);
                        }
                    } else if let Some(MirType::Enum(name)) = mir_ty {
                        let val = self.operand_to_llvm(&args[0], func);
                        let llvm_ty = self.local_type(*src);
                        if llvm_ty.starts_with('{') {
                            // Inline `{ tag, words.. }`: retain the active
                            // variant's heap payload words.
                            let buf = self.next_temp();
                            self.emit_line(&format!("  {buf} = alloca {llvm_ty}"));
                            self.emit_line(&format!("  store {llvm_ty} {val}, ptr {buf}"));
                            self.emit_enum_share_payload(&buf, &name);
                        } else {
                            // Boxed enum: one more owner of the box (the boxed
                            // enum drop checks it first).
                            let p = self.coerce_value(&val, &llvm_ty, "ptr");
                            self.emit_line(&format!("  call ptr @kryos_struct_retain(ptr {p})"));
                        }
                    }
                }
                if is_mutable {
                    self.emit_line(&format!("  store i64 0, ptr %_{}.addr", dest.0));
                } else {
                    self.emit_line(&format!("  %_{} = add i64 0, 0", dest.0));
                }
            }

            // ----- Float global read (G4 round 37): the slot holds the
            // value's bits, as kryos_global_set's store below put them (a
            // numeric conversion read `let mut D: f64 = 2.5` back as 0). -----
            RValue::Call { func: fname, args }
                if fname == "kryos_global_get" && args.len() == 1 && (dest_ty == "double" || dest_ty == "float") =>
            {
                let name_val = self.operand_to_llvm(&args[0], func);
                let name_ty = self.operand_type(&args[0], func);
                let name_i64 = self.coerce_value(&name_val, &name_ty, "i64");
                let raw = self.next_temp();
                self.emit_line(&format!("  {raw} = call i64 @kryos_global_get(i64 {name_i64})"));
                let d = self.next_temp();
                self.emit_line(&format!("  {d} = bitcast i64 {raw} to double"));
                let v = if dest_ty == "float" {
                    let f = self.next_temp();
                    self.emit_line(&format!("  {f} = fptrunc double {d} to float"));
                    f
                } else {
                    d
                };
                if is_mutable {
                    self.emit_line(&format!("  store {dest_ty} {v}, ptr %_{}.addr", dest.0));
                } else {
                    self.emit_line(&format!("  %_{} = fadd {dest_ty} {v}, -0.0", dest.0));
                }
            }

            // ----- Struct global read (`global_get_struct`): the slot holds
            // a pointer to the heap box kryos_global_set's boxing made. -----
            RValue::Call { func: fname, args }
                if fname == "kryos_global_get" && args.len() == 1 && dest_ty.starts_with('%') =>
            {
                let name_val = self.operand_to_llvm(&args[0], func);
                let name_ty = self.operand_type(&args[0], func);
                let name_i64 = self.coerce_value(&name_val, &name_ty, "i64");
                let raw = self.next_temp();
                self.emit_line(&format!("  {raw} = call i64 @kryos_global_get(i64 {name_i64})"));
                let p = self.next_temp();
                self.emit_line(&format!("  {p} = inttoptr i64 {raw} to ptr"));
                self.global_struct_ptrs.insert(dest.0, p.clone());
                if is_mutable {
                    let v = self.next_temp();
                    self.emit_line(&format!("  {v} = load {dest_ty}, ptr {p}"));
                    self.emit_line(&format!("  store {dest_ty} {v}, ptr %_{}.addr", dest.0));
                } else {
                    self.emit_line(&format!("  %_{} = load {dest_ty}, ptr {p}", dest.0));
                }
            }

            // ----- Function call -----
            RValue::Call { func: fname, args } => {
                let remapped_args = remap_tuple_dup_kind(fname, args);
                let args = remapped_args.as_ref().unwrap_or(args);
                // A tuple map value is an arc box here, not the tuple handle
                // MIR names (see kryos-rt `kryos_tuple_box_release_if_ne`).
                let box_release = "kryos_tuple_box_release_if_ne".to_string();
                let fname = if fname == "kryos_tuple_handle_release_if_ne" { &box_release } else { fname };
                // `wrapping_add/sub/mul` on a 64-bit type is the plain LLVM op
                // (two's complement wraps the same signed or unsigned), not a
                // runtime call: the explicit opt-out of the overflow trap must
                // not be slower than the trap (fib with wrapping_add ran 4x
                // slower than with `+`). Narrow widths keep the runtime helper.
                if fname == "kryos_int_arith" && args.len() == 5 {
                    if let (Operand::Constant(Constant::Int(k @ 0..=2)), Operand::Constant(Constant::Int(64))) =
                        (&args[0], &args[3])
                    {
                        let op = ["add", "sub", "mul"][*k as usize];
                        let a = self.operand_to_llvm(&args[1], func);
                        let a_ty = self.operand_type(&args[1], func);
                        let a = self.coerce_value(&a, &a_ty, "i64");
                        let b = self.operand_to_llvm(&args[2], func);
                        let b_ty = self.operand_type(&args[2], func);
                        let b = self.coerce_value(&b, &b_ty, "i64");
                        if is_mutable {
                            let t = self.next_temp();
                            self.emit_line(&format!("  {t} = {op} i64 {a}, {b}"));
                            self.emit_line(&format!("  store i64 {t}, ptr %_{}.addr", dest.0));
                        } else {
                            self.emit_line(&format!("  %_{} = {op} i64 {a}, {b}", dest.0));
                        }
                        return Ok(());
                    }
                }
                // `type_of` is resolved at COMPILE TIME from the argument's
                // static MIR type, exactly like the Cranelift backend. It was
                // routed to the runtime `kryos_builtin_type_of(i64)`, which only
                // sees the erased i64 slot -- so a concretely-typed
                // array/struct/str/tuple reported "i64" on AOT while the JIT
                // returned the real tag (e.g. `type_of(nested[0])` = "array" on
                // JIT, "i64" on AOT). The result is an immortal interned string,
                // materialized exactly like RValue::ConstString.
                if fname == "type_of" && args.len() == 1 {
                    let tyname = mir_type_name_of_operand(&args[0], func);
                    let global_name = self
                        .string_constants
                        .get(tyname)
                        .cloned()
                        .unwrap_or_else(|| self.intern_string(tyname));
                    if is_mutable {
                        self.emit_line(&format!(
                            "  store ptr {global_name}.hdr, ptr %_{}.addr",
                            dest.0
                        ));
                    } else {
                        self.emit_line(&format!(
                            "  %_{} = getelementptr i8, ptr {global_name}.hdr, i64 0",
                            dest.0
                        ));
                    }
                    return Ok(());
                }
                // Handle print/println/eprintln before building arg_list to
                // avoid double-evaluating operands (which would emit duplicate
                // kryos_string_new calls for string constants).
                if matches!(fname.as_str(), "println" | "print" | "eprintln") {
                    let print_fn = match fname.as_str() {
                        "println" => "kryos_println_str",
                        "print" => "kryos_print_str",
                        _ => "kryos_eprintln_str",
                    };
                    if args.is_empty() {
                        self.emit_line(&format!("  call void @{print_fn}(ptr null)"));
                    } else if Self::operand_is_string(&args[0], func) {
                        let val = self.operand_to_llvm(&args[0], func);
                        let val_ty = self.operand_type(&args[0], func);
                        let val_ptr = self.coerce_value(&val, &val_ty, "ptr");
                        self.emit_line(&format!("  call void @{print_fn}(ptr {val_ptr})"));
                    } else {
                        // Non-string arg: convert to string first, dispatching on type
                        // (bool/float/int produce different formats; previously all i64).
                        let val = self.operand_to_llvm(&args[0], func);
                        let val_ty = self.operand_type(&args[0], func);
                        let (runtime_fn, call_arg) = if val_ty == "double" || val_ty == "float" {
                            let coerced = if val_ty == "float" {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = fpext float {val} to double"
                                ));
                                tmp
                            } else {
                                val.clone()
                            };
                            ("kryos_f64_to_string", format!("double {coerced}"))
                        } else if val_ty == "i1" {
                            let ext = self.next_temp();
                            self.emit_line(&format!("  {ext} = zext i1 {val} to i64"));
                            ("kryos_bool_to_string", format!("i64 {ext}"))
                        } else if val_ty == "ptr" {
                            let as_i64 = self.next_temp();
                            self.emit_line(&format!("  {as_i64} = ptrtoint ptr {val} to i64"));
                            ("kryos_builtin_to_string", format!("i64 {as_i64}"))
                        } else {
                            // Integer types: coerce to i64 for the string formatter.
                            // Unsigned narrow ints must ZERO-extend -- coerce_value's
                            // sext arm would print a direct `println(u8=200)` as -56,
                            // a JIT/AOT divergence (Cranelift zero-extends here). A
                            // 64-bit unsigned value additionally uses the unsigned
                            // formatter. Mirrors the explicit to_string() builtin path.
                            let is_unsigned = Self::operand_is_unsigned(&args[0], func);
                            let coerced = if is_unsigned
                                && matches!(val_ty.as_str(), "i8" | "i16" | "i32")
                            {
                                let tmp = self.next_temp();
                                self.emit_line(&format!("  {tmp} = zext {val_ty} {val} to i64"));
                                self.track_type(&tmp, "i64");
                                tmp
                            } else {
                                self.coerce_value(&val, &val_ty, "i64")
                            };
                            let fmt_fn = if is_unsigned {
                                "kryos_u64_to_string"
                            } else {
                                "kryos_builtin_to_string"
                            };
                            (fmt_fn, format!("i64 {coerced}"))
                        };
                        let handle_i64 = self.next_temp();
                        self.emit_line(&format!(
                            "  {handle_i64} = call i64 @{runtime_fn}({call_arg})"
                        ));
                        let handle_ptr = self.next_temp();
                        self.emit_line(&format!(
                            "  {handle_ptr} = inttoptr i64 {handle_i64} to ptr"
                        ));
                        self.emit_line(&format!("  call void @{print_fn}(ptr {handle_ptr})"));
                        // The formatted text is this call's own temporary
                        // (1.4.1: `println(n)` leaked one string per call).
                        self.emit_line(&format!("  call void @kryos_string_free(ptr {handle_ptr})"));
                    }
                } else if fname == "__kryos_struct_index_clone" && args.len() == 1 {
                    // Synthetic marker MIR lowering inserts for `push(dest_arr,
                    // struct_index_or_field_read)` (see kryos-mir/src/lower.rs
                    // and the Cranelift codegen's handling of the same call
                    // name via `emit_struct_deep_copy`). The struct AGGREGATE
                    // itself is fine as a passthrough here: LLVM's `load %S,
                    // ptr p` already yields an INDEPENDENT SSA value (a fresh
                    // copy of the aggregate's bytes), unlike Cranelift's raw
                    // shared struct pointer. But when a field's bytes ARE a
                    // pointer to further heap data (str/array/map/fn/shared),
                    // copying the aggregate only copies the POINTER VALUE --
                    // the destination struct and the source container's
                    // struct then both reference the SAME array/string/map,
                    // and each one's ordinary drop frees it once -> a real
                    // double-free at teardown (conf_nested_arrays.kry: a
                    // `Row { cells: [str] }` filtered via `push(passing,
                    // table[fi])` reported `str DOUBLE-FREE content="p"` +
                    // `array DOUBLE-FREE` on the shared `cells` array/strings
                    // -- AOT-only; Cranelift's own `emit_struct_deep_copy`
                    // clones/retains these same fields). Deep-copy any
                    // heap-owning field so the destination owns independent
                    // references; scalar fields and nested-struct fields
                    // (H21: shared, matching Cranelift) are untouched.
                    let val = self.operand_to_llvm(&args[0], func);
                    let val_ty = self.operand_type(&args[0], func);
                    let coerced = self.coerce_value(&val, &val_ty, &dest_ty);
                    let coerced = if let Some(sname) =
                        func.locals.iter().find(|l| l.id == dest).and_then(|l| match &l.ty {
                            MirType::Struct(n) => Some(n.clone()),
                            _ => None,
                        })
                    {
                        self.deep_copy_struct_index_clone(&coerced, &sname, &dest_ty)
                    } else {
                        coerced
                    };
                    if is_mutable {
                        self.emit_line(&format!(
                            "  store {dest_ty} {coerced}, ptr %_{}.addr",
                            dest.0
                        ));
                    } else {
                        let name = format!("%_{}", dest.0);
                        self.emit_identity_copy(&name, &dest_ty, &coerced);
                    }
                } else if fname == "__kryos_enum_index_clone" && args.len() == 1 {
                    // Enum analog of the marker above. Left as a pure
                    // passthrough (unchanged from before this fix): LLVM's
                    // enum-typed array-element read is likewise an inherent
                    // value copy of the tag+payload aggregate, and no conf
                    // test currently exercises an enum-with-heap-payload
                    // variant through this path -- see the Cranelift-side
                    // `emit_enum_deep_copy` doc comment for the equivalent
                    // Cranelift-only rationale. Not touched by this fix
                    // (scoped to the reported struct double-free only).
                    let val = self.operand_to_llvm(&args[0], func);
                    let val_ty = self.operand_type(&args[0], func);
                    let coerced = self.coerce_value(&val, &val_ty, &dest_ty);
                    // A shareable enum's copy must OWN its payload: the
                    // aggregate copy shares every heap word, and the caller
                    // drops it (an env lookup's result in minilisp freed a
                    // closure body the env map still held, once enum params
                    // stopped leaking their entry owner). Mirror of the
                    // Cranelift deep copy, via the payload share.
                    let dest_enum = func.locals.iter().find(|l| l.id == dest).and_then(|l| match &l.ty {
                        MirType::Enum(n) => Some(n.clone()),
                        _ => None,
                    });
                    if let Some(en) = dest_enum {
                        if dest_ty.starts_with('{') && self.enum_shareable(&en) {
                            let buf = self.next_temp();
                            self.emit_line(&format!("  {buf} = alloca {dest_ty}"));
                            self.emit_line(&format!("  store {dest_ty} {coerced}, ptr {buf}"));
                            self.emit_enum_share_payload(&buf, &en);
                        }
                    }
                    if is_mutable {
                        self.emit_line(&format!(
                            "  store {dest_ty} {coerced}, ptr %_{}.addr",
                            dest.0
                        ));
                    } else {
                        let name = format!("%_{}", dest.0);
                        self.emit_identity_copy(&name, &dest_ty, &coerced);
                    }
                } else {
                    // If the callee uses aggregate (byval/sret) ABI, emit specialized call.
                    if let Some((ret_agg, param_aggs)) =
                        self.func_sig_aggs.get(fname.as_str()).cloned()
                    {
                        if ret_agg.is_some() || param_aggs.iter().any(|p| p.is_some()) {
                            self.emit_aggregate_call(
                                fname, args, dest, &dest_ty, is_mutable, ret_agg, param_aggs, func,
                            );
                            return Ok(());
                        }
                    }

                    // Look up the callee's parameter types for type-correct emission.
                    // Fall back to known runtime function signatures when not in the user-defined table.
                    let callee_param_types = self.func_param_types.get(fname.as_str()).cloned()
                        .or_else(|| runtime_param_types(fname.as_str()));

                    let mut arg_parts = Vec::new();
                    for (i, a) in args.iter().enumerate() {
                        let actual_ty = self.operand_type(a, func);
                        // Runtime symbols take their scalar params in i64
                        // slots. When the callee has no known signature the
                        // expected type falls back to the operand's OWN type,
                        // which emitted narrow-against-wide calls such as
                        //     call i64 @kryos_json_bool(i1 %b)
                        //     call ptr @kryos_string_char_at(ptr %s, i32 %i)
                        // against `(i64)` / `(ptr, i64)` declarations. A narrow
                        // argument leaves the upper bits of the argument
                        // register UNDEFINED while the callee reads the full
                        // width. That is how json_bool(false) produced a JSON
                        // `true` on --release: the callee's `val != 0` test read
                        // garbage. (The i32 cases happen to survive today only
                        // because 32-bit x86-64 ops zero the upper half -- an
                        // accident of the target, not a guarantee.)
                        //
                        // Promote the FALLBACK only. A narrow param declared on
                        // a real user function is in callee_param_types and
                        // stays exactly as declared.
                        let expected_ty = match callee_param_types
                            .as_ref()
                            .and_then(|pts| pts.get(i))
                            .cloned()
                        {
                            Some(t) => t,
                            None if matches!(
                                actual_ty.as_str(),
                                "i1" | "i8" | "i16" | "i32"
                            ) =>
                            {
                                "i64".to_string()
                            }
                            None => actual_ty.clone(),
                        };
                        let val = self.operand_to_llvm(a, func);
                        // kryos_array_set stores an OWNED element that the array
                        // later frees via __kryos_drop_<T> at teardown. When the
                        // element is an aggregate (struct/enum/tuple >8 bytes),
                        // heap-box it: coerce_value would spill the by-value
                        // aggregate to a STACK alloca and pass that stack pointer,
                        // so the array's drop kryos_free'd a non-heap pointer
                        // (garbage size-class -> allocator panic at teardown on
                        // `arr[i] = Struct{..}`). Mirrors emit_aggregate_array's
                        // per-element boxing and the Cranelift heap-pointer model.
                        // A global slot is a raw i64 too: a struct global
                        // (`let mut CUR: S = S {..}`) must be heap-boxed the
                        // same way, or the aggregate was squeezed into the
                        // slot and read back as garbage (AOT segfault at the
                        // first `CUR.name`). kryos_global_get's struct load is
                        // the matching half (see the STRUCT_SHARE_FN arm's
                        // neighbour, `global_get_struct`).
                        // Tuples, enums, Option and Result are inline `{ .. }`
                        // aggregates, not `%Struct` names: they need the same box
                        // (passed by value to the i64 slot they were read back as
                        // garbage / empty / a segfault on --release).
                        let global_boxed = fname == "kryos_global_set"
                            && i == 1
                            && (actual_ty.starts_with('%') || actual_ty.starts_with('{'));
                        let global_float = fname == "kryos_global_set"
                            && i == 1
                            && (actual_ty == "double" || actual_ty == "float");
                        let coerced = if global_float {
                            // G4 round 37: a float global's slot holds its bits.
                            let d = if actual_ty == "float" {
                                let f = self.next_temp();
                                self.emit_line(&format!("  {f} = fpext float {val} to double"));
                                f
                            } else {
                                val.clone()
                            };
                            let t = self.next_temp();
                            self.emit_line(&format!("  {t} = bitcast double {d} to i64"));
                            t
                        } else if ((fname == "kryos_array_set" && i == 2)
                            || global_boxed)
                            && (actual_ty.starts_with('{')
                                || actual_ty.starts_with('[')
                                || actual_ty.starts_with('%'))
                        {
                            let size_ptr = self.next_temp();
                            self.emit_line(&format!(
                                "  {size_ptr} = getelementptr {actual_ty}, ptr null, i32 1"
                            ));
                            let size_i64 = self.next_temp();
                            self.emit_line(&format!(
                                "  {size_i64} = ptrtoint ptr {size_ptr} to i64"
                            ));
                            let buf = self.next_temp();
                            self.emit_line(&format!(
                                "  {buf} = call ptr @kryos_calloc(i64 1, i64 {size_i64})"
                            ));
                            self.emit_line(&format!("  store {actual_ty} {val}, ptr {buf}"));
                            let t = self.next_temp();
                            self.emit_line(&format!("  {t} = ptrtoint ptr {buf} to i64"));
                            t
                        } else if matches!(
                            fname.as_str(),
                            "kryos_map_insert" | "kryos_map_insert_str"
                        ) && i == 2
                            && (actual_ty.starts_with('{') || actual_ty.starts_with('%'))
                        {
                            // Map VALUES are always boxed -- including a
                            // SINGLE-field struct, which the generic aggregate
                            // ->i64 coercion collapses BY VALUE (extractvalue
                            // 0). The JIT boxes every struct map value, and
                            // in-place mutation (`m[k].field = x`) writes
                            // through the handle map_get returns: a by-value
                            // slot made that inttoptr(raw field value) ->
                            // AOT segfault at ~0x1. Same kryos_arc_alloc_i64
                            // box the multi-field coercion already emits, so
                            // multi-field behavior is unchanged.
                            let size_ptr = self.next_temp();
                            self.emit_line(&format!(
                                "  {size_ptr} = getelementptr {actual_ty}, ptr null, i32 1"
                            ));
                            let size_i64 = self.next_temp();
                            self.emit_line(&format!(
                                "  {size_i64} = ptrtoint ptr {size_ptr} to i64"
                            ));
                            let heap_i64 = self.next_temp();
                            self.emit_line(&format!(
                                "  {heap_i64} = call i64 @kryos_arc_alloc_i64(i64 {size_i64})"
                            ));
                            let heap_ptr = self.next_temp();
                            self.emit_line(&format!(
                                "  {heap_ptr} = inttoptr i64 {heap_i64} to ptr"
                            ));
                            self.emit_line(&format!("  store {actual_ty} {val}, ptr {heap_ptr}"));
                            heap_i64
                        } else if func.attributes.actor_dispatch
                            && actual_ty == "i64"
                            && expected_ty.starts_with('{')
                        {
                            // 1.4.1 verifier round 36 (V36-9): a by-value enum
                            // message argument arrives as the mailbox box
                            // `ActorSend` allocated (see `emit_aggregate_call`'s
                            // twin arm). This path (a handler with no byval
                            // parameter) passed the box ADDRESS as the enum's
                            // tag, so `Color.Red` matched as `Blue` on --release.
                            // Load the value, then release the box: the value is
                            // copied out, the box holds nothing else.
                            let p = self.next_temp();
                            self.emit_line(&format!("  {p} = inttoptr i64 {val} to ptr"));
                            let v = self.next_temp();
                            self.emit_line(&format!("  {v} = load {expected_ty}, ptr {p}"));
                            self.emit_line(&format!("  call void @kryos_arc_release(ptr {p})"));
                            v
                        } else {
                            self.coerce_value(&val, &actual_ty, &expected_ty)
                        };
                        // A boxed struct global is passed as the box's i64 handle.
                        let expected_ty = if global_boxed || global_float {
                            "i64".to_string()
                        } else {
                            expected_ty
                        };
                        arg_parts.push(format!("{expected_ty} {coerced}"));
                    }
                    let arg_list = arg_parts.join(", ");

                    match fname.as_str() {
                        "exit" => {
                            self.emit_line(&format!("  call void @exit({arg_list})"));
                        }
                        // Inlined array write: redirect to the alwaysinline helper,
                        // reusing the already-coerced (ptr, i64, i64) arg_list (the
                        // value is the raw i64 slot -- floats already bitcast above).
                        "kryos_array_set" => {
                            self.emit_line(&format!(
                                "  call void @__kryos_array_set_inline({arg_list})"
                            ));
                        }
                        // Skip the builtin len fast-path when the user defines
                        // their own `fn len` (the self-host compiler does): fall
                        // through to the `_` arm's user_shadow handling so the
                        // user body wins, matching the Cranelift backend (a
                        // JIT/AOT divergence otherwise -- JIT ran the user len,
                        // AOT the builtin).
                        "len" if !self.func_param_types.contains_key("len") => {
                            let arg = if !args.is_empty() {
                                let val = self.operand_to_llvm(&args[0], func);
                                let val_ty = self.operand_type(&args[0], func);
                                self.coerce_value(&val, &val_ty, "i64")
                            } else {
                                "0".to_string()
                            };
                            if is_mutable {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = call i64 @kryos_builtin_len(i64 {arg})"
                                ));
                                self.emit_line(&format!(
                                    "  store i64 {tmp}, ptr %_{}.addr",
                                    dest.0
                                ));
                            } else {
                                self.emit_line(&format!(
                                    "  %_{} = call i64 @kryos_builtin_len(i64 {arg})",
                                    dest.0
                                ));
                            }
                        }
                        "to_string" => {
                            let val = if !args.is_empty() {
                                self.operand_to_llvm(&args[0], func)
                            } else {
                                "0".to_string()
                            };
                            let arg_ty = if !args.is_empty() {
                                self.operand_type(&args[0], func)
                            } else {
                                "i64".to_string()
                            };
                            // Choose the correct runtime function and coerce argument type.
                            let (runtime_fn, call_arg) = if arg_ty == "double" || arg_ty == "float"
                            {
                                // Float: use kryos_f64_to_string(double)
                                let coerced = if arg_ty == "float" {
                                    let tmp = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {tmp} = fpext float {val} to double"
                                    ));
                                    tmp
                                } else {
                                    val
                                };
                                ("kryos_f64_to_string", format!("double {coerced}"))
                            } else if arg_ty == "i1" {
                                // Bool: use kryos_bool_to_string, but need to zext to i64 first.
                                let ext = self.next_temp();
                                self.emit_line(&format!("  {ext} = zext i1 {val} to i64"));
                                ("kryos_bool_to_string", format!("i64 {ext}"))
                            } else if arg_ty == "ptr" {
                                // Already a string handle. `to_string<T=str>`
                                // is the identity - clone the string so the
                                // caller can own + drop the result without
                                // touching the original. (kryos_string_clone
                                // makes a fresh KryosString with its own
                                // refcount.) Short-circuit out of the shared
                                // post-match logic - that path emits with
                                // i64 return type, but kryos_string_clone
                                // returns ptr.
                                let cloned = self.next_temp();
                                self.emit_line(&format!(
                                    "  {cloned} = call ptr @kryos_string_clone(ptr {val})"
                                ));
                                if is_mutable {
                                    if dest_ty == "ptr" {
                                        self.emit_line(&format!(
                                            "  store ptr {cloned}, ptr %_{}.addr",
                                            dest.0
                                        ));
                                    } else {
                                        let as_i64 = self.next_temp();
                                        self.emit_line(&format!(
                                            "  {as_i64} = ptrtoint ptr {cloned} to i64"
                                        ));
                                        self.emit_line(&format!(
                                            "  store i64 {as_i64}, ptr %_{}.addr",
                                            dest.0
                                        ));
                                    }
                                } else if dest_ty == "ptr" {
                                    self.emit_line(&format!(
                                        "  %_{} = getelementptr i8, ptr {cloned}, i64 0",
                                        dest.0
                                    ));
                                } else {
                                    self.emit_line(&format!(
                                        "  %_{} = ptrtoint ptr {cloned} to i64",
                                        dest.0
                                    ));
                                }
                                return Ok(());
                            } else {
                                // Integer types: coerce to i64 if needed.
                                // Unsigned ints ZERO-extend - the coerce_value
                                // sext arm would print u8 200 as -56. (iN type
                                // strings carry no signedness, so it must come
                                // from the MIR local type.) A 64-bit unsigned
                                // value additionally uses the UNSIGNED
                                // formatter so u64::MAX prints
                                // 18446744073709551615, not -1.
                                let is_unsigned = Self::operand_is_unsigned(&args[0], func);
                                let coerced = if is_unsigned
                                    && matches!(arg_ty.as_str(), "i8" | "i16" | "i32")
                                {
                                    let tmp = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {tmp} = zext {arg_ty} {val} to i64"
                                    ));
                                    self.track_type(&tmp, "i64");
                                    tmp
                                } else {
                                    self.coerce_value(&val, &arg_ty, "i64")
                                };
                                let fmt_fn = if is_unsigned {
                                    "kryos_u64_to_string"
                                } else {
                                    "kryos_builtin_to_string"
                                };
                                (fmt_fn, format!("i64 {coerced}"))
                            };
                            // The runtime returns i64 (a handle). If dest expects ptr, convert.
                            if dest_ty == "ptr" {
                                let handle = self.next_temp();
                                self.emit_line(&format!(
                                    "  {handle} = call i64 @{runtime_fn}({call_arg})"
                                ));
                                let as_ptr = self.next_temp();
                                self.emit_line(&format!(
                                    "  {as_ptr} = inttoptr i64 {handle} to ptr"
                                ));
                                if is_mutable {
                                    self.emit_line(&format!(
                                        "  store ptr {as_ptr}, ptr %_{}.addr",
                                        dest.0
                                    ));
                                } else {
                                    self.emit_line(&format!(
                                        "  %_{} = getelementptr i8, ptr {as_ptr}, i64 0",
                                        dest.0
                                    ));
                                }
                            } else if is_mutable {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = call i64 @{runtime_fn}({call_arg})"
                                ));
                                self.emit_line(&format!(
                                    "  store i64 {tmp}, ptr %_{}.addr",
                                    dest.0
                                ));
                            } else {
                                self.emit_line(&format!(
                                    "  %_{} = call i64 @{runtime_fn}({call_arg})",
                                    dest.0
                                ));
                            }
                        }
                        "chan" => {
                            if is_mutable {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = call i64 @kryos_chan_new_i64()"
                                ));
                                self.emit_line(&format!(
                                    "  store i64 {tmp}, ptr %_{}.addr",
                                    dest.0
                                ));
                            } else {
                                self.emit_line(&format!(
                                    "  %_{} = call i64 @kryos_chan_new_i64()",
                                    dest.0
                                ));
                            }
                        }
                        "kryos_sleep"
                        | "kryos_spawn_wait_all"
                        | "kryos_chan_close_i64"
                        | "kryos_chan_drop_i64" => {
                            self.emit_line(&format!("  call void @{fname}({arg_list})"));
                        }
                        "send" => {
                            let ch = if !args.is_empty() {
                                self.operand_to_llvm(&args[0], func)
                            } else {
                                "0".into()
                            };
                            let val = if args.len() > 1 {
                                self.operand_to_llvm(&args[1], func)
                            } else {
                                "0".into()
                            };
                            self.emit_line(&format!(
                                "  call i64 @kryos_chan_send_i64(i64 {ch}, i64 {val})"
                            ));
                        }
                        "recv" => {
                            let ch = if !args.is_empty() {
                                self.operand_to_llvm(&args[0], func)
                            } else {
                                "0".into()
                            };
                            if is_mutable {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = call i64 @kryos_chan_recv_i64(i64 {ch})"
                                ));
                                self.emit_line(&format!(
                                    "  store i64 {tmp}, ptr %_{}.addr",
                                    dest.0
                                ));
                            } else {
                                self.emit_line(&format!(
                                    "  %_{} = call i64 @kryos_chan_recv_i64(i64 {ch})",
                                    dest.0
                                ));
                            }
                        }
                        "chan_try_recv" => {
                            let ch = if !args.is_empty() {
                                self.operand_to_llvm(&args[0], func)
                            } else {
                                "0".into()
                            };
                            if is_mutable {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = call i64 @kryos_chan_try_recv_status_i64(i64 {ch})"
                                ));
                                self.emit_line(&format!(
                                    "  store i64 {tmp}, ptr %_{}.addr",
                                    dest.0
                                ));
                            } else {
                                self.emit_line(&format!(
                                    "  %_{} = call i64 @kryos_chan_try_recv_status_i64(i64 {ch})",
                                    dest.0
                                ));
                            }
                        }
                        "chan_last_recv" => {
                            if is_mutable {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = call i64 @kryos_chan_last_recv_i64()"
                                ));
                                self.emit_line(&format!(
                                    "  store i64 {tmp}, ptr %_{}.addr",
                                    dest.0
                                ));
                            } else {
                                self.emit_line(&format!(
                                    "  %_{} = call i64 @kryos_chan_last_recv_i64()",
                                    dest.0
                                ));
                            }
                        }
                        "pop" => {
                            // pop(arr: [T]) -> T
                            // Runtime: kryos_builtin_pop(arr: i64) -> i64
                            let arr_val = if !args.is_empty() {
                                let v = self.operand_to_llvm(&args[0], func);
                                let ty = self.operand_type(&args[0], func);
                                self.coerce_value(&v, &ty, "i64")
                            } else {
                                "0".to_string()
                            };
                            let dest_ty = self.local_type(dest);
                            if dest_ty == "void" {
                                // Discarded result (`pop(a)` in statement
                                // position): the mutation of the array is the
                                // wanted side effect; emit the call and drop the
                                // returned element. Binding it would emit an
                                // invalid `%_N = add void ..` (AOT build fail;
                                // JIT tolerates the void temp). `let _ = pop(a)`
                                // was the workaround.
                                let raw = self.next_temp();
                                self.emit_line(&format!(
                                    "  {raw} = call i64 @kryos_builtin_pop(i64 {arr_val})"
                                ));
                            } else if dest_ty.starts_with('{')
                                || dest_ty.starts_with('%')
                                || dest_ty.starts_with('[')
                            {
                                // Aggregate element: the array slot holds a boxed
                                // pointer (push boxes aggregates); unbox via
                                // inttoptr + load, mirroring the index path.
                                let raw = self.next_temp();
                                self.emit_line(&format!(
                                    "  {raw} = call i64 @kryos_builtin_pop(i64 {arr_val})"
                                ));
                                let p = self.next_temp();
                                self.emit_line(&format!("  {p} = inttoptr i64 {raw} to ptr"));
                                if is_mutable {
                                    let v = self.next_temp();
                                    self.emit_line(&format!("  {v} = load {dest_ty}, ptr {p}"));
                                    self.emit_line(&format!(
                                        "  store {dest_ty} {v}, ptr %_{}.addr",
                                        dest.0
                                    ));
                                } else {
                                    self.emit_line(&format!(
                                        "  %_{} = load {dest_ty}, ptr {p}",
                                        dest.0
                                    ));
                                }
                                // The popped element's counted box (a releasable
                                // tuple, see kryos_mir::ir::tuple_array_elem_releasable)
                                // was the array's share. The destination now holds
                                // the tuple BY VALUE and owns its own reference to
                                // each heap leaf, so: retain every leaf, then release
                                // the array's share the way the array's own element
                                // drop does (the last owner drops the leaves and frees
                                // the box). Sole owner: net zero on the leaves and the
                                // box is freed (it leaked ~30 bytes per pop). Shared
                                // box (a dup'd array still holds it): the other owner
                                // keeps its leaves, the destination keeps its own.
                                let dest_mir = func
                                    .locals
                                    .iter()
                                    .find(|l| l.id == dest)
                                    .map(|l| l.ty.clone());
                                if let Some(tt @ MirType::Tuple(_)) = dest_mir.clone() {
                                    if kryos_mir::ir::tuple_array_elem_releasable(&tt) {
                                        let MirType::Tuple(tes) = &tt else { unreachable!() };
                                        let tes = tes.clone();
                                        self.emit_tuple_share(&p, &dest_ty, &tes);
                                        let uid = self.temp_counter;
                                        self.temp_counter += 1;
                                        let sh = self.next_temp();
                                        self.emit_line(&format!(
                                            "  {sh} = call i64 @kryos_struct_release_shared(ptr {p})"
                                        ));
                                        let last = self.next_temp();
                                        self.emit_line(&format!("  {last} = icmp eq i64 {sh}, 0"));
                                        let tdrop = format!("pop_tdrop_{uid}");
                                        let tjoin = format!("pop_tjoin_{uid}");
                                        self.emit_line(&format!(
                                            "  br i1 {last}, label %{tdrop}, label %{tjoin}"
                                        ));
                                        self.emit_line(&format!("{tdrop}:"));
                                        self.emit_tuple_drop(&p, &dest_ty, &tes, func);
                                        self.emit_line(&format!("  call void @kryos_free(ptr {p})"));
                                        self.emit_line(&format!("  br label %{tjoin}"));
                                        self.emit_line(&format!("{tjoin}:"));
                                    }
                                } else if let Some(MirType::Struct(sn)) = &dest_mir {
                                    // A struct element is a counted box too (an
                                    // array dup retains it, kind 4). The pop moved
                                    // the array's share of it out: the destination
                                    // holds the struct BY VALUE, so give it its own
                                    // reference to every heap leaf, then release
                                    // the array's share through the type's drop
                                    // helper (shared box: just the count; last
                                    // owner: drop the fields, free the box). Without
                                    // it every popped box leaked (A11), and a shared
                                    // box's fields were freed under the other array.
                                    if self.struct_defs.contains_key(sn)
                                        && !self.copy_structs.contains(sn)
                                    {
                                        let sn = sn.clone();
                                        self.emit_struct_share(&p, &sn);
                                        self.emit_line(&format!(
                                            "  call void @__kryos_drop_{sn}(ptr {p})"
                                        ));
                                    }
                                }
                                // A shareable ENUM element is the same counted box
                                // (the enum drop helper bails on a shared box via
                                // kryos_struct_release_shared, then drops the active
                                // variant's payload and frees the box). The pop moved
                                // the array's share out: the destination holds the
                                // enum by value, so it takes its own reference on
                                // every heap payload word, then the array's share of
                                // the box is released through the helper. Without it
                                // the box was orphaned (leak) and, once the discarded
                                // result became an owned temp, its drop freed a
                                // payload a dup'd array still held (use-after-free).
                                if let Some(MirType::Enum(en) | MirType::Struct(en)) = &dest_mir {
                                    if self.enum_defs.contains_key(en) && self.enum_shareable(en) {
                                        let en = en.clone();
                                        self.emit_enum_share_payload(&p, &en);
                                        self.emit_line(&format!(
                                            "  call void @__kryos_drop_{en}(ptr {p})"
                                        ));
                                    }
                                }
                            } else if dest_ty == "double" || dest_ty == "ptr" {
                                // Scalar non-i64 element: the slot carries raw
                                // bits; reinterpret (bitcast / inttoptr).
                                let raw = self.next_temp();
                                self.emit_line(&format!(
                                    "  {raw} = call i64 @kryos_builtin_pop(i64 {arr_val})"
                                ));
                                let conv = if dest_ty == "double" {
                                    format!("bitcast i64 {raw} to double")
                                } else {
                                    format!("inttoptr i64 {raw} to ptr")
                                };
                                if is_mutable {
                                    let v = self.next_temp();
                                    self.emit_line(&format!("  {v} = {conv}"));
                                    self.emit_line(&format!(
                                        "  store {dest_ty} {v}, ptr %_{}.addr",
                                        dest.0
                                    ));
                                } else {
                                    self.emit_line(&format!("  %_{} = {conv}", dest.0));
                                }
                            } else if is_mutable {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = call i64 @kryos_builtin_pop(i64 {arr_val})"
                                ));
                                // Narrow scalar element (i1/i8/i16/i32): the slot
                                // carries raw i64 bits; coerce to the destination
                                // width before storing, mirroring the RValue::Index
                                // read path. Without this, `store i64 %tmp, ptr
                                // %_N.addr` writes 8 bytes into an `alloca i1`/i8/
                                // i16/i32 (1/1/2/4-byte) slot -- a stack buffer
                                // overflow that corrupts adjacent locals on AOT
                                // (Cranelift has no equivalent narrow alloca, so
                                // this only miscompiles/crashes on LLVM).
                                let coerced = self.coerce_value(&tmp, "i64", &dest_ty);
                                self.emit_line(&format!(
                                    "  store {dest_ty} {coerced}, ptr %_{}.addr",
                                    dest.0
                                ));
                            } else {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = call i64 @kryos_builtin_pop(i64 {arr_val})"
                                ));
                                let coerced = self.coerce_value(&tmp, "i64", &dest_ty);
                                self.emit_line(&format!(
                                    "  %_{} = add {dest_ty} {coerced}, 0",
                                    dest.0
                                ));
                            }
                        }
                        "push" => {
                            // push(arr: [T], val: T) -> void
                            // Runtime: kryos_array_push(arr: ptr, val: i64) -> void
                            // arg0 stays ptr, arg1 (value, possibly ptr) -> i64 via ptrtoint.
                            let arr_val = if !args.is_empty() {
                                let v = self.operand_to_llvm(&args[0], func);
                                let ty = self.operand_type(&args[0], func);
                                self.coerce_value(&v, &ty, "ptr")
                            } else {
                                "null".to_string()
                            };
                            let elem_val = if args.len() >= 2 {
                                let v = self.operand_to_llvm(&args[1], func);
                                // Prefer the SSA value's actual type if we tracked
                                // it (operand_type only knows the MIR-declared type;
                                // an extractvalue from a named struct can yield a
                                // ptr at the SSA layer even when MIR says i64,
                                // causing "'ptr' but expected 'i64'" at the call).
                                let actual = self
                                    .actual_type(&v)
                                    .unwrap_or_else(|| self.operand_type(&args[1], func));
                                if actual == "ptr" {
                                    let tmp = self.next_temp();
                                    self.emit_line(&format!("  {tmp} = ptrtoint ptr {v} to i64"));
                                    tmp
                                } else if actual.starts_with('{')
                                    || actual.starts_with('%')
                                    || actual.starts_with('[')
                                {
                                    // FIX: clone heap (str/array/map) fields of a @copy
                                    // struct element before boxing it into the array so the
                                    // array owns its own references. Without this a later
                                    // scope-exit free of the source local's strings dangles
                                    // the pushed struct's fields (e.g. a ToolResult.content
                                    // pushed in a loop -> empty `"content":` on the wire).
                                    let v = if actual.starts_with('%') {
                                        if let Operand::Local(eid) = &args[1] {
                                            self.maybe_deep_copy_struct_fields(&v, *eid, func, &actual)
                                        } else {
                                            v
                                        }
                                    } else {
                                        v
                                    };
                                    // Aggregate element (enum/tuple/struct): box on the
                                    // heap and push the pointer as i64, mirroring the
                                    // array-literal element path. The matching `a[i]`
                                    // index unboxes (inttoptr + load aggregate). Without
                                    // this, push emitted `kryos_array_push(ptr, i64
                                    // <aggregate>)` -- a type mismatch (e.g. pushing a
                                    // JsonValue {i64,i64,i64} into a [JsonValue]).
                                    let size_ptr = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {size_ptr} = getelementptr {actual}, ptr null, i32 1"
                                    ));
                                    let size_i64 = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {size_i64} = ptrtoint ptr {size_ptr} to i64"
                                    ));
                                    let buf = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {buf} = call ptr @kryos_calloc(i64 1, i64 {size_i64})"
                                    ));
                                    self.emit_line(&format!("  store {actual} {v}, ptr {buf}"));
                                    // FIX: give the freshly-boxed Enum its own
                                    // independent reference to any heap-typed
                                    // (str/array) payload FIELD before the
                                    // array stores a pointer to this box.
                                    // The `store` above is a raw bit-copy of
                                    // the whole aggregate (tag + payload
                                    // slots) -- if the active variant's
                                    // payload holds a pointer read out of a
                                    // shared/unretained source (e.g. a
                                    // `Value` returned by `eval()`, which
                                    // just forwards whatever `env_lookup`
                                    // read out of the env-frame map with no
                                    // retain, per CLAUDE.md gotcha #23's
                                    // "shared handle" container-read policy),
                                    // this fresh box now ALIASES that same
                                    // payload with no compensating reference.
                                    // A later independent drop of the source
                                    // (the env frame) and of this array
                                    // element then double-frees it (LEDGER
                                    // item 44, AOT residual). Mirrors
                                    // RValue::EnumVariant construction's own
                                    // field-dup fix (5c611fa) -- this push
                                    // site is a SECOND place a raw enum
                                    // aggregate turns into a heap box, with
                                    // the identical gap. Unlike construction,
                                    // the active variant is not statically
                                    // known here (`v` can hold ANY variant of
                                    // the enum at runtime), so the dup runs
                                    // AFTER boxing, via a generated
                                    // per-enum-type helper
                                    // (__kryos_dup_fields_<Name>,
                                    // emit_enum_dup_field_helpers) that
                                    // switches on the box's own tag the same
                                    // way __kryos_drop_<Name> already does.
                                    // DOUBLE-DUP HAZARD: RValue::EnumVariant
                                    // construction (5c611fa) ALREADY gives a
                                    // freshly-built variant its own
                                    // independent field references. A local
                                    // whose ONLY defining assignment(s) in
                                    // this function are direct
                                    // RValue::EnumVariant constructions can
                                    // never be an alias of anything else (a
                                    // stack SSA aggregate cannot be
                                    // independently referenced before it is
                                    // ever boxed), so dup'ing it AGAIN here
                                    // would orphan construction's own dup'd
                                    // buffer -- a leak, not a crash, but a
                                    // real one (measured: a tight
                                    // construct-then-push loop leaked ~150
                                    // bytes/iteration -- 15MB at 50k iters
                                    // vs 94MB at 500k -- before this guard).
                                    // Skip the dup ONLY when every assignment
                                    // to this exact local is a fresh
                                    // construction; any other source
                                    // (function-call return, container
                                    // read/index, reassignment from another
                                    // local, ...) falls through to the dup
                                    // above, which is the safe default (a
                                    // redundant dup leaks; a missing one
                                    // double-frees).
                                    if let Operand::Local(eid) = &args[1] {
                                        if let Some(MirType::Enum(ename)) = func
                                            .locals
                                            .iter()
                                            .find(|l| l.id == *eid)
                                            .map(|l| l.ty.clone())
                                        {
                                            // A shareable enum is an OWNED value: MIR emits
                                            // `kryos_struct_share` (+1 on every heap leaf)
                                            // before this push, and that reference is the
                                            // box's. Cloning the fields here as well gave the
                                            // box a second one and leaked the share's, for
                                            // every non-fresh source (call result, nested
                                            // enum, reassigned local). Only a non-shareable
                                            // enum still relies on the clone.
                                            if self.enum_defs.contains_key(&ename)
                                                && !self.enum_shareable(&ename)
                                                && !self.local_is_always_fresh_enum_construction(*eid, func)
                                            {
                                                self.emit_line(&format!(
                                                    "  call void @__kryos_dup_fields_{ename}(ptr {buf})"
                                                ));
                                            }
                                        }
                                    }
                                    let t = self.next_temp();
                                    self.emit_line(&format!("  {t} = ptrtoint ptr {buf} to i64"));
                                    t
                                } else {
                                    self.coerce_value(&v, &actual, "i64")
                                }
                            } else {
                                "0".to_string()
                            };
                            self.emit_line(&format!(
                                "  call void @kryos_array_push(ptr {arr_val}, i64 {elem_val})"
                            ));
                            // MIR binds push's result to the dest local (e.g.
                            // `_3 = call push(_2, _1)`) but the runtime
                            // `kryos_array_push` returns void - it mutates the
                            // array in-place. Alias dest to the same array so
                            // downstream uses of `_3` (struct rebuilds, drop
                            // tracking) see the right SSA value. Closes
                            // test_process Command__arg undef-`%_3`.
                            if is_mutable {
                                if dest_ty == "ptr" {
                                    self.emit_line(&format!(
                                        "  store ptr {arr_val}, ptr %_{}.addr",
                                        dest.0
                                    ));
                                } else if dest_ty == "i64" {
                                    let as_i64 = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {as_i64} = ptrtoint ptr {arr_val} to i64"
                                    ));
                                    self.emit_line(&format!(
                                        "  store i64 {as_i64}, ptr %_{}.addr",
                                        dest.0
                                    ));
                                }
                            } else if dest_ty == "ptr" {
                                self.emit_line(&format!(
                                    "  %_{} = getelementptr i8, ptr {arr_val}, i64 0",
                                    dest.0
                                ));
                            } else if dest_ty == "i64" {
                                self.emit_line(&format!(
                                    "  %_{} = ptrtoint ptr {arr_val} to i64",
                                    dest.0
                                ));
                            }
                        }
                        // LEDGER item 2c: a user-defined (or stdlib-imported,
                        // e.g. `use std::test::{assert}`) function named
                        // `assert`/`assert_eq`/`panic` must shadow the
                        // hardcoded intrinsic, matching every other builtin's
                        // shadow rule (`len`/`abs`/`contains`/...) -- these
                        // three arms were dispatching UNCONDITIONALLY,
                        // straight past the generic user-shadow check the
                        // `_` arm below already does for everything else, so
                        // `std::test::assert` (a real 2-arg fn meant to
                        // `throw`, catchable) was PERMANENTLY UNREACHABLE:
                        // every call silently ran `kryos_builtin_assert`
                        // (process::abort(), never returns) instead.
                        "assert_eq" if args.len() == 2 && !self.func_param_types.contains_key("assert_eq") => {
                            // assert_eq(left, right) -> void
                            // Runtime: kryos_builtin_assert_eq(i64 left_handle, i64 right_handle)
                            // Mirrors the Cranelift path: stringify both args using the
                            // type-appropriate runtime helper (i64/f64/bool/str), then call
                            // the runtime which prints both values on failure.
                            let mut handles = Vec::with_capacity(2);
                            for arg in args.iter() {
                                let v = self.operand_to_llvm(arg, func);
                                let ty = self.operand_type(arg, func);
                                let handle = if ty == "double" || ty == "float" {
                                    let coerced = if ty == "float" {
                                        let t = self.next_temp();
                                        self.emit_line(&format!(
                                            "  {t} = fpext float {v} to double"
                                        ));
                                        t
                                    } else {
                                        v.clone()
                                    };
                                    let h = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {h} = call i64 @kryos_f64_to_string(double {coerced})"
                                    ));
                                    h
                                } else if ty == "i1" {
                                    let ext = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {ext} = zext i1 {v} to i64"
                                    ));
                                    let h = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {h} = call i64 @kryos_bool_to_string(i64 {ext})"
                                    ));
                                    h
                                } else if ty == "ptr" {
                                    // KryosString* - already a packed string handle. Convert
                                    // ptr -> i64 for the runtime's i64-handle ABI.
                                    let t = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {t} = ptrtoint ptr {v} to i64"
                                    ));
                                    t
                                } else {
                                    let coerced = self.coerce_value(&v, &ty, "i64");
                                    let h = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {h} = call i64 @kryos_i64_to_string(i64 {coerced})"
                                    ));
                                    h
                                };
                                handles.push(handle);
                            }
                            self.emit_line(&format!(
                                "  call i64 @kryos_builtin_assert_eq(i64 {}, i64 {})",
                                handles[0], handles[1]
                            ));
                            // Free the strings this call allocated (a non-str
                            // argument's text); they leaked one or two per assert.
                            for (arg, h) in args.iter().zip(handles.iter()) {
                                if self.operand_type(arg, func) != "ptr" {
                                    let p = self.next_temp();
                                    self.emit_line(&format!("  {p} = inttoptr i64 {h} to ptr"));
                                    self.emit_line(&format!("  call void @kryos_string_free(ptr {p})"));
                                }
                            }
                        }
                        "assert" if !self.func_param_types.contains_key("assert") => {
                            // assert(condition: bool, message: str) -> void
                            // Runtime: kryos_builtin_assert(i64, i64) -> i64
                            // Coerce condition (i1) -> i64 via zext, message (ptr) -> i64 via ptrtoint.
                            let cond_val = if !args.is_empty() {
                                let v = self.operand_to_llvm(&args[0], func);
                                let ty = self.operand_type(&args[0], func);
                                if ty == "i1" {
                                    let tmp = self.next_temp();
                                    self.emit_line(&format!("  {tmp} = zext i1 {v} to i64"));
                                    tmp
                                } else {
                                    self.coerce_value(&v, &ty, "i64")
                                }
                            } else {
                                "1".to_string()
                            };
                            let msg_val = if args.len() >= 2 {
                                let v = self.operand_to_llvm(&args[1], func);
                                let ty = self.operand_type(&args[1], func);
                                if ty == "ptr" {
                                    let tmp = self.next_temp();
                                    self.emit_line(&format!("  {tmp} = ptrtoint ptr {v} to i64"));
                                    tmp
                                } else {
                                    self.coerce_value(&v, &ty, "i64")
                                }
                            } else {
                                "0".to_string()
                            };
                            // Discard the return value - assert is void in Kryos.
                            self.emit_line(&format!(
                                "  call i64 @kryos_builtin_assert(i64 {cond_val}, i64 {msg_val})"
                            ));
                        }
                        "panic" if !self.func_param_types.contains_key("panic") => {
                            // panic(msg: str) -> void
                            // Runtime: kryos_builtin_panic(i64) -> i64 (never returns)
                            let msg_val = if !args.is_empty() {
                                let v = self.operand_to_llvm(&args[0], func);
                                let ty = self.operand_type(&args[0], func);
                                if ty == "ptr" {
                                    let tmp = self.next_temp();
                                    self.emit_line(&format!("  {tmp} = ptrtoint ptr {v} to i64"));
                                    tmp
                                } else {
                                    self.coerce_value(&v, &ty, "i64")
                                }
                            } else {
                                "0".to_string()
                            };
                            self.emit_line(&format!(
                                "  call i64 @kryos_builtin_panic(i64 {msg_val})"
                            ));
                        }
                        "abs" if args.len() == 1 && !self.func_param_types.contains_key("abs") => {
                            // Polymorphic abs: dispatch to llvm.fabs.f64 for floats,
                            // branchless integer abs for ints. Mirrors Cranelift behavior.
                            // Skipped when the user has defined their own `abs`.
                            let arg_ty = self.operand_type(&args[0], func);
                            let arg_val = self.operand_to_llvm(&args[0], func);
                            let is_f = self.operand_is_float(&args[0], func) || arg_ty == "double";
                            if is_f {
                                let v = self.coerce_value(&arg_val, &arg_ty, "double");
                                if is_mutable {
                                    let tmp = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {tmp} = call double @llvm.fabs.f64(double {v})"
                                    ));
                                    self.emit_line(&format!("  store double {tmp}, ptr %_{}.addr", dest.0));
                                } else {
                                    self.emit_line(&format!(
                                        "  %_{} = call double @llvm.fabs.f64(double {v})",
                                        dest.0
                                    ));
                                }
                            } else {
                                let v = self.coerce_value(&arg_val, &arg_ty, "i64");
                                // v1.4 decision 2: abs(i64::MIN) has no i64 magnitude: trap. An
                                // unsigned value is its own magnitude (no sign bit to read).
                                let unsigned_arg = Self::operand_is_unsigned(&args[0], func);
                                // An unsigned narrow value widens with zero extension (u8 200 is 200).
                                let v = if unsigned_arg && matches!(arg_ty.as_str(), "i8" | "i16" | "i32") {
                                    let z = self.next_temp();
                                    self.emit_line(&format!("  {z} = zext {arg_ty} {arg_val} to i64"));
                                    z
                                } else {
                                    v
                                };
                                // The minimum of the argument's own width (i8 -128 widened to
                                // i64 is no i64 minimum; it trapped on JIT/CL only).
                                let bits: u32 = match arg_ty.as_str() {
                                    "i8" => 8,
                                    "i16" => 16,
                                    "i32" => 32,
                                    _ => 64,
                                };
                                let min = if bits == 64 { i64::MIN } else { -(1i64 << (bits - 1)) };
                                let ismin = self.next_temp();
                                if unsigned_arg {
                                    self.emit_line(&format!("  {ismin} = icmp eq i64 0, 1"));
                                } else {
                                    self.emit_line(&format!("  {ismin} = icmp eq i64 {v}, {min}"));
                                }
                                let n = self.temp_counter;
                                self.temp_counter += 1;
                                self.emit_line(&format!("  br i1 {ismin}, label %ovf_{n}, label %ovfok_{n}"));
                                self.emit_line(&format!("ovf_{n}:"));
                                self.emit_line(&format!("  call void @kryos_overflow_panic(i64 6, i64 {bits}, i64 0)"));
                                self.emit_line("  unreachable");
                                self.emit_line(&format!("ovfok_{n}:"));
                                // Branchless: (v ^ (v >> 63)) - (v >> 63)
                                let sm = self.next_temp();
                                if unsigned_arg {
                                    // sign mask 0: the result below is `v` itself
                                    self.emit_line(&format!("  {sm} = add i64 0, 0"));
                                } else {
                                    self.emit_line(&format!("  {sm} = ashr i64 {v}, 63"));
                                }
                                let xr = self.next_temp();
                                self.emit_line(&format!("  {xr} = xor i64 {v}, {sm}"));
                                // A narrow destination (`let x: u8 = abs(-5)`) takes the i64 result
                                // truncated to ITS width (a fresh `%_N` of the wrong type failed
                                // clang's type check), as `min` / `max` do.
                                let tmp = self.next_temp();
                                self.emit_line(&format!("  {tmp} = sub i64 {xr}, {sm}"));
                                let (picked, pty) = if matches!(dest_ty.as_str(), "i8" | "i16" | "i32") {
                                    let t2 = self.next_temp();
                                    self.emit_line(&format!("  {t2} = trunc i64 {tmp} to {dest_ty}"));
                                    (t2, dest_ty.clone())
                                } else {
                                    (tmp, "i64".to_string())
                                };
                                if is_mutable {
                                    self.emit_line(&format!("  store {pty} {picked}, ptr %_{}.addr", dest.0));
                                } else {
                                    self.emit_line(&format!("  %_{} = add {pty} {picked}, 0", dest.0));
                                }
                            }
                        }
                        "abs_f" if args.len() == 1 && !self.func_param_types.contains_key("abs_f") => {
                            // Float-specific abs builtin. Without this arm the call
                            // emitted a bare `@abs_f` (undefined). Mirrors the float
                            // branch of polymorphic `abs` (llvm.fabs.f64).
                            let arg_ty = self.operand_type(&args[0], func);
                            let arg_val = self.operand_to_llvm(&args[0], func);
                            let v = self.coerce_value(&arg_val, &arg_ty, "double");
                            if is_mutable {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = call double @llvm.fabs.f64(double {v})"
                                ));
                                self.emit_line(&format!(
                                    "  store double {tmp}, ptr %_{}.addr",
                                    dest.0
                                ));
                            } else {
                                self.emit_line(&format!(
                                    "  %_{} = call double @llvm.fabs.f64(double {v})",
                                    dest.0
                                ));
                            }
                        }
                        "min_f" | "max_f"
                            if args.len() == 2
                                && !self.func_param_types.contains_key(fname.as_str()) =>
                        {
                            // Float-specific min/max builtins (mirror the float branch
                            // of polymorphic min/max). Were emitting bare `@min_f`/
                            // `@max_f` (undefined).
                            let a_ty = self.operand_type(&args[0], func);
                            let a_val = self.operand_to_llvm(&args[0], func);
                            let b_ty = self.operand_type(&args[1], func);
                            let b_val = self.operand_to_llvm(&args[1], func);
                            let a = self.coerce_value(&a_val, &a_ty, "double");
                            let b = self.coerce_value(&b_val, &b_ty, "double");
                            let intrin = if fname.as_str() == "min_f" {
                                "llvm.minnum.f64"
                            } else {
                                "llvm.maxnum.f64"
                            };
                            if is_mutable {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = call double @{intrin}(double {a}, double {b})"
                                ));
                                self.emit_line(&format!(
                                    "  store double {tmp}, ptr %_{}.addr",
                                    dest.0
                                ));
                            } else {
                                self.emit_line(&format!(
                                    "  %_{} = call double @{intrin}(double {a}, double {b})",
                                    dest.0
                                ));
                            }
                        }
                        "sqrt"
                            if args.len() == 1
                                && !self.func_param_types.contains_key("sqrt") =>
                        {
                            // sqrt builtin -> the LLVM intrinsic, which lowers to a
                            // single hardware sqrt (vsqrtsd) instead of a libm call.
                            // Identical IEEE-754 semantics to libm sqrt (NOT
                            // fast-math), so it matches what rustc -O / clang -O2
                            // emit and keeps the benchmark comparison fair.
                            let a_ty = self.operand_type(&args[0], func);
                            let a_val = self.operand_to_llvm(&args[0], func);
                            let a = self.coerce_value(&a_val, &a_ty, "double");
                            if is_mutable {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = call double @llvm.sqrt.f64(double {a})"
                                ));
                                self.emit_line(&format!(
                                    "  store double {tmp}, ptr %_{}.addr",
                                    dest.0
                                ));
                            } else {
                                self.emit_line(&format!(
                                    "  %_{} = call double @llvm.sqrt.f64(double {a})",
                                    dest.0
                                ));
                            }
                        }
                        "pow" if args.len() == 2 && !self.func_param_types.contains_key("pow") => {
                            // Float power builtin -> @kryos_fpow (declared; same
                            // runtime the `**` operator uses). Was emitting a bare
                            // `@pow` (undefined; no libm pow declared). Args are
                            // coerced to double (pow is registered F64).
                            let a_ty = self.operand_type(&args[0], func);
                            let a_val = self.operand_to_llvm(&args[0], func);
                            let b_ty = self.operand_type(&args[1], func);
                            let b_val = self.operand_to_llvm(&args[1], func);
                            let a = self.coerce_value(&a_val, &a_ty, "double");
                            let b = self.coerce_value(&b_val, &b_ty, "double");
                            if is_mutable {
                                let tmp = self.next_temp();
                                self.emit_line(&format!(
                                    "  {tmp} = call double @kryos_fpow(double {a}, double {b})"
                                ));
                                self.emit_line(&format!(
                                    "  store double {tmp}, ptr %_{}.addr",
                                    dest.0
                                ));
                            } else {
                                self.emit_line(&format!(
                                    "  %_{} = call double @kryos_fpow(double {a}, double {b})",
                                    dest.0
                                ));
                            }
                        }
                        "min" | "max" if args.len() == 2 && !self.func_param_types.contains_key(fname.as_str()) => {
                            // Polymorphic min/max: dispatch by operand type.
                            // Skipped when the user has defined their own min/max.
                            let a_ty = self.operand_type(&args[0], func);
                            let a_val = self.operand_to_llvm(&args[0], func);
                            let b_val = self.operand_to_llvm(&args[1], func);
                            let b_ty = self.operand_type(&args[1], func);
                            let is_f = self.operand_is_float(&args[0], func) || a_ty == "double";
                            let is_min = fname.as_str() == "min";
                            if is_f {
                                let a = self.coerce_value(&a_val, &a_ty, "double");
                                let b = self.coerce_value(&b_val, &b_ty, "double");
                                let intrin = if is_min { "llvm.minnum.f64" } else { "llvm.maxnum.f64" };
                                if is_mutable {
                                    let tmp = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {tmp} = call double @{intrin}(double {a}, double {b})"
                                    ));
                                    self.emit_line(&format!("  store double {tmp}, ptr %_{}.addr", dest.0));
                                } else {
                                    self.emit_line(&format!(
                                        "  %_{} = call double @{intrin}(double {a}, double {b})",
                                        dest.0
                                    ));
                                }
                            } else {
                                let a = self.coerce_value(&a_val, &a_ty, "i64");
                                let b = self.coerce_value(&b_val, &b_ty, "i64");
                                // `u64` operands compare unsigned (an `i64` and a `u64` share the
                                // LLVM type; only the MIR type tells them apart).
                                let unsigned = args.iter().any(|x| match x {
                                    Operand::Local(id) => func
                                        .locals
                                        .iter()
                                        .find(|l| l.id == *id)
                                        .is_some_and(|l| l.ty == MirType::U64),
                                    _ => false,
                                });
                                let cmp_op = match (is_min, unsigned) {
                                    (true, false) => "slt",
                                    (false, false) => "sgt",
                                    (true, true) => "ult",
                                    (false, true) => "ugt",
                                };
                                let cmp = self.next_temp();
                                self.emit_line(&format!("  {cmp} = icmp {cmp_op} i64 {a}, {b}"));
                                // The pick is an i64; a narrow destination (`m = max(m, a)` on a
                                // `u8`) takes it truncated to ITS width. Storing the i64 into the
                                // i8 slot overran it, and a fresh `%_N` of the wrong type failed
                                // clang's type check.
                                let tmp = self.next_temp();
                                self.emit_line(&format!("  {tmp} = select i1 {cmp}, i64 {a}, i64 {b}"));
                                let (picked, pty) = if matches!(dest_ty.as_str(), "i8" | "i16" | "i32") {
                                    let t2 = self.next_temp();
                                    self.emit_line(&format!("  {t2} = trunc i64 {tmp} to {dest_ty}"));
                                    (t2, dest_ty.clone())
                                } else {
                                    (tmp, "i64".to_string())
                                };
                                if is_mutable {
                                    self.emit_line(&format!("  store {pty} {picked}, ptr %_{}.addr", dest.0));
                                } else {
                                    self.emit_line(&format!("  %_{} = add {pty} {picked}, 0", dest.0));
                                }
                            }
                        }
                        _ => {
                            // `int(x)` on a float: the generic name-map routes
                            // `int` -> kryos_builtin_int(i64), which would pass the
                            // float's bit pattern as i64 (garbage). Convert with the
                            // saturating intrinsic instead, mirroring the Cranelift
                            // int() special-case (its codegen.rs ~line 3494).
                            if fname == "int"
                                && args.len() == 1
                                && !self.func_param_types.contains_key("int")
                                && self.operand_is_float(&args[0], func)
                            {
                                let v = self.operand_to_llvm(&args[0], func);
                                let vt = self.operand_type(&args[0], func);
                                let vd = self.coerce_value(&v, &vt, "double");
                                if is_mutable {
                                    let tmp = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {tmp} = call i64 @llvm.fptosi.sat.i64.f64(double {vd})"
                                    ));
                                    self.emit_line(&format!(
                                        "  store i64 {tmp}, ptr %_{}.addr",
                                        dest.0
                                    ));
                                } else {
                                    self.emit_line(&format!(
                                        "  %_{} = call i64 @llvm.fptosi.sat.i64.f64(double {vd})",
                                        dest.0
                                    ));
                                }
                                return Ok(());
                            }
                            // User-defined functions shadow same-named builtins
                            // (matches Cranelift's user_shadows_builtin behavior).
                            // Without this guard, `fn contains(arr, target) -> bool`
                            // would silently route to `kryos_builtin_contains(str, str)`
                            // - the test_user_fn_shadows_builtin regression.
                            let user_shadow =
                                self.func_param_types.contains_key(fname.as_str());
                            // Translate Kryos user-facing builtin names to runtime symbols.
                            let mapped: &str = match fname.as_str() {
                                "trim" => "kryos_builtin_trim",
                                "trim_start" => "kryos_builtin_trim_start",
                                "trim_end" => "kryos_builtin_trim_end",
                                "to_upper" => "kryos_builtin_to_upper",
                                "to_lower" => "kryos_builtin_to_lower",
                                "index_of" => "kryos_builtin_index_of",
                                "contains" => "kryos_builtin_contains",
                                "starts_with" => "kryos_builtin_starts_with",
                                "ends_with" => "kryos_builtin_ends_with",
                                "replace" => "kryos_builtin_replace",
                                "split" => "kryos_builtin_split",
                                "join" => "kryos_builtin_join",
                                // sort([str]) / sort([f64]) need content-aware
                                // comparators (mirrors the Cranelift dispatch):
                                // the raw i64 sort orders strings by heap
                                // address and reverses negative floats.
                                "sort" => {
                                    let elem = args.first().and_then(|a| match a {
                                        Operand::Local(id) => func
                                            .locals
                                            .iter()
                                            .find(|l| l.id == *id)
                                            .and_then(|l| match &l.ty {
                                                MirType::Array(e, _) => Some(e.as_ref()),
                                                _ => None,
                                            }),
                                        _ => None,
                                    });
                                    match elem {
                                        Some(MirType::Str) => "kryos_builtin_sort_str",
                                        Some(MirType::F64) | Some(MirType::F32) => {
                                            "kryos_builtin_sort_f64"
                                        }
                                        Some(MirType::U64) => "kryos_builtin_sort_u64",
                                        _ => "kryos_builtin_sort",
                                    }
                                }
                                "reverse" => "kryos_builtin_reverse",
                                // Canonical names (match Cranelift + typechecker + runtime).
                                "file_read" => "kryos_builtin_file_read",
                                "file_write" => "kryos_builtin_file_write",
                                "file_append" => "kryos_builtin_file_append",
                                // Legacy aliases kept for source-compatibility; will
                                // be retired once stdlib examples are migrated.
                                "read_file" => "kryos_builtin_file_read",
                                "write_file" => "kryos_builtin_file_write",
                                "append_file" => "kryos_builtin_file_append",
                                "file_exists" => "kryos_builtin_file_exists",
                                "create_dir" => "kryos_builtin_create_dir",
                                // Mapped on Cranelift but missing here: the call lowered
                                // to a bare `@file_size` and clang failed with "use of
                                // undefined value" on every `build --release`. The
                                // dom / canvas / alert / fetch_text stubs had the same gap.
                                "file_size" => "kryos_builtin_file_size",
                                "fetch_text" => "kryos_fetch_text_ks",
                                "alert" => "kryos_alert_ks",
                                "dom_set_text" => "kryos_dom_set_text_ks",
                                "dom_get_value" => "kryos_dom_get_value_ks",
                                "canvas_clear" => "kryos_canvas_clear_ks",
                                "canvas_fill_rect" => "kryos_canvas_fill_rect_ks",
                                "env_get" => "kryos_builtin_env_get",
                                "args" => "kryos_builtin_args",
                                "abort" => "kryos_builtin_abort",
                                "read_line" => "kryos_builtin_read_line",
                                "http_get" => "kryos_builtin_http_get",
                                "http_request" => "kryos_http_request_ks",
                                // HTTP/2 + HTTPS clients: declared as kryos_*_ks
                                // runtime symbols but previously absent from this
                                // call-site map, so the LLVM backend emitted bare
                                // @http2_get / @https_get -> "undefined value" at
                                // link time (Cranelift had them, AOT did not).
                                "https_get" => "kryos_https_get_ks",
                                "http2_get" => "kryos_http2_get_ks",
                                "http2_post" => "kryos_http2_post_ks",
                                "http2_request" => "kryos_http2_request_ks",
                                "parse_int" => "kryos_builtin_parse_int",
                                "parse_float" => "kryos_builtin_parse_float",
                                // int() / float() coercion builtins, dispatched
                                // on the ARGUMENT type (mirrors Cranelift's
                                // float(str) special case): a str argument must
                                // PARSE, not numerically convert -- routing a
                                // string through kryos_builtin_float converted
                                // its heap POINTER to f64 (json parse returned
                                // addresses like 2519549715200 for `42` on AOT).
                                "int" | "float" => {
                                    let arg_is_str = args.first().is_some_and(|a| match a {
                                        Operand::Local(id) => func
                                            .locals
                                            .iter()
                                            .find(|l| l.id == *id)
                                            .is_some_and(|l| matches!(l.ty, MirType::Str)),
                                        Operand::Constant(Constant::Str(_)) => true,
                                        _ => false,
                                    });
                                    match (fname.as_str(), arg_is_str) {
                                        ("int", true) => "kryos_builtin_parse_int",
                                        ("int", false) => "kryos_builtin_int",
                                        ("float", true) => "kryos_builtin_parse_float",
                                        _ => "kryos_builtin_float",
                                    }
                                }
                                "type_of" => "kryos_builtin_type_of",
                                "char_code" => "kryos_builtin_char_code",
                                "char_from" => "kryos_builtin_char_from",
                                "substr" => "kryos_builtin_substr",
                                "time_now" => "kryos_builtin_time_now",
                                // TCP
                                "tcp_connect" => "kryos_tcp_connect_ks",
                                "tcp_listen" => "kryos_tcp_bind_ks",
                                "tcp_accept" => "kryos_tcp_accept",
                                "tcp_send" => "kryos_tcp_send_ks",
                                "tcp_recv" => "kryos_tcp_recv_ks",
                                "tcp_close" => "kryos_socket_close_ks",
                                "tcp_set_nonblocking" => "kryos_tcp_set_nonblocking",
                                "tcp_try_accept" => "kryos_tcp_try_accept",
                                "tcp_try_recv" => "kryos_tcp_try_recv_ks",
                                // TLS server
                                "tls_server_config" => "kryos_tls_server_config_ks",
                                "tls_accept" => "kryos_tls_accept",
                                "tls_send" => "kryos_tls_send_ks",
                                "tls_recv" => "kryos_tls_recv_ks",
                                "tls_close" => "kryos_tls_close_ks",
                                // PostgreSQL
                                "pg_connect" => "kryos_pg_connect_ks",
                                "pg_exec" => "kryos_pg_exec_ks",
                                "pg_query" => "kryos_pg_query_ks",
                                "pg_close" => "kryos_pg_close_ks",
                                // Unix domain sockets (v2.0)
                                "uds_connect" => "kryos_uds_connect_ks",
                                "uds_bind" => "kryos_uds_bind_ks",
                                "uds_accept" => "kryos_uds_accept",
                                "uds_send" => "kryos_uds_send_ks",
                                "uds_recv" => "kryos_uds_recv_ks",
                                "uds_close" => "kryos_uds_close",
                                // WebSocket (RFC 6455) (v2.0)
                                "ws_accept_key" => "kryos_ws_accept_key_ks",
                                "ws_encode_text" => "kryos_ws_encode_text_ks",
                                "ws_encode_binary" => "kryos_ws_encode_binary_ks",
                                "ws_encode_close" => "kryos_ws_encode_close",
                                "ws_encode_ping" => "kryos_ws_encode_ping_ks",
                                "ws_encode_pong" => "kryos_ws_encode_pong_ks",
                                "ws_unmask" => "kryos_ws_unmask_ks",
                                "ws_read_frame" => "kryos_ws_read_frame_ks",
                                // JSON
                                "json_parse" => "kryos_json_parse",
                                "json_stringify" => "kryos_json_stringify",
                                "json_get" => "kryos_json_get",
                                "json_get_index" => "kryos_json_get_index",
                                "json_to_str" => "kryos_json_to_str",
                                "json_to_int" => "kryos_json_to_int",
                                "json_to_float" => "kryos_json_to_float",
                                "json_is_null" => "kryos_json_is_null",
                                "json_length" => "kryos_json_length",
                                "json_type" => "kryos_json_type",
                                "json_string" => "kryos_json_string",
                                "json_number" => "kryos_json_number",
                                "json_bool" => "kryos_json_bool",
                                "json_null" => "kryos_json_null",
                                "json_object" => "kryos_json_object",
                                "json_array" => "kryos_json_array",
                                // Crypto
                                "sha256" => "kryos_sha256_ks",
                                "hmac_sha256" => "kryos_hmac_sha256_ks",
                                "ed25519_generate" => "kryos_ed25519_generate_ks",
                                "ed25519_public" => "kryos_ed25519_public_ks",
                                "ed25519_sign" => "kryos_ed25519_sign_ks",
                                "ed25519_verify" => "kryos_ed25519_verify_ks",
                                "pbkdf2_sha256" => "kryos_pbkdf2_sha256_ks",
                                "hex_to_base64url" => "kryos_hex_to_b64url_ks",
                                "base64url_to_hex" => "kryos_b64url_to_hex_ks",
                                "sha512" => "kryos_sha512_ks",
                                "sha1_hex" => "kryos_sha1_hex_ks",
                                "sha1_base64" => "kryos_sha1_base64_ks",
                                "base64_encode" => "kryos_base64_encode_ks",
                                "base64_decode" => "kryos_base64_decode_ks",
                                "random_bytes" => "kryos_random_bytes_ks",
                                "chr" => "kryos_chr_ks",
                                "byte_at" => "kryos_byte_at_ks",
                                // Time / sleep
                                "time_now_secs" => "kryos_time_now_secs",
                                "time_now_millis" | "time_millis" => "kryos_time_now_millis",
                                "sleep_ms" => "kryos_sleep_ms",
                                // sleep(ms: i64) -> kryos_sleep_ms (i64 millis).
                                // The old kryos_sleep reinterpreted the i64 as
                                // f64-seconds bits, so sleep(100) slept ~0ms.
                                "sleep" => "kryos_sleep_ms",
                                // Cooperative async executor (await/yield interleaving)
                                "coop_yield" => "kryos_coop_yield",
                                "coop_run" => "kryos_coop_run",
                                "coop_reset" => "kryos_coop_reset",
                                "coop_record" => "kryos_coop_record",
                                "coop_order" => "kryos_coop_order",
                                "close_chan" => "kryos_chan_close_i64",
                                "chan_is_closed" => "kryos_chan_is_closed_i64",
                                // Regex
                                "regex_new" => "kryos_regex_new_ks",
                                "regex_match" => "kryos_regex_is_match_ks",
                                // The rest of the surface regex builtins were missing here
                                // (only `regex_new` / `regex_match` were mapped), so any
                                // program calling `regex_find` / `regex_drop` / ... failed
                                // `build --release` with "use of undefined value @regex_*".
                                "regex_find" => "kryos_regex_find_ks",
                                "regex_find_pos" => "kryos_regex_find_pos_ks",
                                "regex_find_end" => "kryos_regex_find_end_ks",
                                "regex_replace_all" => "kryos_regex_replace_all_ks",
                                "regex_drop" => "kryos_regex_drop_ks",
                                // Mutex
                                "mutex_new" => "kryos_mutex_new",
                                "mutex_lock" => "kryos_mutex_lock",
                                "mutex_unlock" => "kryos_mutex_unlock",
                                "mutex_drop" => "kryos_mutex_drop",
                                // Low-level FFI helpers (v2.3.4)
                                "str_to_ptr" => "kryos_str_to_ptr",
                                "str_data_ptr" => "kryos_str_to_ptr",
                                "str_byte_len" => "kryos_string_len",
                                "arr_to_ptr" => "kryos_arr_to_ptr",
                                "buf_to_str" => "kryos_buf_to_str",
                                // Byte-buffer builtins (self-host codegen uses
                                // these heavily). The Cranelift backend mapped
                                // the full set; LLVM only had buf_to_str, so
                                // `kryos build --release` of the self-host
                                // source failed with "use of undefined value
                                // '@buf_free'".
                                "buf_new" => "kryos_buf_new",
                                "buf_write_byte" => "kryos_buf_write_byte",
                                "buf_write_i16_le" => "kryos_buf_write_i16_le",
                                "buf_write_i32_le" => "kryos_buf_write_i32_le",
                                "buf_write_i64_le" => "kryos_buf_write_i64_le",
                                "buf_write_bytes" => "kryos_buf_write_bytes",
                                "buf_write_str" => "kryos_buf_write_str",
                                "buf_write_zeros" => "kryos_buf_write_zeros",
                                "buf_len" => "kryos_buf_len",
                                "buf_str" => "kryos_buf_contents_to_str",
                                "buf_get_byte" => "kryos_buf_get_byte",
                                "buf_set_byte" => "kryos_buf_set_byte",
                                "buf_patch_i32_le" => "kryos_buf_patch_i32_le",
                                "buf_patch_i64_le" => "kryos_buf_patch_i64_le",
                                "buf_write_to_file" => "kryos_buf_write_to_file",
                                "buf_free" => "kryos_buf_free",
                                "alloc" => "kryos_alloc_bytes",
                                "free_bytes" => "kryos_free_bytes",
                                "ptr_byte_at" => "kryos_ptr_byte_at",
                                "ptr_set_byte" => "kryos_ptr_set_byte",
                                "ptr_read_i64" => "kryos_ptr_read_i64",
                                "ptr_write_i64" => "kryos_ptr_write_i64",
                                "handle_to_str" => "kryos_handle_to_str",
                                // Overflow-aware integer arithmetic (i64, i64) -> i64.
                                // Cranelift maps these through its own builtin-name
                                // table (kryos-codegen-cranelift/src/codegen.rs) to
                                // the same kryos_rt symbols; this map lacked the
                                // cases, so the fallback `other => other` emitted a
                                // bare `call @wrapping_add(...)` -- undefined value
                                // at link time (the runtime declares are already
                                // present above; the call site names alone were
                                // wrong). Only the call-site name was missing here.
                                other => other,
                            };
                            // User-defined shadow wins over builtin mapping.
                            let runtime_fname: &str = if user_shadow {
                                fname.as_str()
                            } else {
                                mapped
                            };
                            // Use callee's *actual* return type for the call instruction,
                            // then coerce into dest_ty if they differ. Without this the
                            // emitter would write e.g. `call ptr @add_one(i32 %x)` when
                            // add_one actually returns i32, causing a type mismatch when
                            // the result is later passed to another callee.
                            let actual_ret_ty = self
                                .func_ret_types
                                .get(runtime_fname)
                                .cloned()
                                .unwrap_or_else(|| {
                                    // Runtime fns that return f64 BITS packed
                                    // in an i64 (C ABI: RAX). The callsite must
                                    // call them as i64 and bitcast to double --
                                    // calling as `call double` reads XMM0,
                                    // which the callee never set: parse_float
                                    // printed 0 on AOT while JIT was correct.
                                    // kryos_map_get/kryos_map_get_str are the
                                    // same shape: both `declare i64 @kryos_map_get*`
                                    // (the map stores every value as raw i64
                                    // bits, floats included), but a map<_, f64>
                                    // read's dest_ty is "double", so without
                                    // this the fallback below emitted `call
                                    // double @kryos_map_get_str(...)` reading
                                    // XMM0 -- garbage, since the runtime
                                    // returned the bits in RAX (kryos: 0.0...074
                                    // printed on AOT while JIT was correct).
                                    if matches!(
                                        runtime_fname,
                                        "kryos_builtin_parse_float"
                                            | "kryos_builtin_float"
                                            | "kryos_builtin_float_from_float"
                                            | "kryos_tensor_get"
                                            | "kryos_tensor_sum"
                                            | "kryos_tensor_mean"
                                            | "kryos_f64_to_bits"
                                            | "kryos_map_get"
                                            | "kryos_map_get_str"
                                    ) {
                                        return "i64".to_string();
                                    }
                                    // Runtime (C-ABI) functions aren't recorded in
                                    // func_ret_types and never return a Kryos aggregate
                                    // BY VALUE. So when the dest is an aggregate, the
                                    // function must have returned an i64 handle (a boxed
                                    // pointer) - e.g. kryos_map_get* for a
                                    // `map<_, Struct>` value, or a channel recv of an
                                    // aggregate. Treat the return as i64 so the coerce
                                    // path below unboxes it (inttoptr + load). Falling
                                    // back to dest_ty emitted `call %Agg @runtime_fn`,
                                    // mismatching the real i64 return, and reinterpreted
                                    // the pointer as the struct body -> garbage on AOT.
                                    // Scalar dests keep the dest_ty fallback (unchanged).
                                    if dest_ty.starts_with('%')
                                        || dest_ty.starts_with('{')
                                        || dest_ty.starts_with('[')
                                    {
                                        "i64".to_string()
                                    } else {
                                        dest_ty.to_string()
                                    }
                                });
                            if dest_ty == "void" || actual_ret_ty == "void" {
                                self.emit_line(&format!(
                                    "  call void @{runtime_fname}({arg_list})"
                                ));
                                // Ownership round K: a `-> !` callee bound to a value
                                // (`let n: i64 = g()`) returns void, and its dest IS read
                                // after the call (never at run time: the callee panics
                                // first). Define it, or the IR names an undefined value.
                                if dest_ty != "void" {
                                    if is_mutable {
                                        self.emit_line(&format!(
                                            "  store {dest_ty} zeroinitializer, ptr %_{}.addr",
                                            dest.0
                                        ));
                                    } else {
                                        self.emit_line(&format!(
                                            "  %_{} = freeze {dest_ty} zeroinitializer",
                                            dest.0
                                        ));
                                    }
                                }
                            } else if actual_ret_ty == dest_ty {
                                if is_mutable {
                                    let tmp = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {tmp} = call {dest_ty} @{runtime_fname}({arg_list})"
                                    ));
                                    self.emit_line(&format!(
                                        "  store {dest_ty} {tmp}, ptr %_{}.addr",
                                        dest.0
                                    ));
                                } else {
                                    self.emit_line(&format!(
                                        "  %_{} = call {dest_ty} @{runtime_fname}({arg_list})",
                                        dest.0
                                    ));
                                }
                            } else {
                                // Call with actual return type, then coerce to dest_ty.
                                let raw = self.next_temp();
                                self.emit_line(&format!(
                                    "  {raw} = call {actual_ret_ty} @{runtime_fname}({arg_list})"
                                ));
                                // Map values are ALWAYS boxed (see the
                                // kryos_map_insert* force-box in the arg loop):
                                // unbox even a SINGLE-field aggregate dest --
                                // generic coercion's single-field arm would
                                // rebuild it BY VALUE from the box handle.
                                // Round 21: an array element is boxed the same
                                // way (the `RValue::Index` read unboxes it), and
                                // the field-store old-value read calls
                                // `kryos_array_get` directly: a one-field struct
                                // was rebuilt with the element pointer as its
                                // field, so the field release freed the box.
                                let coerced = if matches!(
                                    runtime_fname,
                                    "kryos_map_get" | "kryos_map_get_str" | "kryos_array_get"
                                ) && (dest_ty.starts_with('{')
                                    || dest_ty.starts_with('%'))
                                {
                                    // A missing key returns 0: read the
                                    // all-zero value, not address 0 (AOT
                                    // segfault; the JIT read a zero box).
                                    let p = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {p} = inttoptr i64 {raw} to ptr"
                                    ));
                                    let isnull = self.next_temp();
                                    self.emit_line(&format!("  {isnull} = icmp eq ptr {p}, null"));
                                    let src = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {src} = select i1 {isnull}, ptr @__kryos_zero_box, ptr {p}"
                                    ));
                                    let v = self.next_temp();
                                    self.emit_line(&format!("  {v} = load {dest_ty}, ptr {src}"));
                                    self.track_type(&v, &dest_ty);
                                    v
                                } else {
                                    self.coerce_value(&raw, &actual_ret_ty, dest_ty.as_str())
                                };
                                if is_mutable {
                                    self.emit_line(&format!(
                                        "  store {dest_ty} {coerced}, ptr %_{}.addr",
                                        dest.0
                                    ));
                                } else {
                                    // Need to materialize as %_N. Use an emit_identity_copy.
                                    self.emit_identity_copy(
                                        &format!("%_{}", dest.0),
                                        dest_ty.as_str(),
                                        &coerced,
                                    );
                                }
                            }
                        }
                    }
                } // close else (non-print call path)
            }

            RValue::CallIndirect { callee, args } => {
                // Indirect call via env-based calling convention.
                // The callee operand holds an env pointer:
                //   [thunk_fn_ptr: i64, cap0: i64, cap1: i64, ...]
                // We load the thunk pointer from env[0] and call it with
                // (env_ptr, user_arg0, user_arg1, ...).  The thunk unpacks
                // captures and forwards to the underlying function.
                //
                // When a bare function pointer (no captures) is passed -- the
                // env_size=0 case stores the function address directly in the
                // local -- we'd dereference an undefined pointer.  The MIR
                // lowering only takes the indirect path for fn-typed locals,
                // and the captures-less Closure RValue stores the bare
                // function address.  To keep both shapes working we still
                // emit `load i64, ptr env`, which for a bare function ptr
                // reads the first 8 bytes of the function's instruction
                // stream -- definitely wrong.  Bare function pointers as
                // indirect callees are not produced by the current MIR for
                // escaping closures, so this is safe for the closure-escape
                // case we are fixing here.
                let env_val = self.operand_to_llvm(callee, func);
                let callee_ty = self.operand_type(callee, func);

                let env_ptr = if callee_ty == "ptr" {
                    env_val
                } else {
                    let tmp = self.next_temp();
                    self.emit_line(&format!(
                        "  {tmp} = inttoptr {callee_ty} {env_val} to ptr"
                    ));
                    tmp
                };

                // A function value read from a missing map key or an empty
                // `[fn]` pop is null: panic cleanly instead of jumping
                // through it (G4 round 9).
                {
                    let n = self.temp_counter;
                    self.temp_counter += 1;
                    let isnull = self.next_temp();
                    self.emit_line(&format!("  {isnull} = icmp eq ptr {env_ptr}, null"));
                    self.emit_line(&format!("  br i1 {isnull}, label %nullfn_{n}, label %nullfnok_{n}"));
                    self.emit_line(&format!("nullfn_{n}:"));
                    self.emit_line("  call void @kryos_null_fn_panic()");
                    self.emit_line("  unreachable");
                    self.emit_line(&format!("nullfnok_{n}:"));
                }
                // Load thunk pointer from env[0].
                let thunk_i64 = self.next_temp();
                self.emit_line(&format!(
                    "  {thunk_i64} = load i64, ptr {env_ptr}"
                ));
                let thunk_ptr = self.next_temp();
                self.emit_line(&format!(
                    "  {thunk_ptr} = inttoptr i64 {thunk_i64} to ptr"
                ));

                // Build the argument list: env_ptr first, then user args
                // (all i64 in uniform slot model).
                let mut arg_parts = vec![format!("ptr {env_ptr}")];
                for a in args {
                    let val = self.operand_to_llvm(a, func);
                    let val_ty = self.operand_type(a, func);
                    let coerced = if val_ty.starts_with('{')
                        || val_ty.starts_with('%')
                        || val_ty.starts_with('[')
                    {
                        // Aggregate arg into the uniform i64 closure ABI: box on
                        // the heap and pass the pointer as i64; the thunk unboxes
                        // it (inttoptr + load). Mirrors the aggregate-return path.
                        let size_ptr = self.next_temp();
                        self.emit_line(&format!(
                            "  {size_ptr} = getelementptr {val_ty}, ptr null, i32 1"
                        ));
                        let size_i64 = self.next_temp();
                        self.emit_line(&format!("  {size_i64} = ptrtoint ptr {size_ptr} to i64"));
                        let buf = self.next_temp();
                        self.emit_line(&format!(
                            "  {buf} = call ptr @kryos_arc_alloc(i64 {size_i64}, i64 8)"
                        ));
                        self.emit_line(&format!("  store {val_ty} {val}, ptr {buf}"));
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = ptrtoint ptr {buf} to i64"));
                        t
                    } else {
                        self.coerce_value(&val, &val_ty, "i64")
                    };
                    arg_parts.push(format!("i64 {coerced}"));
                }
                let arg_list = arg_parts.join(", ");

                // The thunk always returns i64; if our dest expects a
                // different LLVM type we coerce.
                if dest_ty == "void" {
                    let _r = self.next_temp();
                    self.emit_line(&format!(
                        "  {_r} = call i64 {thunk_ptr}({arg_list})"
                    ));
                } else if dest_ty == "i64" {
                    if is_mutable {
                        let tmp = self.next_temp();
                        self.emit_line(&format!(
                            "  {tmp} = call i64 {thunk_ptr}({arg_list})"
                        ));
                        self.emit_line(&format!(
                            "  store i64 {tmp}, ptr %_{}.addr", dest.0
                        ));
                    } else {
                        self.emit_line(&format!(
                            "  %_{} = call i64 {thunk_ptr}({arg_list})",
                            dest.0
                        ));
                    }
                } else if dest_ty.starts_with('{')
                    || dest_ty.starts_with('%')
                    || dest_ty.starts_with('[')
                {
                    // Aggregate return (e.g. closure `fn(Request) -> Response`):
                    // the thunk boxed it and returned an i64 pointer; unbox via
                    // inttoptr + load. Without this `add %Response <i64>` was
                    // emitted (i64 used where the aggregate was expected).
                    let raw = self.next_temp();
                    self.emit_line(&format!("  {raw} = call i64 {thunk_ptr}({arg_list})"));
                    let p = self.next_temp();
                    self.emit_line(&format!("  {p} = inttoptr i64 {raw} to ptr"));
                    if is_mutable {
                        let v = self.next_temp();
                        self.emit_line(&format!("  {v} = load {dest_ty}, ptr {p}"));
                        self.emit_line(&format!(
                            "  store {dest_ty} {v}, ptr %_{}.addr",
                            dest.0
                        ));
                    } else {
                        self.emit_line(&format!("  %_{} = load {dest_ty}, ptr {p}", dest.0));
                    }
                    // The box is the thunk's own fresh kryos_arc_alloc (see
                    // emit_closure_thunks); the value now lives in the dest, so
                    // the box goes -- it leaked one per call (a closure
                    // returning a struct: 66MB / 1M on master). The release
                    // frees the raw box only, never the value's fields.
                    self.emit_line(&format!("  call void @kryos_arc_release(ptr {p})"));
                } else {
                    let raw = self.next_temp();
                    self.emit_line(&format!(
                        "  {raw} = call i64 {thunk_ptr}({arg_list})"
                    ));
                    let coerced = self.coerce_value(&raw, "i64", &dest_ty);
                    if is_mutable {
                        self.emit_line(&format!(
                            "  store {dest_ty} {coerced}, ptr %_{}.addr", dest.0
                        ));
                    } else if dest_ty == "ptr" {
                        // `add ptr X, 0` is invalid LLVM; use a no-op GEP.
                        self.emit_line(&format!(
                            "  %_{} = getelementptr i8, ptr {coerced}, i64 0",
                            dest.0
                        ));
                    } else if dest_ty == "double" || dest_ty == "float" {
                        self.emit_line(&format!(
                            "  %_{} = fadd {dest_ty} {coerced}, -0.0",
                            dest.0
                        ));
                    } else {
                        self.emit_line(&format!(
                            "  %_{} = add {dest_ty} {coerced}, 0",
                            dest.0
                        ));
                    }
                }
            }

            // ----- Constants -----
            RValue::ConstInt(v) => {
                if dest_ty == "ptr" {
                    // Integer constant going into a ptr-typed local: inttoptr.
                    if is_mutable {
                        let tmp = self.next_temp();
                        self.emit_line(&format!("  {tmp} = inttoptr i64 {v} to ptr"));
                        self.emit_line(&format!("  store ptr {tmp}, ptr %_{}.addr", dest.0));
                    } else {
                        self.emit_line(&format!("  %_{} = inttoptr i64 {v} to ptr", dest.0));
                    }
                } else if is_mutable {
                    self.emit_line(&format!("  store {dest_ty} {v}, ptr %_{}.addr", dest.0));
                } else {
                    self.emit_line(&format!("  %_{} = add {dest_ty} {v}, 0", dest.0));
                }
            }
            RValue::ConstFloat(v) => {
                // An `f32`-typed destination needs the constant ROUNDED to f32
                // first: LLVM `float` constants must be exactly float-
                // representable (still written as 64-bit hex), and the raw f64
                // bits of e.g. 3.14 are not ("floating point constant invalid
                // for type" -- surfaced by f32 literal inference).
                let hex = if dest_ty == "float" {
                    float_to_llvm_hex((*v as f32) as f64)
                } else {
                    float_to_llvm_hex(*v)
                };
                if is_mutable {
                    let tmp = self.next_temp();
                    self.emit_line(&format!("  {tmp} = fadd {dest_ty} {hex}, -0.0"));
                    self.emit_line(&format!("  store {dest_ty} {tmp}, ptr %_{}.addr", dest.0));
                } else {
                    self.emit_line(&format!("  %_{} = fadd {dest_ty} {hex}, -0.0", dest.0));
                }
            }
            RValue::ConstBool(b) => {
                let v: i32 = if *b { 1 } else { 0 };
                if is_mutable {
                    self.emit_line(&format!("  store i1 {v}, ptr %_{}.addr", dest.0));
                } else {
                    self.emit_line(&format!("  %_{} = add i1 {v}, 0", dest.0));
                }
            }
            RValue::ConstString(s) => {
                let global_name = self
                    .string_constants
                    .get(s)
                    .cloned()
                    .unwrap_or_else(|| self.intern_string(s));
                // Literals are STATIC immortal KryosStrings ({name}.hdr, see
                // emit_string_constants): no allocation per evaluation, and
                // frees on them no-op via the negative ref_count sentinel.
                if is_mutable {
                    self.emit_line(&format!(
                        "  store ptr {global_name}.hdr, ptr %_{}.addr",
                        dest.0
                    ));
                } else {
                    self.emit_line(&format!(
                        "  %_{} = getelementptr i8, ptr {global_name}.hdr, i64 0",
                        dest.0
                    ));
                }
            }
            RValue::ConstNone => {
                if is_mutable {
                    let tmp = self.next_temp();
                    self.emit_line(&format!("  {tmp} = inttoptr i64 0 to ptr"));
                    self.emit_line(&format!("  store ptr {tmp}, ptr %_{}.addr", dest.0));
                } else {
                    self.emit_line(&format!("  %_{} = inttoptr i64 0 to ptr", dest.0));
                }
            }

            // ----- Aggregates -----
            RValue::Array(elems) => {
                self.emit_aggregate_array(dest, elems, &dest_ty, func, is_mutable)?;
            }
            RValue::Tuple(elems) => {
                self.emit_aggregate_tuple(dest, elems, &dest_ty, func, is_mutable)?;
            }
            RValue::Struct { name: _, fields } => {
                self.emit_aggregate_struct(dest, fields, &dest_ty, func, is_mutable)?;
            }

            // ----- Field / Index access -----
            RValue::Field { object, field } => {
                let obj_val = self.operand_to_llvm(object, func);
                let obj_ty = self.operand_type(object, func);

                // Resolve field index from struct definitions.
                let field_idx = self.resolve_field_index(object, field, func);

                // Boxed-aggregate element of an anonymous struct / TUPLE. A tuple
                // stores every element in an i64 slot, so extracting an element
                // whose dest is itself an aggregate (an enum/struct/tuple, e.g.
                // `o` in `match (o, y) { (Yes(x), q) => .. }`) yields the boxed
                // i64 POINTER, not the {tag,payload} aggregate the dest expects
                // -- clang then rejects `%dest{aggregate} = extractvalue .. -> i64`.
                // Deref it (inttoptr + load), mirroring the array RValue::Index
                // is_aggregate branch and the Call->Enum coercion. Named structs
                // (obj_ty "%Foo") store inline aggregates, where extractvalue
                // already yields the aggregate -- so gate strictly on an anon
                // "{..}" object whose extracted slot is i64.
                // Split at TOP-LEVEL commas only: a nested element type
                // (`{ { ptr, i64 }, i64 }`) shifted every later index, so the
                // enum slot of `((s, p), E.A(q))` was not unboxed (invalid IR).
                let field_slot_ty = obj_ty
                    .strip_prefix('{')
                    .and_then(|s| s.strip_suffix('}'))
                    .map(|inner| {
                        let mut parts = Vec::new();
                        let mut depth = 0i32;
                        let mut start = 0usize;
                        for (ci, ch) in inner.char_indices() {
                            match ch {
                                '{' | '[' | '<' | '(' => depth += 1,
                                '}' | ']' | '>' | ')' => depth -= 1,
                                ',' if depth == 0 => {
                                    parts.push(inner[start..ci].trim().to_string());
                                    start = ci + 1;
                                }
                                _ => {}
                            }
                        }
                        parts.push(inner[start..].trim().to_string());
                        parts
                    })
                    .and_then(|parts| parts.get(field_idx).cloned());
                let dest_is_aggregate = dest_ty.starts_with('{')
                    || dest_ty.starts_with('%')
                    || dest_ty.starts_with('[');
                if obj_ty.starts_with('{')
                    && field_slot_ty.as_deref() == Some("i64")
                    && dest_is_aggregate
                {
                    let raw = self.next_temp();
                    self.emit_line(&format!(
                        "  {raw} = extractvalue {obj_ty} {obj_val}, {field_idx} ; .{field}"
                    ));
                    // Mirror the construction side: emit_aggregate_tuple stores
                    // elements via coerce_value's aggregate->i64 arm, which
                    // boxes a MULTI-field aggregate (slot = heap pointer) but
                    // collapses a SINGLE-field one BY VALUE (payload-less enum
                    // tag `{ i64 }`, single-field newtype struct). Unboxing a
                    // by-value slot inttoptr's the raw tag and dereferences
                    // e.g. address 0x1 -> AOT crash on `match (a, b)` over a
                    // payload-less enum. Rebuild single-field aggregates with
                    // insertvalue instead (the exact inverse in coerce_value's
                    // i64->aggregate arm).
                    let single_field_f0ty: Option<String> = if dest_ty.starts_with('{') {
                        if dest_ty.contains(',') {
                            None
                        } else {
                            Some("i64".to_string())
                        }
                    } else if let Some(name) = dest_ty.strip_prefix('%') {
                        self.struct_defs.get(name).and_then(|fs| {
                            if fs.len() == 1 {
                                fs.first().map(|(_, t)| self.sig_ty_to_llvm(t))
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    };
                    if let Some(f0ty) = single_field_f0ty {
                        let fv = self.coerce_value(&raw, "i64", &f0ty);
                        let target = if is_mutable {
                            self.next_temp()
                        } else {
                            format!("%_{}", dest.0)
                        };
                        self.emit_line(&format!(
                            "  {target} = insertvalue {dest_ty} undef, {f0ty} {fv}, 0"
                        ));
                        if is_mutable {
                            self.emit_line(&format!(
                                "  store {dest_ty} {target}, ptr %_{}.addr",
                                dest.0
                            ));
                        }
                        return Ok(());
                    }
                    let p = self.next_temp();
                    self.emit_line(&format!("  {p} = inttoptr i64 {raw} to ptr"));
                    if is_mutable {
                        let v = self.next_temp();
                        self.emit_line(&format!("  {v} = load {dest_ty}, ptr {p}"));
                        self.emit_line(&format!(
                            "  store {dest_ty} {v}, ptr %_{}.addr",
                            dest.0
                        ));
                    } else {
                        self.emit_line(&format!("  %_{} = load {dest_ty}, ptr {p}", dest.0));
                    }
                    return Ok(());
                }
                // Narrow-int fields (i8/i16/i32 in the named struct type)
                // extract at their declared width, but the destination local
                // is an i64 slot. Without a sext the extract result flows
                // straight into `store i64 %tN` / downstream i64 uses and
                // clang rejects the module ("defined with type 'i32' but
                // expected 'i64'") -- this blocked `kryos build --release`
                // on the self-host source (MirLocal.id / MirType.kind: i32).
                let early_field_ty: Option<String> = obj_ty
                    .strip_prefix('%')
                    .and_then(|sn| self.struct_defs.get(sn))
                    .and_then(|fs| fs.get(field_idx))
                    .map(|(_, t)| self.sig_ty_to_llvm(t));
                let needs_widen = matches!(
                    early_field_ty.as_deref(),
                    Some("i8") | Some("i16") | Some("i32")
                ) && dest_ty == "i64";
                let target_name = if is_mutable || needs_widen {
                    self.next_temp()
                } else {
                    format!("%_{}", dest.0)
                };
                let ext_ty = if needs_widen {
                    early_field_ty.clone().unwrap()
                } else {
                    String::new()
                };
                self.emit_line(&format!(
                    "  {target_name} = extractvalue {obj_ty} {obj_val}, {field_idx} ; .{field}"
                ));
                let target_name = if needs_widen {
                    let wide = if is_mutable {
                        self.next_temp()
                    } else {
                        format!("%_{}", dest.0)
                    };
                    self.emit_line(&format!(
                        "  {wide} = sext {ext_ty} {target_name} to i64"
                    ));
                    self.track_type(&wide, "i64");
                    wide
                } else {
                    target_name
                };
                // Track the SSA value's actual LLVM type so downstream callers
                // (kryos_array_push, kryos_string_concat, ...) that look at
                // actual_type can coerce ptr→i64 / i64→ptr correctly. Without
                // this, a ptr-typed field extracted from a named struct flows
                // into an i64-arg slot at the call and clang errors with
                // "defined with type 'ptr' but expected 'i64'".
                if let Some(struct_name) = obj_ty
                    .strip_prefix('%')
                    .or_else(|| if obj_ty.starts_with('{') { None } else { Some(obj_ty.as_str()) })
                {
                    let field_mir = self
                        .struct_defs
                        .get(struct_name)
                        .and_then(|fs| fs.get(field_idx))
                        .map(|(_, t)| t.clone());
                    if let Some(fmt) = field_mir {
                        // sig_ty_to_llvm (enum-aware): an ENUM field's extractvalue
                        // result IS the `{i64,<payloads>}` aggregate, so track it as
                        // that -- not the bare-i64 mir_type_to_llvm fallback. Else
                        // downstream (push/concat/enum-construct) sees "i64" for an
                        // enum field and skips aggregate boxing.
                        let field_llvm_ty = self.sig_ty_to_llvm(&fmt);
                        // Do not clobber the widened-field tracking: when the
                        // narrow extract was already sext'd to i64 under the
                        // destination's name, re-tracking it at the declared
                        // narrow width makes later coercions re-sext an i64
                        // as i32 (invalid IR).
                        if !needs_widen {
                            self.track_type(&target_name, &field_llvm_ty);
                        }
                        // Borrow-to-own: a container-typed field read hands out
                        // the struct's own handle; retain so the receiving slot
                        // owns its reference (double-free fix; mirrors the
                        // Cranelift step-44 field-read retains).
                        let retain = match &fmt {
                            MirType::Str => Some(("kryos_string_retain_opt", "ptr")),
                            MirType::Array(_, _) => Some(("kryos_array_retain_opt", "ptr")),
                            MirType::Map { .. } => Some(("kryos_map_retain_opt", "i64")),
                            _ => None,
                        };
                        if let Some((rf, aty)) = retain {
                            let val = if field_llvm_ty == aty {
                                target_name.clone()
                            } else if aty == "ptr" {
                                let t = self.next_temp();
                                self.emit_line(&format!(
                                    "  {t} = inttoptr {field_llvm_ty} {target_name} to ptr"
                                ));
                                t
                            } else {
                                let t = self.next_temp();
                                self.emit_line(&format!(
                                    "  {t} = ptrtoint {field_llvm_ty} {target_name} to i64"
                                ));
                                t
                            };
                            let t2 = self.next_temp();
                            self.emit_line(&format!("  {t2} = call i64 @{rf}({aty} {val})"));
                        }
                    }
                }
                if is_mutable {
                    self.emit_line(&format!(
                        "  store {dest_ty} {target_name}, ptr %_{}.addr",
                        dest.0
                    ));
                }
            }
            RValue::Index { object, index } => {
                let obj_val = self.operand_to_llvm(object, func);
                let obj_ty = self.operand_type(object, func);
                let idx_val = self.operand_to_llvm(index, func);
                let idx_ty = self.operand_type(index, func);

                if obj_ty == "ptr" || obj_ty == "i64" {
                    // Dynamic KryosArray - use kryos_array_get(ptr, i64) -> i64.
                    // The element is stored as i64; convert back to ptr if dest is ptr.
                    //
                    // obj_ty == "i64" means an `any`-erased array handle (e.g. an
                    // element of a `[any]` read back into an `any` local, as zip/
                    // enumerate produce). At runtime it is a KryosArray pointer, so
                    // it must be dereferenced via array_get (header->data), NOT the
                    // inline-aggregate direct-GEP in the else branch - that read the
                    // header, so `p[0]` returned `len` (a silent wrong-output
                    // miscompile on AOT only). Mirror Cranelift, which uses
                    // array_get uniformly for every indexable handle.
                    let obj_ptr = if obj_ty == "ptr" {
                        obj_val.clone()
                    } else {
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = inttoptr i64 {obj_val} to ptr"));
                        t
                    };
                    let idx_i64 = if idx_ty != "i64" {
                        let t = self.next_temp();
                        self.emit_line(&format!("  {t} = sext {idx_ty} {idx_val} to i64"));
                        t
                    } else {
                        idx_val
                    };
                    let raw = self.next_temp();
                    self.emit_line(&format!(
                        "  {raw} = call i64 @__kryos_array_get_inline(ptr {obj_ptr}, i64 {idx_i64})"
                    ));
                    // Borrow-to-own: an element read of a container-typed
                    // element hands out the array's own handle; retain so the
                    // receiving slot owns its reference (double-free fix).
                    {
                        let elem_mir = func.locals.iter().find(|l| l.id.0 == dest.0).map(|l| &l.ty);
                        let retain = match elem_mir {
                            Some(MirType::Str) => Some(("kryos_string_retain_opt", true)),
                            Some(MirType::Array(_, _)) => Some(("kryos_array_retain_opt", true)),
                            Some(MirType::Map { .. }) => Some(("kryos_map_retain_opt", false)),
                            // A closure element: the JIT retains it on read,
                            // and the reader owns and drops it on both.
                            Some(MirType::Function { .. }) => Some(("kryos_fn_retain", false)),
                            _ => None,
                        };
                        if let Some((rf, as_ptr)) = retain {
                            if as_ptr {
                                let p = self.next_temp();
                                self.emit_line(&format!("  {p} = inttoptr i64 {raw} to ptr"));
                                let t = self.next_temp();
                                self.emit_line(&format!("  {t} = call i64 @{rf}(ptr {p})"));
                            } else {
                                let t = self.next_temp();
                                self.emit_line(&format!("  {t} = call i64 @{rf}(i64 {raw})"));
                            }
                        }
                    }
                    // Convert i64 -> dest_ty, naming the result %_N for non-mutable.
                    let is_aggregate = dest_ty.starts_with('{')
                        || dest_ty.starts_with('[')
                        || dest_ty.starts_with('%');
                    if is_mutable {
                        let coerced = if dest_ty == "ptr" {
                            let t = self.next_temp();
                            self.emit_line(&format!("  {t} = inttoptr i64 {raw} to ptr"));
                            t
                        } else if dest_ty == "double" {
                            let t = self.next_temp();
                            self.emit_line(&format!("  {t} = bitcast i64 {raw} to double"));
                            t
                        } else if is_aggregate {
                            // Aggregate stored as ptr-as-i64: inttoptr, then load.
                            let p = self.next_temp();
                            self.emit_line(&format!("  {p} = inttoptr i64 {raw} to ptr"));
                            let v = self.next_temp();
                            self.emit_line(&format!("  {v} = load {dest_ty}, ptr {p}"));
                            v
                        } else {
                            // Integer element: the slot is i64; truncate to a narrow
                            // element type (i8/i16/i32/i1) so `store {dest_ty}` gets a
                            // value of the right width (a `[i32]` element was stored
                            // as the raw i64, which clang rejects). i64 is a no-op.
                            self.coerce_value(&raw, "i64", &dest_ty)
                        };
                        self.emit_line(&format!(
                            "  store {dest_ty} {coerced}, ptr %_{}.addr",
                            dest.0
                        ));
                    } else if dest_ty == "ptr" {
                        self.emit_line(&format!("  %_{} = inttoptr i64 {raw} to ptr", dest.0));
                    } else if dest_ty == "double" {
                        // Float array element: stored as i64 bits, must bitcast back to double.
                        self.emit_line(&format!("  %_{} = bitcast i64 {raw} to double", dest.0));
                    } else if is_aggregate {
                        let p = self.next_temp();
                        self.emit_line(&format!("  {p} = inttoptr i64 {raw} to ptr"));
                        self.emit_line(&format!(
                            "  %_{} = load {dest_ty}, ptr {p}",
                            dest.0
                        ));
                    } else {
                        // Integer element: truncate the i64 slot to a narrow element
                        // type (i8/i16/i32/i1) before the identity `add` - otherwise
                        // `add i32 <i64>` is emitted and clang rejects it. i64 is a
                        // no-op (coerce_value returns the value unchanged).
                        let coerced = self.coerce_value(&raw, "i64", &dest_ty);
                        self.emit_line(&format!("  %_{} = add {dest_ty} {coerced}, 0", dest.0));
                    }
                } else {
                    // Fixed-size array or tuple aggregate - direct GEP + load.
                    // Coerce obj to ptr if it is carried as an i64 handle in the
                    // local type map (was the cause of "defined with type 'i64'
                    // but expected 'ptr'" in for-loop iteration over fixed-size
                    // arrays).
                    let obj_ptr = if obj_ty == "ptr" {
                        obj_val.clone()
                    } else {
                        self.coerce_value(&obj_val, &obj_ty, "ptr")
                    };
                    let elem_ptr = self.next_temp();
                    self.emit_line(&format!(
                        "  {elem_ptr} = getelementptr i64, ptr {obj_ptr}, {idx_ty} {idx_val}"
                    ));
                    let target_name = if is_mutable {
                        self.next_temp()
                    } else {
                        format!("%_{}", dest.0)
                    };
                    self.emit_line(&format!("  {target_name} = load {dest_ty}, ptr {elem_ptr}"));
                    if is_mutable {
                        self.emit_line(&format!(
                            "  store {dest_ty} {target_name}, ptr %_{}.addr",
                            dest.0
                        ));
                    }
                }
            }

            // ----- ARC alloc -----
            RValue::ArcAlloc { inner } => {
                // Allocate ARC-managed memory and store the inner value at offset 0.
                // For aggregate types (struct/tuple/enum that are not ptr/i64), we
                // allocate sizeof(T) bytes so the value is stored inline in the arc
                // block.  Scalar types (i64, ptr, double, ...) continue to use the
                // existing 8-byte-slot approach (ptr-to-data model).
                let inner_val = self.operand_to_llvm(inner, func);
                let inner_ty = self.operand_type(inner, func);

                let target_name = if is_mutable {
                    self.next_temp()
                } else {
                    format!("%_{}", dest.0)
                };

                // Detect aggregate inner types (named structs like %Tree, or
                // literal struct/array types { ... } / [ ... ]).
                let is_aggregate = inner_ty.starts_with('%')
                    || inner_ty.starts_with('{')
                    || inner_ty.starts_with('[');

                if is_aggregate {
                    // Allocate sizeof(T) via the getelementptr-null size-of trick.
                    let size_ptr = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_ptr} = getelementptr {inner_ty}, ptr null, i32 1"
                    ));
                    let size_i64 = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_i64} = ptrtoint ptr {size_ptr} to i64"
                    ));
                    self.emit_line(&format!(
                        "  {target_name} = call ptr @kryos_arc_alloc(i64 {size_i64}, i64 8)"
                    ));
                    self.track_type(&target_name, "ptr");
                    // Store the aggregate inline at offset 0 of the arc block.
                    self.emit_line(&format!(
                        "  store {inner_ty} {inner_val}, ptr {target_name}"
                    ));
                    // Register the per-type arc drop function so
                    // kryos_arc_release recurses into Shared children
                    // (recursive refcounted teardown of e.g. a tree).
                    if let Some(sname) = inner_ty.strip_prefix('%') {
                        if self.struct_defs.contains_key(sname) {
                            self.emit_line(&format!(
                                "  call void @kryos_arc_set_drop(ptr {target_name}, ptr @__kryos_arc_drop_{sname})"
                            ));
                        }
                    } else if let Operand::Local(inner_id) = inner {
                        // An enum is an unnamed `{ tag, words.. }` aggregate: its
                        // name comes from the MIR type of the operand.
                        if let Some(MirType::Enum(ename)) =
                            func.locals.iter().find(|l| l.id == *inner_id).map(|l| &l.ty)
                        {
                            if self.enum_defs.contains_key(ename) {
                                self.emit_line(&format!(
                                    "  call void @kryos_arc_set_drop(ptr {target_name}, ptr @__kryos_arc_drop_{ename})"
                                ));
                            }
                        }
                    }
                } else {
                    // Scalar / pointer value: allocate an 8-byte slot.
                    self.emit_line(&format!(
                        "  {target_name} = call ptr @kryos_arc_alloc(i64 8, i64 8)"
                    ));
                    self.track_type(&target_name, "ptr");

                    // Store the inner value at offset 0.
                    // - i64/i32/i8/bool: store directly as i64
                    // - double: bitcast to i64 then store
                    // - ptr: store as ptr
                    // - void/unknown: store i64 0 (best-effort)
                    let (store_ty, store_val) = match inner_ty.as_str() {
                        "i64" => ("i64".to_string(), inner_val.clone()),
                        "i32" => {
                            let t = self.next_temp();
                            self.emit_line(&format!(
                                "  {t} = sext i32 {inner_val} to i64"
                            ));
                            ("i64".to_string(), t)
                        }
                        "i8" => {
                            let t = self.next_temp();
                            self.emit_line(&format!(
                                "  {t} = sext i8 {inner_val} to i64"
                            ));
                            ("i64".to_string(), t)
                        }
                        "i1" => {
                            let t = self.next_temp();
                            self.emit_line(&format!(
                                "  {t} = zext i1 {inner_val} to i64"
                            ));
                            ("i64".to_string(), t)
                        }
                        "double" => {
                            let t = self.next_temp();
                            self.emit_line(&format!(
                                "  {t} = bitcast double {inner_val} to i64"
                            ));
                            ("i64".to_string(), t)
                        }
                        "ptr" => ("ptr".to_string(), inner_val.clone()),
                        "void" => ("i64".to_string(), "0".to_string()),
                        other => (other.to_string(), inner_val.clone()),
                    };
                    self.emit_line(&format!(
                        "  store {store_ty} {store_val}, ptr {target_name}"
                    ));
                    // A str / array / map / closure payload: the arc owns that
                    // handle and releases it with its last reference (not a
                    // closure capture box, which only mirrors its variable).
                    if let Operand::Local(inner_id) = inner {
                        let inner_mir = func.locals.iter().find(|l| l.id == *inner_id).map(|l| l.ty.clone());
                        let dest_name = func.locals.iter().find(|l| l.id == dest).and_then(|l| l.name.as_deref());
                        let thunk = inner_mir.as_ref().and_then(|t| {
                            kryos_mir::ir::arc_payload_drop_fn(t).map(str::to_string).or_else(|| {
                                // An array / map payload whose elements own
                                // memory: its typed drop helper (emitted with
                                // the map tuple-value drops).
                                let name = kryos_mir::ir::arc_payload_typed_drop(t)?;
                                if !self.mapval_tuple_drops.iter().any(|(n, _, _)| *n == name) {
                                    self.mapval_tuple_drops.push((name.clone(), MirType::Shared(Box::new(t.clone())), false));
                                }
                                Some(name)
                            })
                        });
                        if let Some(thunk) = thunk {
                            if !kryos_mir::ir::arc_alloc_is_capture_box(dest_name) {
                                self.emit_line(&format!(
                                    "  call void @kryos_arc_set_drop(ptr {target_name}, ptr @{thunk})"
                                ));
                            }
                        }
                    }
                }

                if is_mutable {
                    self.emit_line(&format!("  store ptr {target_name}, ptr %_{}.addr", dest.0));
                }
            }

            // ----- Enums -----
            RValue::EnumVariant {
                enum_name,
                variant_idx,
                fields,
            } => {
                let max_fields = self.enum_max_fields(enum_name);
                let llvm_ty = self.enum_llvm_type(enum_name, max_fields);

                if fields.is_empty() {
                    // Unit variant: just the tag.
                    let target = if is_mutable {
                        self.next_temp()
                    } else {
                        format!("%_{}", dest.0)
                    };
                    self.emit_line(&format!(
                        "  {target} = insertvalue {llvm_ty} undef, i64 {variant_idx}, 0"
                    ));
                    if is_mutable {
                        self.emit_line(&format!(
                            "  store {llvm_ty} {target}, ptr %_{}.addr",
                            dest.0
                        ));
                    }
                } else {
                    // Tag + fields via chained insertvalue.
                    let tag_tmp = self.next_temp();
                    self.emit_line(&format!(
                        "  {tag_tmp} = insertvalue {llvm_ty} undef, i64 {variant_idx}, 0"
                    ));
                    let mut current = tag_tmp;

                    // Field MIR types for the active variant, to give the new
                    // enum an INDEPENDENT reference to any heap-typed
                    // (str/array) payload field -- mirrors
                    // emit_aggregate_struct's field cloning (see its doc
                    // comment). Without this, a field value flowed straight
                    // into the generic ptr->i64 coercion below with no clone,
                    // leaving the new enum aliasing the SAME buffer as its
                    // source operand (e.g. `Value.ListV(args)` where `args`
                    // is a shared/borrowed `[Value]` array parameter); a
                    // later independent drop of the source local and of this
                    // enum's own field then double-freed the same buffer --
                    // LEDGER item 44.
                    let variant_field_tys: Vec<MirType> = self
                        .enum_defs
                        .get(enum_name.as_str())
                        .and_then(|vs| vs.get(*variant_idx as usize))
                        .map(|v| v.fields.clone())
                        .unwrap_or_default();

                    for (i, field_op) in fields.iter().enumerate() {
                        let mut val = self.operand_to_llvm(field_op, func);
                        // Prefer the SSA value's tracked actual type over the MIR-
                        // declared type: an extractvalue/field result can be a ptr
                        // (e.g. a `[JsonValue]` array payload) while operand_type
                        // still says i64, leaving the ptr uncoerced -> `insertvalue
                        // ptr instead of i64`.
                        let val_ty = self
                            .actual_type(&val)
                            .unwrap_or_else(|| self.operand_type(field_op, func));
                        // Clone/dup heap-typed payload fields BEFORE the
                        // generic ptr->i64 coercion below (which just
                        // reinterprets the pointer bits and would otherwise
                        // hand out a raw alias of the source's buffer).
                        // Mirrors emit_aggregate_struct's field cloning;
                        // elem_kind encoding matches that function's (and
                        // kryos_array_dup's) existing convention, extended to
                        // Enum elements (kind=4, same box header layout as
                        // Struct so kryos_array_dup's kind=4 branch --
                        // kryos_struct_retain -- applies unchanged).
                        match variant_field_tys.get(i) {
                            Some(MirType::Str) if val_ty == "ptr" => {
                                let cl = self.next_temp();
                                self.emit_line(&format!(
                                    "  {cl} = call ptr @kryos_string_clone(ptr {val})"
                                ));
                                val = cl;
                            }
                            Some(MirType::Array(elem_ty, _)) if val_ty == "ptr" => {
                                let elem_kind = array_dup_kind(elem_ty.as_ref());
                                let cl = self.next_temp();
                                if elem_kind == 0 {
                                    self.emit_line(&format!(
                                        "  {cl} = call ptr @kryos_array_clone(ptr {val})"
                                    ));
                                } else {
                                    self.emit_line(&format!(
                                        "  {cl} = call ptr @kryos_array_dup(ptr {val}, i64 {elem_kind})"
                                    ));
                                }
                                val = cl;
                            }
                            _ => {}
                        }
                        // Payload slot is i64; cast non-i64 values (e.g. ptr) first.
                        // void-typed operands (rare - result of a void-returning
                        // call cached into a local before the throw/catch
                        // rewrite) get replaced with a literal 0 to keep the
                        // emitted IR well-typed.
                        if val_ty == "void" {
                            val = "0".to_string();
                        } else if val_ty.starts_with('{') || val_ty.starts_with('%') {
                            // Aggregate-valued payload (recursive enum: an Expr
                            // child packed into another Expr's payload slot).
                            // bitcast { i64, i64, i64 } -> i64 is invalid; heap-
                            // allocate a copy and pass the pointer as i64.
                            // Use the GEP-sizeof trick to size the allocation.
                            let size_tmp = self.next_temp();
                            self.emit_line(&format!(
                                "  {size_tmp} = getelementptr {val_ty}, ptr null, i64 1"
                            ));
                            let size_int = self.next_temp();
                            self.emit_line(&format!(
                                "  {size_int} = ptrtoint ptr {size_tmp} to i64"
                            ));
                            // Box the aggregate payload with kryos_calloc (NOT
                            // kryos_arc_alloc_i64): the enum drop helper frees the
                            // payload pointer with kryos_free, so the allocation
                            // must come from the matching allocator. arc_alloc'd
                            // memory carries an ARC header, so kryos_free'ing it
                            // corrupted the heap -> AOT abort at teardown for any
                            // enum variant with a struct/enum/tuple payload (the
                            // Cranelift JIT tolerated the mismatch). Mirrors the
                            // array-element aggregate boxing path.
                            let heap_ptr = self.next_temp();
                            self.emit_line(&format!(
                                "  {heap_ptr} = call ptr @kryos_calloc(i64 1, i64 {size_int})"
                            ));
                            self.emit_line(&format!(
                                "  store {val_ty} {val}, ptr {heap_ptr}"
                            ));
                            let heap_i64 = self.next_temp();
                            self.emit_line(&format!(
                                "  {heap_i64} = ptrtoint ptr {heap_ptr} to i64"
                            ));
                            val = heap_i64;
                        } else if val_ty != "i64" {
                            let casted = self.next_temp();
                            let op = if val_ty == "ptr" {
                                "ptrtoint"
                            } else if val_ty == "double" {
                                // 64-bit float: reinterpret as i64 via bitcast.
                                "bitcast"
                            } else if llvm_type_width(&val_ty) < 64 {
                                // narrow integer (i1/i8/i16/i32): zero-extend to i64.
                                // bitcast requires equal bit-width and would be rejected
                                // by LLVM ("invalid cast opcode for cast from 'i1' to 'i64'").
                                "zext"
                            } else {
                                "bitcast"
                            };
                            self.emit_line(&format!("  {casted} = {op} {val_ty} {val} to i64"));
                            val = casted;
                        }
                        let is_last = i + 1 == fields.len();
                        let target = if is_last && !is_mutable {
                            format!("%_{}", dest.0)
                        } else {
                            self.next_temp()
                        };
                        self.emit_line(&format!(
                            "  {target} = insertvalue {llvm_ty} {current}, i64 {val}, {idx}",
                            idx = i + 1
                        ));
                        current = target;
                    }

                    if is_mutable {
                        self.emit_line(&format!(
                            "  store {llvm_ty} {current}, ptr %_{}.addr",
                            dest.0
                        ));
                    }
                }
            }
            RValue::EnumTag { operand } => {
                let val = self.operand_to_llvm(operand, func);
                let obj_ty = self.operand_type(operand, func);
                let target_name = if is_mutable {
                    self.next_temp()
                } else {
                    format!("%_{}", dest.0)
                };
                self.emit_line(&format!("  {target_name} = extractvalue {obj_ty} {val}, 0"));
                if is_mutable {
                    self.emit_line(&format!("  store i64 {target_name}, ptr %_{}.addr", dest.0));
                }
            }
            RValue::EnumPayload {
                operand, field_idx, ..
            } => {
                let val = self.operand_to_llvm(operand, func);
                let obj_ty = self.operand_type(operand, func);
                // Payload slot is always i64 in the enum aggregate; cast to
                // the dest's actual LLVM type if needed (e.g. ptr for arrays).
                let needs_cast = dest_ty != "i64" && dest_ty != "void";
                let slot_tmp = if needs_cast {
                    self.next_temp()
                } else if is_mutable {
                    self.next_temp()
                } else {
                    format!("%_{}", dest.0)
                };
                self.emit_line(&format!(
                    "  {slot_tmp} = extractvalue {obj_ty} {val}, {idx}",
                    idx = field_idx + 1
                ));
                let final_name = if needs_cast {
                    let t = if is_mutable {
                        self.next_temp()
                    } else {
                        format!("%_{}", dest.0)
                    };
                    // dest_ty pointing at a named struct or aggregate ({...} / %X)
                    // means the i64 payload slot is actually a heap-handle to the
                    // enum value (the recursive-Expr case). Materialise it via
                    // inttoptr+load instead of bitcast - bitcasting i64 to an
                    // opaque struct is invalid LLVM ("invalid cast opcode for
                    // cast from 'i64' to '%Expr = type opaque'").
                    if dest_ty.starts_with('%') || dest_ty.starts_with('{') {
                        // Resolve the bare named type (`%Expr`) into the full
                        // aggregate so the load operand is a first-class type
                        // (`{ i64, i64, i64 }`). Without this, `load %Expr` fails
                        // ("load operand must be a pointer to a first class type")
                        // because %Expr was only forward-declared.
                        let resolved_ty = if let Some(name) = dest_ty.strip_prefix('%') {
                            if self.struct_defs.contains_key(name) {
                                // A defined STRUCT type (e.g. Option<User>
                                // payload): load with the named type directly.
                                // The literal-body resolve below is only for
                                // enums (emitted as opaque forward decls);
                                // enum_max_fields on a struct name returns 0,
                                // producing "{ i64 }" which truncates a
                                // multi-field struct payload on load.
                                dest_ty.clone()
                            } else {
                                let max = self.enum_max_fields(name);
                                self.enum_llvm_type(name, max)
                            }
                        } else {
                            dest_ty.clone()
                        };
                        let ptr = self.next_temp();
                        self.emit_line(&format!(
                            "  {ptr} = inttoptr i64 {slot_tmp} to ptr"
                        ));
                        self.emit_line(&format!(
                            "  {t} = load {resolved_ty}, ptr {ptr}"
                        ));
                    } else {
                        let op = if dest_ty == "ptr" {
                            "inttoptr"
                        } else if dest_ty == "double" {
                            // 64-bit float: reinterpret from i64 via bitcast.
                            "bitcast"
                        } else if llvm_type_width(&dest_ty) < 64 {
                            // narrow integer (i1/i8/i16/i32): truncate from i64.
                            // bitcast requires equal bit-width.
                            "trunc"
                        } else {
                            "bitcast"
                        };
                        self.emit_line(&format!("  {t} = {op} i64 {slot_tmp} to {dest_ty}"));
                    }
                    t
                } else {
                    slot_tmp.clone()
                };
                if is_mutable {
                    self.emit_line(&format!(
                        "  store {dest_ty} {final_name}, ptr %_{}.addr",
                        dest.0
                    ));
                }
            }

            // ----- Cast -----
            RValue::Cast { operand, ty } => {
                self.emit_cast(dest, operand, ty, func, is_mutable)?;
            }

            RValue::Closure {
                func_name,
                captures,
            } => {
                // Closure: uniform env-thunk calling convention for ALL function values.
                // Env layout: [thunk_fn_ptr: i64, cap0: i64, cap1: i64, ...]
                // CallIndirect always loads fn from env[0] and calls thunk(env, user_args...).
                {
                    // Allocate closure env via ARC: [thunk_fn_ptr: i64, cap0: i64, cap1: i64, ...]
                    // Uniform calling convention regardless of capture count.
                    // LEDGER item 7b: a mutating closure gets ONE extra i64
                    // "lock word" slot at the end (offset (1+captures.len())*8),
                    // seeded 0 below and used by `emit_closure_thunks` to
                    // serialize concurrent calls to the SAME shared env --
                    // see `closure_needs_lock`'s doc comment.
                    let needs_lock = self.closure_needs_lock.contains(func_name.as_str());
                    let env_size = (1 + captures.len() + if needs_lock { 1 } else { 0 }) * 8;
                    let env_i64 = self.next_temp();
                    self.emit_line(&format!(
                        "  {env_i64} = call i64 @kryos_arc_alloc_i64(i64 {env_size})"
                    ));
                    let env_ptr = self.next_temp();
                    self.emit_line(&format!("  {env_ptr} = inttoptr i64 {env_i64} to ptr"));
                    // Store thunk pointer at offset 0.
                    let fptr = self.next_temp();
                    self.emit_line(&format!(
                        "  {fptr} = ptrtoint ptr @{func_name}_env to i64"
                    ));
                    self.emit_line(&format!("  store i64 {fptr}, ptr {env_ptr}"));
                    // Store each capture at offset (i+1)*8.
                    // Clone/retain heap-typed captures so the closure owns them
                    // independently of the original local's lifetime.
                    for (i, cap) in captures.iter().enumerate() {
                        let cap_val = self.operand_to_llvm(cap, func);
                        let cap_ptr = self.next_temp();
                        self.emit_line(&format!(
                            "  {cap_ptr} = getelementptr i64, ptr {env_ptr}, i64 {}",
                            i + 1
                        ));

                        let cap_mir_ty = match cap {
                            Operand::Local(id) => func
                                .locals
                                .iter()
                                .find(|l| l.id == *id)
                                .map(|l| l.ty.clone()),
                            _ => None,
                        };

                        match cap_mir_ty.as_ref() {
                            Some(MirType::Str) => {
                                let cloned = self.next_temp();
                                self.emit_line(&format!(
                                    "  {cloned} = call ptr @kryos_string_clone(ptr {cap_val})"
                                ));
                                self.emit_line(&format!("  store ptr {cloned}, ptr {cap_ptr}"));
                            }
                            // An array whose elements the array drop releases
                            // (str, array, map, struct, enum, closure, releasable
                            // tuple): the env owns its own reference to each
                            // element (the capturing scope drops its array and
                            // releases the ones it holds), exactly like the spawn
                            // capture and `let mut b = a`. A bare header clone
                            // left the env reading elements the scope-end drop
                            // had already freed.
                            Some(MirType::Array(elem, _)) if array_dup_kind(elem.as_ref()) != 0 => {
                                let cloned = self.next_temp();
                                let kind = array_dup_kind(elem.as_ref());
                                self.emit_line(&format!(
                                    "  {cloned} = call ptr @kryos_array_dup(ptr {cap_val}, i64 {kind})"
                                ));
                                self.emit_line(&format!("  store ptr {cloned}, ptr {cap_ptr}"));
                            }
                            Some(MirType::Array(_, _)) => {
                                let cloned = self.next_temp();
                                self.emit_line(&format!(
                                    "  {cloned} = call ptr @kryos_array_clone(ptr {cap_val})"
                                ));
                                self.emit_line(&format!("  store ptr {cloned}, ptr {cap_ptr}"));
                            }
                            Some(MirType::Map { .. }) => {
                                let cloned = self.next_temp();
                                self.emit_line(&format!(
                                    "  {cloned} = call i64 @kryos_map_clone(i64 {cap_val})"
                                ));
                                self.emit_line(&format!("  store i64 {cloned}, ptr {cap_ptr}"));
                            }
                            Some(MirType::Function { .. }) | Some(MirType::Shared(_)) => {
                                self.emit_line(&format!(
                                    "  call void @kryos_arc_retain(ptr {cap_val})"
                                ));
                                // cap_val is a ptr -- store as ptr to avoid type mismatch
                                self.emit_line(&format!("  store ptr {cap_val}, ptr {cap_ptr}"));
                            }
                            Some(MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_)) => {
                                // Aggregate capture (struct/enum/tuple by value):
                                // box it into the env slot with kryos_calloc so the
                                // generated closure dropper's kryos_free matches the
                                // allocator. The generic `_` branch below boxes via
                                // coerce_value -> kryos_arc_alloc_i64, whose ARC header
                                // kryos_free then corrupts -> AOT abort at closure
                                // teardown (the Cranelift JIT tolerated it). Mirrors the
                                // enum-payload and array-element aggregate boxing.
                                let cap_actual = self
                                    .actual_type(&cap_val)
                                    .unwrap_or_else(|| "i64".to_string());
                                if cap_actual.starts_with('%') || cap_actual.starts_with('{') {
                                    // For a STRUCT capture specifically, first
                                    // rebuild the in-register value with its
                                    // own heap-owning fields (str/array/map)
                                    // independently cloned -- see
                                    // `clone_struct_heap_fields`'s doc comment.
                                    // Without this, the calloc'd box below is
                                    // only an independent CONTAINER: a
                                    // heap-owning FIELD still shares the same
                                    // underlying block as the outer variable's
                                    // own copy of the struct, so an in-place
                                    // mutation of that field (e.g. `push`,
                                    // which grows an array's buffer in place)
                                    // is visible through both -- an isolation
                                    // leak `mutated_capture_ptr_slot` alone
                                    // does not close. (Enum/Tuple captures
                                    // keep the prior shallow-box behavior --
                                    // out of scope for this fix.)
                                    let boxed_val = if let Some(MirType::Struct(sname)) =
                                        cap_mir_ty.as_ref()
                                    {
                                        self.clone_struct_heap_fields(
                                            &cap_val,
                                            sname,
                                            &cap_actual,
                                        )
                                    } else {
                                        cap_val.clone()
                                    };
                                    let size_ptr = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {size_ptr} = getelementptr {cap_actual}, ptr null, i64 1"
                                    ));
                                    let size_i64 = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {size_i64} = ptrtoint ptr {size_ptr} to i64"
                                    ));
                                    let buf = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {buf} = call ptr @kryos_calloc(i64 1, i64 {size_i64})"
                                    ));
                                    self.emit_line(&format!(
                                        "  store {cap_actual} {boxed_val}, ptr {buf}"
                                    ));
                                    // The env's copy must own the enum payload
                                    // words it shares with the captured value:
                                    // the captured param/local is dropped when
                                    // its frame ends, and an escaping closure
                                    // then read freed payload (AOT double free,
                                    // `return |x| .. sg(v) ..` over an enum
                                    // param with a [str] payload).
                                    match cap_mir_ty.as_ref() {
                                        Some(MirType::Enum(en)) if self.enum_shareable(en) => {
                                            let en = en.clone();
                                            self.emit_enum_share_payload(&buf, &en);
                                        }
                                        Some(MirType::Struct(sn)) => {
                                            let fields = self
                                                .struct_defs
                                                .get(sn)
                                                .cloned()
                                                .unwrap_or_default();
                                            for (fi, (_, ft)) in fields.iter().enumerate() {
                                                if let MirType::Enum(en) = ft {
                                                    if self.enum_shareable(en) {
                                                        let en = en.clone();
                                                        let gep = self.next_temp();
                                                        self.emit_line(&format!(
                                                            "  {gep} = getelementptr {cap_actual}, ptr {buf}, i32 0, i32 {fi}"
                                                        ));
                                                        self.emit_enum_share_payload(&gep, &en);
                                                    }
                                                }
                                                // Nested struct and tuple fields are
                                                // shared too, so the env box owns every
                                                // heap leaf its dropper releases.
                                                if let MirType::Struct(inner) = ft {
                                                    if !self.copy_structs.contains(inner) {
                                                        let inner = inner.clone();
                                                        let gep = self.next_temp();
                                                        self.emit_line(&format!(
                                                            "  {gep} = getelementptr {cap_actual}, ptr {buf}, i32 0, i32 {fi}"
                                                        ));
                                                        self.emit_struct_share(&gep, &inner);
                                                    }
                                                }
                                                if let MirType::Tuple(tes) = ft {
                                                    let tty = self.sig_ty_to_llvm(ft);
                                                    if tty.starts_with('{') {
                                                        let tes = tes.clone();
                                                        let gep = self.next_temp();
                                                        self.emit_line(&format!(
                                                            "  {gep} = getelementptr {cap_actual}, ptr {buf}, i32 0, i32 {fi}"
                                                        ));
                                                        self.emit_tuple_share(&gep, &tty, &tes);
                                                    }
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                    let as_i64 = self.next_temp();
                                    self.emit_line(&format!(
                                        "  {as_i64} = ptrtoint ptr {buf} to i64"
                                    ));
                                    self.emit_line(&format!("  store i64 {as_i64}, ptr {cap_ptr}"));
                                } else {
                                    // Already a boxed handle (i64/ptr): store as i64.
                                    let coerced =
                                        self.coerce_value(&cap_val, &cap_actual, "i64");
                                    self.emit_line(&format!(
                                        "  store i64 {coerced}, ptr {cap_ptr}"
                                    ));
                                }
                            }
                            _ => {
                                // If cap_val is a ptr, coerce to i64; otherwise store as-is.
                                let actual = self
                                    .actual_type(&cap_val)
                                    .unwrap_or_else(|| "i64".to_string());
                                if actual == "i64" {
                                    self.emit_line(&format!(
                                        "  store i64 {cap_val}, ptr {cap_ptr}"
                                    ));
                                } else {
                                    let coerced = self.coerce_value(&cap_val, &actual, "i64");
                                    self.emit_line(&format!(
                                        "  store i64 {coerced}, ptr {cap_ptr}"
                                    ));
                                }
                            }
                        }
                    }

                    // Seed the lock word (LEDGER item 7b) at the slot right
                    // after the last capture -- 0 = unlocked, matching
                    // `kryos_mutex_lock`'s `AtomicBool::new(false)` layout.
                    // Lives inside this SAME env allocation, so it shares the
                    // env's ARC lifetime; no separate alloc/drop needed.
                    if needs_lock {
                        let lock_ptr = self.next_temp();
                        self.emit_line(&format!(
                            "  {lock_ptr} = getelementptr i64, ptr {env_ptr}, i64 {}",
                            1 + captures.len()
                        ));
                        self.emit_line(&format!("  store i64 0, ptr {lock_ptr}"));
                    }

                    // Register dropper so captured heap values are freed when
                    // the closure's ARC ref count reaches zero.
                    let dropper_name = format!("{func_name}_drop");
                    let has_dropper = self
                        .closure_cap_types
                        .get(func_name.as_str())
                        .map(|cts| {
                            cts.iter().any(|ct| {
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
                            })
                        })
                        .unwrap_or(false);
                    if has_dropper {
                        self.emit_line(&format!(
                            "  call void @kryos_arc_set_drop(ptr {env_ptr}, ptr @{dropper_name})"
                        ));
                    }

                    if dest_ty == "ptr" {
                        // Dest expects ptr -- use env_ptr directly.
                        if is_mutable {
                            self.emit_line(&format!(
                                "  store ptr {env_ptr}, ptr %_{}.addr",
                                dest.0
                            ));
                        } else {
                            self.emit_line(&format!(
                                "  %_{} = getelementptr i8, ptr {env_ptr}, i64 0",
                                dest.0
                            ));
                        }
                    } else {
                        let env_int = self.next_temp();
                        self.emit_line(&format!("  {env_int} = ptrtoint ptr {env_ptr} to i64"));
                        if is_mutable {
                            self.emit_line(&format!(
                                "  store i64 {env_int}, ptr %_{}.addr",
                                dest.0
                            ));
                        } else {
                            self.emit_line(&format!("  %_{} = add i64 {env_int}, 0", dest.0));
                        }
                    }
                }
            }

            RValue::Map(entries) => {
                // Create map via runtime, then insert each key-value pair.
                let map_handle = self.next_temp();
                self.emit_line(&format!("  {map_handle} = call i64 @kryos_map_new()"));
                for (k, v) in entries {
                    let key_val = self.operand_to_llvm(k, func);
                    let key_ty = self.operand_type(k, func);
                    let val_val = self.operand_to_llvm(v, func);
                    let val_ty = self.operand_type(v, func);
                    let key_i64 = self.coerce_value(&key_val, &key_ty, "i64");
                    // A struct/enum VALUE is boxed (kryos_arc_alloc_i64), as
                    // `m[k] = v` boxes it: the aggregate->i64 coercion took
                    // the first FIELD, so `{"a": P { .. }}` stored a string
                    // pointer as the struct box (AOT segfault on any read).
                    let val_i64 = if val_ty.starts_with('{') || val_ty.starts_with('%') {
                        let size_ptr = self.next_temp();
                        self.emit_line(&format!("  {size_ptr} = getelementptr {val_ty}, ptr null, i32 1"));
                        let size_i64 = self.next_temp();
                        self.emit_line(&format!("  {size_i64} = ptrtoint ptr {size_ptr} to i64"));
                        let heap_i64 = self.next_temp();
                        self.emit_line(&format!("  {heap_i64} = call i64 @kryos_arc_alloc_i64(i64 {size_i64})"));
                        let heap_ptr = self.next_temp();
                        self.emit_line(&format!("  {heap_ptr} = inttoptr i64 {heap_i64} to ptr"));
                        self.emit_line(&format!("  store {val_ty} {val_val}, ptr {heap_ptr}"));
                        heap_i64
                    } else {
                        self.coerce_value(&val_val, &val_ty, "i64")
                    };
                    // Use string-aware insert for string keys (content hashing).
                    let is_string_key = Self::operand_is_string(k, func);
                    let insert_fn = if is_string_key {
                        "kryos_map_insert_str"
                    } else {
                        "kryos_map_insert"
                    };
                    self.emit_line(&format!(
                        "  call void @{insert_fn}(i64 {map_handle}, i64 {key_i64}, i64 {val_i64})"
                    ));
                }
                if is_mutable {
                    self.emit_line(&format!("  store i64 {map_handle}, ptr %_{}.addr", dest.0));
                } else {
                    let name = format!("%_{}", dest.0);
                    self.emit_identity_copy(&name, "i64", &map_handle);
                }
            }

            RValue::Range {
                start,
                end,
                inclusive,
            } => {
                // Range layout: { i64 start, i64 end, i64 inclusive } - alloca 3 x i64.
                let range_ptr = self.next_temp();
                self.emit_line(&format!("  {range_ptr} = alloca [3 x i64]"));
                // Store start.
                let start_val = match start {
                    Some(op) => self.operand_to_llvm(op, func),
                    None => "0".to_string(),
                };
                let start_ptr = self.next_temp();
                self.emit_line(&format!(
                    "  {start_ptr} = getelementptr i64, ptr {range_ptr}, i64 0"
                ));
                self.emit_line(&format!("  store i64 {start_val}, ptr {start_ptr}"));
                // Store end.
                let end_val = match end {
                    Some(op) => self.operand_to_llvm(op, func),
                    None => format!("{}", i64::MAX),
                };
                let end_ptr = self.next_temp();
                self.emit_line(&format!(
                    "  {end_ptr} = getelementptr i64, ptr {range_ptr}, i64 1"
                ));
                self.emit_line(&format!("  store i64 {end_val}, ptr {end_ptr}"));
                // Store inclusive flag.
                let incl_ptr = self.next_temp();
                self.emit_line(&format!(
                    "  {incl_ptr} = getelementptr i64, ptr {range_ptr}, i64 2"
                ));
                self.emit_line(&format!(
                    "  store i64 {}, ptr {incl_ptr}",
                    *inclusive as i64
                ));
                // Assign pointer to dest.
                if dest_ty == "ptr" {
                    if is_mutable {
                        self.emit_line(&format!("  store ptr {range_ptr}, ptr %_{}.addr", dest.0));
                    } else {
                        self.emit_line(&format!(
                            "  %_{} = getelementptr i8, ptr {range_ptr}, i64 0",
                            dest.0
                        ));
                    }
                } else {
                    let ptr_val = self.next_temp();
                    self.emit_line(&format!("  {ptr_val} = ptrtoint ptr {range_ptr} to i64"));
                    if is_mutable {
                        self.emit_line(&format!("  store i64 {ptr_val}, ptr %_{}.addr", dest.0));
                    } else {
                        self.emit_line(&format!("  %_{} = add i64 {ptr_val}, 0", dest.0));
                    }
                }
            }

            RValue::AddrOf { local, mutable: _ } => {
                // Take the address of a local.
                // If the local is mutable (has an alloca), use its alloca address.
                // Otherwise, create a temp alloca, store the value, return address.
                if self.mutable_locals.contains(&local.0) {
                    // The alloca already exists as %_N.addr - return its pointer.
                    if dest_ty == "ptr" {
                        if is_mutable {
                            self.emit_line(&format!(
                                "  store ptr %_{}.addr, ptr %_{}.addr",
                                local.0, dest.0
                            ));
                        } else {
                            self.emit_line(&format!(
                                "  %_{} = getelementptr i8, ptr %_{}.addr, i64 0",
                                dest.0, local.0
                            ));
                        }
                    } else {
                        let addr_tmp = self.next_temp();
                        self.emit_line(&format!(
                            "  {addr_tmp} = ptrtoint ptr %_{}.addr to i64",
                            local.0
                        ));
                        if is_mutable {
                            self.emit_line(&format!(
                                "  store i64 {addr_tmp}, ptr %_{}.addr",
                                dest.0
                            ));
                        } else {
                            self.emit_line(&format!("  %_{} = add i64 {addr_tmp}, 0", dest.0));
                        }
                    }
                } else {
                    // Create a temporary alloca for the value.
                    let local_ty = self
                        .local_types
                        .get(&local.0)
                        .cloned()
                        .unwrap_or_else(|| "i64".to_string());
                    let alloca_tmp = self.next_temp();
                    self.emit_line(&format!("  {alloca_tmp} = alloca {local_ty}"));
                    self.emit_line(&format!(
                        "  store {local_ty} %_{}, ptr {alloca_tmp}",
                        local.0
                    ));
                    if dest_ty == "ptr" {
                        if is_mutable {
                            self.emit_line(&format!(
                                "  store ptr {alloca_tmp}, ptr %_{}.addr",
                                dest.0
                            ));
                        } else {
                            self.emit_line(&format!(
                                "  %_{} = getelementptr i8, ptr {alloca_tmp}, i64 0",
                                dest.0
                            ));
                        }
                    } else {
                        let addr_tmp = self.next_temp();
                        self.emit_line(&format!("  {addr_tmp} = ptrtoint ptr {alloca_tmp} to i64"));
                        if is_mutable {
                            self.emit_line(&format!(
                                "  store i64 {addr_tmp}, ptr %_{}.addr",
                                dest.0
                            ));
                        } else {
                            self.emit_line(&format!("  %_{} = add i64 {addr_tmp}, 0", dest.0));
                        }
                    }
                }
            }

            RValue::Deref { operand } => {
                // Load from a reference/pointer.
                let ptr_val = self.operand_to_llvm(operand, func);
                let ptr_ty = self.operand_type(operand, func);
                // Coerce to ptr if not already. If the MIR type is unknown/void,
                // the operand value (e.g. from kryos_arc_alloc) is already a ptr,
                // so use it directly rather than emitting `inttoptr void ...`.
                let real_ptr = if ptr_ty == "ptr" || ptr_ty == "void" {
                    ptr_val
                } else {
                    let tmp = self.next_temp();
                    self.emit_line(&format!("  {tmp} = inttoptr {ptr_ty} {ptr_val} to ptr"));
                    tmp
                };
                let load_tmp = self.next_temp();
                self.emit_line(&format!("  {load_tmp} = load {dest_ty}, ptr {real_ptr}"));
                if is_mutable {
                    self.emit_line(&format!(
                        "  store {dest_ty} {load_tmp}, ptr %_{}.addr",
                        dest.0
                    ));
                } else {
                    let name = format!("%_{}", dest.0);
                    self.emit_identity_copy(&name, &dest_ty, &load_tmp);
                }
            }

            RValue::Comptime(inner) => {
                // Comptime: lower the inner RValue directly (const-eval at MIR level).
                self.emit_assign(dest, inner, func)?;
            }

            RValue::MakeTraitObject {
                value,
                concrete_type,
                trait_name,
                owns_data,
            } => {
                // Materialize a fat pointer:
                // [data: i64, drop_fn: i64, fn_ptr_0: i64, fn_ptr_1: i64, ...]
                // Allocated via the ARC runtime so the trait object survives
                // the current scope and is freed when its refcount drops.
                //
                // `owns` = the trait object takes its OWN owner of the data
                // (a retain of each heap leaf of the heap copy, or of the
                // struct box), and its drop slot holds the struct's
                // `__kryos_drop_<T>` helper, which the ARC drop hook
                // (`kryos_dyn_drop`) runs at the last release of the box.
                let owns = *owns_data
                    && concrete_type != "Map"
                    && self.struct_defs.contains_key(concrete_type.as_str())
                    && !self.copy_structs.contains(concrete_type.as_str());
                let data_val = self.operand_to_llvm(value, func);
                let val_ty = self.operand_type(value, func);

                // For aggregate (struct/tuple) self values, spill to a heap
                // slot and store the pointer's integer representation.  The
                // matching `{method}_dyn` thunk loads via inttoptr and forwards
                // by `byval` to the underlying method.
                let is_aggregate =
                    val_ty.starts_with('%') || val_ty.starts_with('{');
                let data_i64 = if is_aggregate {
                    // Compute size: use sizeof via a GEP trick.
                    let size_tmp = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_tmp} = getelementptr {val_ty}, ptr null, i64 1"
                    ));
                    let size_int = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_int} = ptrtoint ptr {size_tmp} to i64"
                    ));
                    let slot_i64 = self.next_temp();
                    let slot_ptr = self.next_temp();
                    if owns {
                        // A kryos_calloc box, so `__kryos_drop_<T>` (which
                        // checks the owner count and frees the box) can
                        // release it.
                        self.emit_line(&format!(
                            "  {slot_ptr} = call ptr @kryos_calloc(i64 1, i64 {size_int})"
                        ));
                        self.emit_line(&format!(
                            "  {slot_i64} = ptrtoint ptr {slot_ptr} to i64"
                        ));
                    } else {
                        self.emit_line(&format!(
                            "  {slot_i64} = call i64 @kryos_arc_alloc_i64(i64 {size_int})"
                        ));
                        self.emit_line(&format!(
                            "  {slot_ptr} = inttoptr i64 {slot_i64} to ptr"
                        ));
                    }
                    self.emit_line(&format!(
                        "  store {val_ty} {data_val}, ptr {slot_ptr}"
                    ));
                    if owns {
                        // The shallow copy shares every heap leaf with the
                        // source: one more reference on each.
                        self.emit_struct_share(&slot_ptr, concrete_type);
                    }
                    slot_i64
                } else {
                    let d = self.coerce_value(&data_val, &val_ty, "i64");
                    if owns {
                        // Boxed struct: one more owner of the box.
                        let p = self.coerce_value(&data_val, &val_ty, "ptr");
                        self.emit_line(&format!("  call ptr @kryos_struct_retain(ptr {p})"));
                    }
                    d
                };

                let vtable_key = (concrete_type.clone(), trait_name.clone());
                let mut method_names = self
                    .trait_vtables
                    .get(&vtable_key)
                    .cloned()
                    .unwrap_or_default();
                // A monomorphized generic struct (`Wrap___i64`) uses the vtable
                // registered under its BASE name (`Wrap`) -- `impl<T> Trait for
                // Wrap<T>` registers once under the generic base. Retry under the
                // demangled base so the fat-pointer function slots are
                // initialized (else an uninitialized fn pointer -> SIGSEGV).
                // 1.4.1 round 20: not `split("___")` (`Bx____i64` is `Bx_<i64>`,
                // not `Bx`); more than one candidate base is a compile error.
                if method_names.is_empty() {
                    let bases: Vec<String> = self
                        .trait_vtables
                        .keys()
                        .filter(|(b, t)| t == trait_name && concrete_type.starts_with(&format!("{b}___")))
                        .map(|(b, _)| b.clone())
                        .collect();
                    if bases.len() > 1 {
                        return Err(CodegenError::UnsupportedOperation(format!(
                            "no vtable for `{concrete_type}` as `dyn {trait_name}`, and its name reads as an instance of more than one generic type"
                        )));
                    }
                    if let Some(base) = bases.first() {
                        {
                            method_names = self
                                .trait_vtables
                                .get(&(base.clone(), trait_name.clone()))
                                .cloned()
                                .unwrap_or_default();
                        }
                    }
                }
                let num_methods = method_names.len().max(1);
                let alloc_size = 16 + 8 * num_methods;

                let fat_i64 = self.next_temp();
                self.emit_line(&format!(
                    "  {fat_i64} = call i64 @kryos_arc_alloc_i64(i64 {alloc_size})"
                ));
                let fat_ptr = self.next_temp();
                self.emit_line(&format!("  {fat_ptr} = inttoptr i64 {fat_i64} to ptr"));
                // Store data at offset 0.
                self.emit_line(&format!("  store i64 {data_i64}, ptr {fat_ptr}"));
                // Drop helper of the data at offset 8 (0 = does not own it).
                let drop_slot = self.next_temp();
                self.emit_line(&format!(
                    "  {drop_slot} = getelementptr i64, ptr {fat_ptr}, i64 1"
                ));
                if owns {
                    let drop_int = self.next_temp();
                    self.emit_line(&format!(
                        "  {drop_int} = ptrtoint ptr @__kryos_drop_{concrete_type} to i64"
                    ));
                    self.emit_line(&format!("  store i64 {drop_int}, ptr {drop_slot}"));
                    let hook = self.next_temp();
                    self.emit_line(&format!(
                        "  {hook} = ptrtoint ptr @kryos_dyn_drop to i64"
                    ));
                    self.emit_line(&format!(
                        "  call void @kryos_arc_set_drop_i64(i64 {fat_i64}, i64 {hook})"
                    ));
                } else {
                    self.emit_line(&format!("  store i64 0, ptr {drop_slot}"));
                }
                // Store each method dyn-thunk pointer at offset (i+2)*8.
                // The dyn-thunk accepts uniform `(i64 self, i64 args...) -> i64`
                // and forwards to the real method (handling byval/sret).
                for (i, method_name) in method_names.iter().enumerate() {
                    let slot = self.next_temp();
                    self.emit_line(&format!(
                        "  {slot} = getelementptr i64, ptr {fat_ptr}, i64 {}",
                        i + 2
                    ));
                    let fn_int = self.next_temp();
                    self.emit_line(&format!(
                        "  {fn_int} = ptrtoint ptr @{method_name}_dyn to i64"
                    ));
                    self.emit_line(&format!("  store i64 {fn_int}, ptr {slot}"));
                }

                // Coerce fat_ptr to dest_ty (typically ptr).
                let coerced = self.coerce_value(&fat_ptr, "ptr", &dest_ty);
                if is_mutable {
                    self.emit_line(&format!(
                        "  store {dest_ty} {coerced}, ptr %_{}.addr",
                        dest.0
                    ));
                } else {
                    let name = format!("%_{}", dest.0);
                    self.emit_identity_copy(&name, &dest_ty, &coerced);
                }
            }

            RValue::VtableCall {
                object,
                method_index,
                args,
                return_ty,
            } => {
                // Dynamic dispatch: load self/data from fat[0], fn_ptr from
                // fat[1+method_index], then call fn_ptr(self, args...).
                let obj_raw = self.operand_to_llvm(object, func);
                let obj_ty = self.operand_type(object, func);
                // Treat the trait object as a pointer to the fat pointer.
                let fat_ptr = if obj_ty == "ptr" {
                    obj_raw
                } else {
                    self.coerce_value(&obj_raw, &obj_ty, "ptr")
                };

                // Load data (self) at offset 0.
                let data_val = self.next_temp();
                self.emit_line(&format!("  {data_val} = load i64, ptr {fat_ptr}"));

                // Load fn_ptr at offset (2 + method_index)*8 (slot 1 is the
                // data drop helper).
                let fn_slot = self.next_temp();
                self.emit_line(&format!(
                    "  {fn_slot} = getelementptr i64, ptr {fat_ptr}, i64 {}",
                    method_index + 2
                ));
                let fn_i64 = self.next_temp();
                self.emit_line(&format!("  {fn_i64} = load i64, ptr {fn_slot}"));
                let fn_ptr = self.next_temp();
                self.emit_line(&format!("  {fn_ptr} = inttoptr i64 {fn_i64} to ptr"));

                // Build argument list: [self (i64), args (i64)...].
                let mut arg_vals: Vec<String> = Vec::with_capacity(1 + args.len());
                arg_vals.push(data_val.clone());
                for a in args {
                    let av = self.operand_to_llvm(a, func);
                    let aty = self.operand_type(a, func);
                    let coerced = self.coerce_value(&av, &aty, "i64");
                    arg_vals.push(coerced);
                }
                let arg_list = arg_vals
                    .iter()
                    .map(|v| format!("i64 {v}"))
                    .collect::<Vec<_>>()
                    .join(", ");

                let is_void = matches!(return_ty, MirType::Void);
                if is_void {
                    self.emit_line(&format!("  call void {fn_ptr}({arg_list})"));
                    // No value to bind; if dest is mutable, leave as-is.
                } else {
                    let raw = self.next_temp();
                    self.emit_line(&format!(
                        "  {raw} = call i64 {fn_ptr}({arg_list})"
                    ));
                    let coerced = self.coerce_value(&raw, "i64", &dest_ty);
                    if is_mutable {
                        self.emit_line(&format!(
                            "  store {dest_ty} {coerced}, ptr %_{}.addr",
                            dest.0
                        ));
                    } else if dest_ty == "ptr" {
                        self.emit_line(&format!(
                            "  %_{} = getelementptr i8, ptr {coerced}, i64 0",
                            dest.0
                        ));
                    } else if dest_ty == "double" || dest_ty == "float" {
                        self.emit_line(&format!(
                            "  %_{} = fadd {dest_ty} {coerced}, -0.0",
                            dest.0
                        ));
                    } else if dest_ty == "void" {
                        // dest already void - nothing to bind.
                    } else {
                        self.emit_line(&format!(
                            "  %_{} = add {dest_ty} {coerced}, 0",
                            dest.0
                        ));
                    }
                }
            }

            RValue::StringConcat(parts) => {
                // Chain kryos_string_concat calls: fold left across all parts.
                //
                // Every operand passed to @kryos_string_concat must be a `ptr`. A
                // string-typed local that was loaded from an i64-shaped alloca
                // (the common case for mutable string locals - see test_string_clobber)
                // arrives here as an i64 SSA value and must be `inttoptr`-cast first.
                // Without the cast, clang rejects the IR with
                //   "'%tN' defined with type 'i64' but expected 'ptr'"
                let load_part_as_ptr = |this: &mut Self, op: &Operand| -> String {
                    let val = this.operand_to_llvm(op, func);
                    let ty = this.operand_type(op, func);
                    // Non-string parts (bool / float / numeric int) used inside
                    // an interpolated string `"x={v}"` must be stringified before
                    // they can flow into kryos_string_concat. Without this, an i1
                    // (or double) is naively cast to ptr and clang rejects the
                    // call: "'%_N' defined with type 'i1' but expected 'ptr'".
                    if ty == "i1" {
                        let ext = this.next_temp();
                        this.emit_line(&format!("  {ext} = zext i1 {val} to i64"));
                        let h = this.next_temp();
                        this.emit_line(&format!(
                            "  {h} = call i64 @kryos_bool_to_string(i64 {ext})"
                        ));
                        let p = this.next_temp();
                        this.emit_line(&format!("  {p} = inttoptr i64 {h} to ptr"));
                        return p;
                    }
                    if ty == "double" || ty == "float" {
                        let coerced = if ty == "float" {
                            let t = this.next_temp();
                            this.emit_line(&format!("  {t} = fpext float {val} to double"));
                            t
                        } else {
                            val.clone()
                        };
                        let h = this.next_temp();
                        this.emit_line(&format!(
                            "  {h} = call i64 @kryos_f64_to_string(double {coerced})"
                        ));
                        let p = this.next_temp();
                        this.emit_line(&format!("  {p} = inttoptr i64 {h} to ptr"));
                        return p;
                    }
                    if ty == "i64"
                        || ty == "i32"
                        || ty == "i16"
                        || ty == "i8"
                    {
                        // Unsigned values ZERO-extend and use the unsigned
                        // formatter, else an interpolated `"{m}"` for u8 255
                        // printed -1 (AOT) -- mirrors the println(u8) path.
                        let is_unsigned = Self::operand_is_unsigned(op, func);
                        let widened = this.coerce_value_ext(&val, &ty, "i64", is_unsigned);
                        let fmt_fn = if is_unsigned {
                            "kryos_u64_to_string"
                        } else {
                            "kryos_i64_to_string"
                        };
                        let h = this.next_temp();
                        this.emit_line(&format!("  {h} = call i64 @{fmt_fn}(i64 {widened})"));
                        let p = this.next_temp();
                        this.emit_line(&format!("  {p} = inttoptr i64 {h} to ptr"));
                        return p;
                    }
                    this.coerce_value(&val, &ty, "ptr")
                };

                if parts.is_empty() {
                    if is_mutable {
                        self.emit_line(&format!("  store ptr null, ptr %_{}.addr", dest.0));
                    } else {
                        self.emit_line(&format!("  %_{} = inttoptr i64 0 to ptr", dest.0));
                    }
                } else if parts.len() == 1 {
                    // A single STR part (`"{s.name}"`) is the operand's own
                    // handle, but the concat result is an owned temp with its
                    // own drop: give it its own reference, or the string is
                    // freed twice (the operand's drop and the result's).
                    let str_part = !matches!(
                        self.operand_type(&parts[0], func).as_str(),
                        "i1" | "double" | "float" | "i64" | "i32" | "i16" | "i8"
                    );
                    let val = load_part_as_ptr(self, &parts[0]);
                    if str_part {
                        self.emit_line(&format!("  call ptr @kryos_string_retain(ptr {val})"));
                    }
                    if is_mutable {
                        self.emit_line(&format!("  store ptr {val}, ptr %_{}.addr", dest.0));
                    } else {
                        // Copy the pointer value to the dest.
                        self.emit_line(&format!(
                            "  %_{} = getelementptr i8, ptr {val}, i64 0",
                            dest.0
                        ));
                    }
                } else {
                    // Fold: acc = concat(parts[0], parts[1]), acc = concat(acc, parts[2]), ...
                    // A number/bool part is formatted into a FRESH string only
                    // this concat sees (`"nm{i}"`); free it once copied in.
                    // Unfreed, every interpolated number leaked its text
                    // (~64B: 100MB per 1.6M evaluations).
                    let fresh = |this: &Self, op: &Operand| {
                        matches!(
                            this.operand_type(op, func).as_str(),
                            "i1" | "double" | "float" | "i64" | "i32" | "i16" | "i8"
                        )
                    };
                    let fresh0 = fresh(self, &parts[0]);
                    let fresh1 = fresh(self, &parts[1]);
                    let first = load_part_as_ptr(self, &parts[0]);
                    let second = load_part_as_ptr(self, &parts[1]);
                    let mut acc = self.next_temp();
                    self.emit_line(&format!(
                        "  {acc} = call ptr @kryos_string_concat(ptr {first}, ptr {second})"
                    ));
                    if fresh0 {
                        self.emit_line(&format!("  call void @kryos_string_free(ptr {first})"));
                    }
                    if fresh1 {
                        self.emit_line(&format!("  call void @kryos_string_free(ptr {second})"));
                    }
                    for part in &parts[2..] {
                        let fresh_part = fresh(self, part);
                        let next_val = load_part_as_ptr(self, part);
                        let next_acc = self.next_temp();
                        self.emit_line(&format!(
                            "  {next_acc} = call ptr @kryos_string_concat(ptr {acc}, ptr {next_val})"
                        ));
                        // Free the intermediate concat result that was just replaced.
                        self.emit_line(&format!("  call void @kryos_string_free(ptr {acc})"));
                        if fresh_part {
                            self.emit_line(&format!("  call void @kryos_string_free(ptr {next_val})"));
                        }
                        acc = next_acc;
                    }
                    if is_mutable {
                        self.emit_line(&format!("  store ptr {acc}, ptr %_{}.addr", dest.0));
                    } else {
                        self.emit_line(&format!(
                            "  %_{} = getelementptr i8, ptr {acc}, i64 0",
                            dest.0
                        ));
                    }
                }
            }
        }

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Binary operations
    // -----------------------------------------------------------------------

    /// Resolve the field index for a struct field access. Returns the 0-based
    /// index of `field` within the struct type of `object`.
    ///
    /// Falls back to index 0 with a warning if the struct or field cannot be
    /// resolved - this indicates a gap in the type checker or MIR lowering that
    /// should be investigated.
    /// The struct type name backing `object`, if it is a struct-typed local.
    fn resolve_struct_name(&self, object: &Operand, func: &MirFunction) -> Option<String> {
        if let Operand::Local(id) = object {
            func.locals.iter().find(|l| l.id == *id).and_then(|l| match &l.ty {
                MirType::Struct(name) => Some(name.clone()),
                // Ptr(Struct(name)): box pointer to a named struct (e.g. array element).
                MirType::Ptr(inner) => match inner.as_ref() {
                    MirType::Struct(name) => Some(name.clone()),
                    _ => None,
                },
                _ => None,
            })
        } else {
            None
        }
    }

    fn resolve_field_index(&self, object: &Operand, field: &str, func: &MirFunction) -> usize {
        // Numeric field names are tuple element indices (from tuple destructuring).
        if let Ok(idx) = field.parse::<usize>() {
            return idx;
        }

        // Determine the struct type name from the operand.
        let struct_name = match object {
            Operand::Local(id) => {
                func.locals
                    .iter()
                    .find(|l| l.id == *id)
                    .and_then(|l| match &l.ty {
                        MirType::Struct(name) => Some(name.clone()),
                        // Ptr(Struct(name)): box pointer to a named struct.
                        MirType::Ptr(inner) => match inner.as_ref() {
                            MirType::Struct(name) => Some(name.clone()),
                            _ => None,
                        },
                        _ => None,
                    })
            }
            _ => None,
        };

        if let Some(ref name) = struct_name {
            if let Some(fields) = self.struct_defs.get(name) {
                for (i, (fname, _)) in fields.iter().enumerate() {
                    if fname == field {
                        return i;
                    }
                }
                // Field not found in known struct - emit a warning.
                eprintln!(
                    "warning: LLVM codegen: field `{}` not found in struct `{}` (known fields: {:?}) - defaulting to index 0",
                    field,
                    name,
                    fields.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>()
                );
            } else {
                // Struct definition not registered - emit a warning.
                eprintln!(
                    "warning: LLVM codegen: struct `{}` not found in struct_defs - defaulting to index 0 for field `{}`",
                    name, field
                );
            }
        } else {
            // Could not determine struct type from operand - emit a warning.
            eprintln!(
                "warning: LLVM codegen: could not determine struct type for field access `.{}` - defaulting to index 0",
                field
            );
        }
        0 // Fallback - should not be reached in well-typed programs.
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_binop(
        &mut self,
        dest: LocalId,
        op: MirBinOp,
        left: &str,
        right: &str,
        ty: &str,
        is_float: bool,
        is_unsigned: bool,
    ) -> Result<(), CodegenError> {
        let name = format!("%_{}", dest.0);
        self.emit_binop_to(&name, op, left, right, ty, is_float, is_unsigned)
    }

    /// Emit a binary op to a named target (used for both direct SSA and mutable temp names).
    #[allow(clippy::too_many_arguments)]
    fn emit_binop_to(
        &mut self,
        target: &str,
        op: MirBinOp,
        left: &str,
        right: &str,
        ty: &str,
        is_float: bool,
        is_unsigned: bool,
    ) -> Result<(), CodegenError> {
        // Operands whose tracked SSA type differs from the op's chosen type
        // (e.g. an i16 local compared against an i64 literal - the emitter
        // picks i64 but the load produced i16) must be coerced first or
        // clang rejects the module. coerce_value no-ops when types agree;
        // signed narrows sign-extend, matching Cranelift's i64 slots.
        let left_owned;
        let mut left = left;
        if let Some(actual) = self.actual_type(left) {
            if actual != ty && !is_float {
                left_owned = self.coerce_value(left, &actual, ty);
                left = &left_owned;
            }
        }
        let right_owned;
        let mut right = right;
        if let Some(actual) = self.actual_type(right) {
            if actual != ty && !is_float {
                right_owned = self.coerce_value(right, &actual, ty);
                right = &right_owned;
            }
        }
        // Runtime guard for integer division/modulo. A bare sdiv/srem is
        // undefined behaviour under LLVM on a zero divisor AND on `MIN / -1`
        // (unrepresentable quotient) - the latter raised a hardware exception
        // with no diagnostic on both backends. Call the same runtime check
        // the JIT uses, which panics with "integer division by zero" /
        // "integer division overflow".
        if !is_float && matches!(op, MirBinOp::Div | MirBinOp::Mod) {
            let bits: Option<i64> = match ty {
                "i64" => Some(64),
                "i8" => Some(8),
                "i16" => Some(16),
                "i32" => Some(32),
                // i128 / other widths are rare; skip rather than emit invalid IR.
                _ => None,
            };
            if let Some(bits) = bits {
                // Unsigned ints ZERO-extend to i64 for the check; signed
                // sign-extend. Unsigned division has only the zero-divisor
                // trap (no MIN/-1 overflow), so use the zero-only guard - 
                // the signed guard would falsely trap legitimate unsigned
                // divisions whose bit patterns look like MIN / -1.
                let ext = if is_unsigned { "zext" } else { "sext" };
                let widen = |this: &mut Self, v: &str| -> String {
                    if ty == "i64" {
                        v.to_string()
                    } else {
                        let w = this.next_temp();
                        this.emit_line(&format!("  {w} = {ext} {ty} {v} to i64"));
                        w
                    }
                };
                if is_unsigned {
                    let d = widen(self, right);
                    self.emit_line(&format!("  call void @kryos_check_div_zero_i64(i64 {d})"));
                } else {
                    let a = widen(self, left);
                    let d = widen(self, right);
                    self.emit_line(&format!(
                        "  call void @kryos_check_sdiv_i64(i64 {a}, i64 {d}, i64 {bits})"
                    ));
                }
            }
        }
        // Mask the shift amount to the operand width, matching the Cranelift
        // JIT (which masks like x86 hardware). LLVM's raw shl/lshr/ashr yield
        // POISON for a shift >= bit width, so `1024 >> 66` produced garbage on
        // AOT while the JIT gave 256 - a silent AOT/JIT divergence (backlog
        // #100/#108/#120).
        let pending = self.pending_arith.take();
        if !is_float
            && matches!(ty, "i8" | "i16" | "i32" | "i64")
            && matches!(op, MirBinOp::Add | MirBinOp::Sub | MirBinOp::Mul | MirBinOp::Shl | MirBinOp::Shr)
        {
            return self.emit_checked_int_op(target, op, left, right, ty, is_unsigned, pending);
        }
        let right_owned2;
        if matches!(op, MirBinOp::Shl | MirBinOp::Shr) {
            let mask: i64 = match ty {
                "i8" => 7,
                "i16" => 15,
                "i32" => 31,
                "i128" => 127,
                _ => 63,
            };
            let masked = self.next_temp();
            self.emit_line(&format!("  {masked} = and {ty} {right}, {mask}"));
            right_owned2 = masked;
            right = &right_owned2;
        }
        let line = match op {
            MirBinOp::Add if is_float => format!("  {target} = fadd {ty} {left}, {right}"),
            MirBinOp::Add => format!("  {target} = add {ty} {left}, {right}"),
            MirBinOp::Sub if is_float => format!("  {target} = fsub {ty} {left}, {right}"),
            MirBinOp::Sub => format!("  {target} = sub {ty} {left}, {right}"),
            MirBinOp::Mul if is_float => format!("  {target} = fmul {ty} {left}, {right}"),
            MirBinOp::Mul => format!("  {target} = mul {ty} {left}, {right}"),
            MirBinOp::Div if is_float => format!("  {target} = fdiv {ty} {left}, {right}"),
            MirBinOp::Div if is_unsigned => format!("  {target} = udiv {ty} {left}, {right}"),
            MirBinOp::Div => format!("  {target} = sdiv {ty} {left}, {right}"),
            MirBinOp::Mod if is_float => format!("  {target} = frem {ty} {left}, {right}"),
            MirBinOp::Mod if is_unsigned => format!("  {target} = urem {ty} {left}, {right}"),
            MirBinOp::Mod => format!("  {target} = srem {ty} {left}, {right}"),
            MirBinOp::Pow if is_float => {
                format!("  {target} = call {ty} @llvm.pow.f64({ty} {left}, {ty} {right})")
            }
            MirBinOp::Pow => {
                format!("  {target} = call {ty} @kryos_ipow({ty} {left}, {ty} {right})")
            }
            MirBinOp::Eq if is_float => format!("  {target} = fcmp oeq {ty} {left}, {right}"),
            MirBinOp::Eq => format!("  {target} = icmp eq {ty} {left}, {right}"),
            // UNordered-ne: `!=` must be the negation of `==`, so NaN != x
            // (incl. NaN != NaN) is TRUE - IEEE 754, Rust, and the Cranelift
            // JIT all agree; `fcmp one` returned false for any NaN operand.
            MirBinOp::Neq if is_float => format!("  {target} = fcmp une {ty} {left}, {right}"),
            MirBinOp::Neq => format!("  {target} = icmp ne {ty} {left}, {right}"),
            MirBinOp::Lt if is_float => format!("  {target} = fcmp olt {ty} {left}, {right}"),
            MirBinOp::Lt if is_unsigned => format!("  {target} = icmp ult {ty} {left}, {right}"),
            MirBinOp::Lt => format!("  {target} = icmp slt {ty} {left}, {right}"),
            MirBinOp::Gt if is_float => format!("  {target} = fcmp ogt {ty} {left}, {right}"),
            MirBinOp::Gt if is_unsigned => format!("  {target} = icmp ugt {ty} {left}, {right}"),
            MirBinOp::Gt => format!("  {target} = icmp sgt {ty} {left}, {right}"),
            MirBinOp::LtEq if is_float => format!("  {target} = fcmp ole {ty} {left}, {right}"),
            MirBinOp::LtEq if is_unsigned => format!("  {target} = icmp ule {ty} {left}, {right}"),
            MirBinOp::LtEq => format!("  {target} = icmp sle {ty} {left}, {right}"),
            MirBinOp::GtEq if is_float => format!("  {target} = fcmp oge {ty} {left}, {right}"),
            MirBinOp::GtEq if is_unsigned => format!("  {target} = icmp uge {ty} {left}, {right}"),
            MirBinOp::GtEq => format!("  {target} = icmp sge {ty} {left}, {right}"),
            MirBinOp::And | MirBinOp::BitAnd => format!("  {target} = and {ty} {left}, {right}"),
            MirBinOp::Or | MirBinOp::BitOr => format!("  {target} = or {ty} {left}, {right}"),
            MirBinOp::BitXor => format!("  {target} = xor {ty} {left}, {right}"),
            MirBinOp::Shl => format!("  {target} = shl {ty} {left}, {right}"),
            // Logical (zero-fill) shift-right for unsigned; arithmetic
            // (sign-extending) for signed. `ashr` on a u64 corrupts the top.
            MirBinOp::Shr if is_unsigned => format!("  {target} = lshr {ty} {left}, {right}"),
            MirBinOp::Shr => format!("  {target} = ashr {ty} {left}, {right}"),
        };

        self.emit_line(&line);
        // Comparisons produce i1, not the operand type. Track it so later
        // reads of the value (stored bool locals used with `not`/`or`)
        // coerce correctly instead of emitting `icmp ne i64` on an i1.
        if matches!(
            op,
            MirBinOp::Eq
                | MirBinOp::Neq
                | MirBinOp::Lt
                | MirBinOp::Gt
                | MirBinOp::LtEq
                | MirBinOp::GtEq
        ) {
            self.track_type(target, "i1");
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Unary operations
    // -----------------------------------------------------------------------

    /// v1.4 decision 2: integer `+ - *` trap on overflow and a shift by the
    /// width or more traps, at the type the result is held in (the same rule
    /// as the Cranelift `emit_checked_int_op`). The cold path calls
    /// `kryos_overflow_panic`, which does not return.
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::type_complexity)]
    fn emit_checked_int_op(
        &mut self,
        target: &str,
        op: MirBinOp,
        left: &str,
        right: &str,
        ty: &str,
        is_unsigned: bool,
        pending: Option<(Option<(u32, bool)>, bool, u32)>,
    ) -> Result<(), CodegenError> {
        let op_bits: u32 = match ty {
            "i8" => 8,
            "i16" => 16,
            "i32" => 32,
            _ => 64,
        };
        let (dest_shape, op_unsigned, lhs_bits0) = pending.unwrap_or((None, is_unsigned, op_bits));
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
        let n = self.temp_counter;
        self.temp_counter += 1;
        let (ovf, ok) = (format!("ovf_{n}"), format!("ovfok_{n}"));
        let emit_trap = |this: &mut Self, cond: &str, bits: u32, uns: bool| {
            this.emit_line(&format!("  br i1 {cond}, label %{ovf}, label %{ok}"));
            this.emit_line(&format!("{ovf}:"));
            this.emit_line(&format!(
                "  call void @kryos_overflow_panic(i64 {code}, i64 {bits}, i64 {})",
                i64::from(uns)
            ));
            this.emit_line("  unreachable");
            this.emit_line(&format!("{ok}:"));
        };
        if matches!(op, MirBinOp::Shl | MirBinOp::Shr) {
            // The shifted value's own width bounds the amount (as in the Cranelift backend).
            let limit = lhs_bits0.min(op_bits);
            let bad = self.next_temp();
            self.emit_line(&format!("  {bad} = icmp uge {ty} {right}, {limit}"));
            emit_trap(self, &bad, limit, chk_unsigned);
            let inst = if op == MirBinOp::Shl {
                "shl"
            } else if op_unsigned {
                "lshr"
            } else {
                "ashr"
            };
            self.emit_line(&format!("  {target} = {inst} {ty} {left}, {right}"));
            return Ok(());
        }
        let name = match op {
            MirBinOp::Add => "add",
            MirBinOp::Sub => "sub",
            _ => "mul",
        };
        let wide_signed = !op_unsigned;
        let intr = format!("llvm.{}{name}.with.overflow.{ty}", if wide_signed { "s" } else { "u" });
        let pair = self.next_temp();
        self.emit_line(&format!("  {pair} = call {{{ty}, i1}} @{intr}({ty} {left}, {ty} {right})"));
        self.emit_line(&format!("  {target} = extractvalue {{{ty}, i1}} {pair}, 0"));
        let of = self.next_temp();
        self.emit_line(&format!("  {of} = extractvalue {{{ty}, i1}} {pair}, 1"));
        if chk_bits == op_bits {
            if chk_unsigned == op_unsigned {
                emit_trap(self, &of, chk_bits, chk_unsigned);
            } else {
                // Same width, other signedness: the result must also fit the slot's type.
                let neg = self.next_temp();
                self.emit_line(&format!("  {neg} = icmp slt {ty} {target}, 0"));
                let bad = self.next_temp();
                self.emit_line(&format!("  {bad} = or i1 {of}, {neg}"));
                emit_trap(self, &bad, chk_bits, chk_unsigned);
            }
            return Ok(());
        }
        let (lo, hi): (i64, i64) = if chk_unsigned {
            (0, ((1u64 << chk_bits) - 1) as i64)
        } else {
            (-(1i64 << (chk_bits - 1)), (1i64 << (chk_bits - 1)) - 1)
        };
        let below = self.next_temp();
        self.emit_line(&format!("  {below} = icmp slt {ty} {target}, {lo}"));
        let above = self.next_temp();
        self.emit_line(&format!("  {above} = icmp sgt {ty} {target}, {hi}"));
        let out = self.next_temp();
        self.emit_line(&format!("  {out} = or i1 {below}, {above}"));
        let bad = self.next_temp();
        self.emit_line(&format!("  {bad} = or i1 {out}, {of}"));
        emit_trap(self, &bad, chk_bits, chk_unsigned);
        Ok(())
    }

    fn emit_unop(
        &mut self,
        dest: LocalId,
        op: MirUnOp,
        val: &str,
        ty: &str,
        is_float: bool,
    ) -> Result<(), CodegenError> {
        let name = format!("%_{}", dest.0);
        self.emit_unop_to(&name, op, val, ty, is_float)
    }

    fn emit_unop_to(
        &mut self,
        target: &str,
        op: MirUnOp,
        val: &str,
        ty: &str,
        is_float: bool,
    ) -> Result<(), CodegenError> {
        if op == MirUnOp::Neg && !is_float && matches!(ty, "i8" | "i16" | "i32" | "i64") {
            let unsigned = self.pending_neg_unsigned.take().unwrap_or(false);
            let bits: u32 = match ty {
                "i8" => 8,
                "i16" => 16,
                "i32" => 32,
                _ => 64,
            };
            let bad = self.next_temp();
            if unsigned {
                self.emit_line(&format!("  {bad} = icmp ne {ty} {val}, 0"));
            } else {
                let min = if bits >= 64 { i64::MIN } else { -(1i64 << (bits - 1)) };
                self.emit_line(&format!("  {bad} = icmp eq {ty} {val}, {min}"));
            }
            let n = self.temp_counter;
            self.temp_counter += 1;
            self.emit_line(&format!("  br i1 {bad}, label %ovf_{n}, label %ovfok_{n}"));
            self.emit_line(&format!("ovf_{n}:"));
            self.emit_line(&format!("  call void @kryos_overflow_panic(i64 3, i64 {bits}, i64 {})", i64::from(unsigned)));
            self.emit_line("  unreachable");
            self.emit_line(&format!("ovfok_{n}:"));
        }
        let line = match op {
            MirUnOp::Neg if is_float => format!("  {target} = fneg {ty} {val}"),
            MirUnOp::Neg => format!("  {target} = sub {ty} 0, {val}"),
            MirUnOp::Not => format!("  {target} = xor {ty} {val}, 1"),
            MirUnOp::BitNot => format!("  {target} = xor {ty} {val}, -1"),
        };

        self.emit_line(&line);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Aggregates
    // -----------------------------------------------------------------------

    fn emit_aggregate_array(
        &mut self,
        dest: LocalId,
        elems: &[Operand],
        dest_ty: &str,
        func: &MirFunction,
        is_mutable: bool,
    ) -> Result<(), CodegenError> {
        // Stack-promotion path: if this local is stackable, initialise the
        // pre-allocated header + data arrays on the stack instead of calling
        // kryos_array_new.  The allocas were emitted in the entry block above.
        //
        // Header layout (matches KryosArray ABI):
        //   field 0: i64 len      = n
        //   field 1: i64 cap      = n
        //   field 2: i64 elem_size = 8
        //   field 3: i64 ref_count = 1_000_000  (sentinel; frees are suppressed)
        //   field 4: ptr data     = ptr to %_N.stk_dat
        if dest_ty == "ptr" && self.stackable_locals.contains(&dest.0) {
            let n = elems.len() as i64;
            let hdr = format!("%_{}.stk_hdr", dest.0);
            let dat = format!("%_{}.stk_dat", dest.0);

            // Store header fields.
            // Field 0: len
            let p0 = self.next_temp();
            self.emit_line(&format!("  {p0} = getelementptr {{ i64, i64, i64, i64, ptr }}, ptr {hdr}, i32 0, i32 0"));
            self.emit_line(&format!("  store i64 {n}, ptr {p0}"));
            // Field 1: cap
            let p1 = self.next_temp();
            self.emit_line(&format!("  {p1} = getelementptr {{ i64, i64, i64, i64, ptr }}, ptr {hdr}, i32 0, i32 1"));
            self.emit_line(&format!("  store i64 {n}, ptr {p1}"));
            // Field 2: elem_size = 8
            let p2 = self.next_temp();
            self.emit_line(&format!("  {p2} = getelementptr {{ i64, i64, i64, i64, ptr }}, ptr {hdr}, i32 0, i32 2"));
            self.emit_line(&format!("  store i64 8, ptr {p2}"));
            // Field 3: ref_count = 1_000_000 (sentinel)
            let p3 = self.next_temp();
            self.emit_line(&format!("  {p3} = getelementptr {{ i64, i64, i64, i64, ptr }}, ptr {hdr}, i32 0, i32 3"));
            self.emit_line(&format!("  store i64 1000000, ptr {p3}"));
            // Field 4: data = ptr to data array
            let p4 = self.next_temp();
            self.emit_line(&format!("  {p4} = getelementptr {{ i64, i64, i64, i64, ptr }}, ptr {hdr}, i32 0, i32 4"));
            // Get a ptr to element 0 of the data array.
            let dat_ptr = self.next_temp();
            self.emit_line(&format!("  {dat_ptr} = getelementptr [{n} x i64], ptr {dat}, i32 0, i32 0"));
            self.emit_line(&format!("  store ptr {dat_ptr}, ptr {p4}"));

            // Store each element into the data array.
            for (i, elem) in elems.iter().enumerate() {
                let elem_val = self.operand_to_llvm(elem, func);
                let elem_ty = self.operand_type(elem, func);
                // Convert element to i64 (same logic as the heap path).
                let as_i64 = if elem_ty == "i64" {
                    elem_val
                } else if elem_ty == "ptr" {
                    let t = self.next_temp();
                    self.emit_line(&format!("  {t} = ptrtoint ptr {elem_val} to i64"));
                    t
                } else if elem_ty == "double" {
                    let t = self.next_temp();
                    self.emit_line(&format!("  {t} = bitcast double {elem_val} to i64"));
                    t
                } else if elem_ty == "i1" || elem_ty == "i8" || elem_ty == "i16" || elem_ty == "i32" {
                    let t = self.next_temp();
                    // A bool is 0/1 (Cranelift stores 1): sext i1 true stored -1,
                    // so contains(b, true) and any slot == 1 test missed it.
                    let ext = if elem_ty == "i1" { "zext" } else { "sext" };
                    self.emit_line(&format!("  {t} = {ext} {elem_ty} {elem_val} to i64"));
                    t
                } else if elem_ty.starts_with('{') || elem_ty.starts_with('[') || elem_ty.starts_with('%') {
                    // Aggregate element (struct/tuple/enum): box on the heap and
                    // store the pointer as the i64 slot value. Mirrors the heap
                    // path above and the load side, which unboxes via
                    // kryos_array_get -> inttoptr -> load <agg>. Without this an
                    // enum/tuple >8 bytes emitted `store i64 <aggregate>` into an
                    // 8-byte slot (clang rejected the IR).
                    let size_ptr = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_ptr} = getelementptr {elem_ty}, ptr null, i32 1"
                    ));
                    let size_i64 = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_i64} = ptrtoint ptr {size_ptr} to i64"
                    ));
                    let buf = self.next_temp();
                    self.emit_line(&format!(
                        "  {buf} = call ptr @kryos_calloc(i64 1, i64 {size_i64})"
                    ));
                    self.emit_line(&format!(
                        "  store {elem_ty} {elem_val}, ptr {buf}"
                    ));
                    let t = self.next_temp();
                    self.emit_line(&format!("  {t} = ptrtoint ptr {buf} to i64"));
                    t
                } else {
                    elem_val
                };
                let slot = self.next_temp();
                self.emit_line(&format!(
                    "  {slot} = getelementptr [{n} x i64], ptr {dat}, i32 0, i32 {i}"
                ));
                self.emit_line(&format!("  store i64 {as_i64}, ptr {slot}"));
            }

            // Produce the local value = pointer to the header.
            if is_mutable {
                self.emit_line(&format!("  store ptr {hdr}, ptr %_{}.addr", dest.0));
            } else {
                self.emit_line(&format!(
                    "  %_{} = getelementptr i8, ptr {hdr}, i64 0",
                    dest.0
                ));
            }
            return Ok(());
        }

        // Heap arrays (dest_ty == "ptr"): allocate via kryos_array_new + push each elem.
        if dest_ty == "ptr" && !elems.is_empty() {
            let arr_tmp = self.next_temp();
            self.emit_line(&format!(
                "  {arr_tmp} = call ptr @kryos_array_new(i64 8, i64 {})",
                elems.len()
            ));
            for elem in elems {
                let elem_val = self.operand_to_llvm(elem, func);
                let elem_ty = self.operand_type(elem, func);
                let as_i64 = if elem_ty == "i64" {
                    elem_val
                } else if elem_ty == "ptr" {
                    let t = self.next_temp();
                    self.emit_line(&format!("  {t} = ptrtoint ptr {elem_val} to i64"));
                    t
                } else if elem_ty == "double" {
                    let t = self.next_temp();
                    self.emit_line(&format!("  {t} = bitcast double {elem_val} to i64"));
                    t
                } else if elem_ty.starts_with('{') || elem_ty.starts_with('[') || elem_ty.starts_with('%') {
                    // Aggregate (struct/array/named): heap-allocate enough bytes,
                    // store the value, and pass the pointer as i64.
                    // Use the LLVM `getelementptr null, i32 1` size-of trick to
                    // compute the aggregate's size at the IR level.
                    let size_ptr = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_ptr} = getelementptr {elem_ty}, ptr null, i32 1"
                    ));
                    let size_i64 = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_i64} = ptrtoint ptr {size_ptr} to i64"
                    ));
                    let buf = self.next_temp();
                    self.emit_line(&format!(
                        "  {buf} = call ptr @kryos_calloc(i64 1, i64 {size_i64})"
                    ));
                    self.emit_line(&format!(
                        "  store {elem_ty} {elem_val}, ptr {buf}"
                    ));
                    let t = self.next_temp();
                    self.emit_line(&format!("  {t} = ptrtoint ptr {buf} to i64"));
                    t
                } else if elem_ty == "i1" || elem_ty == "i8" || elem_ty == "i16" || elem_ty == "i32" {
                    let t = self.next_temp();
                    // A bool is 0/1 (Cranelift stores 1): sext i1 true stored -1,
                    // so contains(b, true) and any slot == 1 test missed it.
                    let ext = if elem_ty == "i1" { "zext" } else { "sext" };
                    self.emit_line(&format!("  {t} = {ext} {elem_ty} {elem_val} to i64"));
                    t
                } else {
                    // Unknown type: emit identity and let the verifier flag it.
                    let t = self.next_temp();
                    self.emit_line(&format!("  {t} = bitcast {elem_ty} {elem_val} to i64"));
                    t
                };
                self.emit_line(&format!(
                    "  call void @kryos_array_push(ptr {arr_tmp}, i64 {as_i64})"
                ));
            }
            if is_mutable {
                self.emit_line(&format!("  store ptr {arr_tmp}, ptr %_{}.addr", dest.0));
            } else {
                self.emit_line(&format!(
                    "  %_{} = getelementptr i8, ptr {arr_tmp}, i64 0",
                    dest.0
                ));
            }
            return Ok(());
        }

        // Build up with insertvalue (fixed-size local aggregate).
        for (i, elem) in elems.iter().enumerate() {
            let elem_val = self.operand_to_llvm(elem, func);
            let elem_ty = self.operand_type(elem, func);
            let prev = if i == 0 {
                "undef".to_string()
            } else {
                format!("%_{}_arr_{}", dest.0, i - 1)
            };
            let this = if i + 1 == elems.len() {
                if is_mutable {
                    self.next_temp()
                } else {
                    format!("%_{}", dest.0)
                }
            } else {
                format!("%_{}_arr_{}", dest.0, i)
            };
            self.emit_line(&format!(
                "  {this} = insertvalue {dest_ty} {prev}, {elem_ty} {elem_val}, {i}"
            ));
            if i + 1 == elems.len() && is_mutable {
                self.emit_line(&format!("  store {dest_ty} {this}, ptr %_{}.addr", dest.0));
            }
        }

        if elems.is_empty() {
            if dest_ty == "ptr" {
                // Dynamic (unsized) array - allocate an empty array via kryos_array_new.
                // elem_size=8 (all Kryos values are i64/ptr sized), initial cap=0 (runtime min=4).
                let arr_tmp = self.next_temp();
                self.emit_line(&format!(
                    "  {arr_tmp} = call ptr @kryos_array_new(i64 8, i64 0)"
                ));
                if is_mutable {
                    self.emit_line(&format!("  store ptr {arr_tmp}, ptr %_{}.addr", dest.0));
                } else {
                    self.emit_line(&format!(
                        "  %_{} = getelementptr i8, ptr {arr_tmp}, i64 0",
                        dest.0
                    ));
                }
            } else if is_mutable {
                let tmp = self.next_temp();
                self.emit_line(&format!("  {tmp} = insertvalue {dest_ty} undef, i8 0, 0"));
                self.emit_line(&format!("  store {dest_ty} {tmp}, ptr %_{}.addr", dest.0));
            } else {
                // Empty fixed-size array - just produce undef.
                self.emit_line(&format!(
                    "  %_{} = insertvalue {dest_ty} undef, i8 0, 0",
                    dest.0
                ));
            }
        }

        Ok(())
    }

    fn emit_aggregate_tuple(
        &mut self,
        dest: LocalId,
        elems: &[Operand],
        dest_ty: &str,
        func: &MirFunction,
        is_mutable: bool,
    ) -> Result<(), CodegenError> {
        // Same approach as arrays - insertvalue into a struct type.
        // When the destination is mutable, the final value is stored to its alloca.
        //
        // Resolve the aggregate type. `dest_ty` arrives from local_type(),
        // which defaults to `i64` if the local wasn't registered with its
        // proper aggregate shape. `insertvalue i64 undef, ...` is invalid
        // LLVM ("insertvalue operand must be aggregate type"). When dest_ty
        // is `i64`, synthesize `{ T1, T2, ... }` from each elem's actual
        // type so the chained insertvalue is well-typed.
        //
        // Use fresh next_temp() names for the intermediate insertvalue chain
        // instead of `_<dest>_tup_<i>` so a mutable local re-assigned to a
        // tuple in two blocks doesn't redefine the same SSA name (same fix
        // pattern as Class C struct field SSA collision).
        let elem_tys: Vec<String> = elems
            .iter()
            .map(|e| self.operand_type(e, func))
            .collect();
        let agg_ty = if dest_ty.starts_with('{') || dest_ty.starts_with('%') {
            dest_ty.to_string()
        } else if !elems.is_empty() {
            format!("{{ {} }}", elem_tys.join(", "))
        } else {
            dest_ty.to_string()
        };

        // The destination tuple type may disagree with an element's value type
        // (the MIR can leave a tuple element as an unresolved var -> i64 while the
        // value is a ptr/aggregate, e.g. a recursive-enum array). Coerce each
        // element to its declared SLOT type so the insertvalue is well-typed --
        // matching how the JIT treats all slots uniformly. Codegen-only.
        let slot_tys: Vec<String> = if agg_ty.starts_with('{') {
            split_aggregate_fields(&agg_ty)
        } else {
            Vec::new()
        };
        let mut prev = "undef".to_string();
        for (i, elem) in elems.iter().enumerate() {
            let elem_val = self.operand_to_llvm(elem, func);
            let elem_ty = elem_tys[i].clone();
            let slot_ty = slot_tys.get(i).cloned().unwrap_or_else(|| elem_ty.clone());
            let elem_val = if slot_ty != elem_ty {
                self.coerce_value(&elem_val, &elem_ty, &slot_ty)
            } else {
                elem_val
            };
            let elem_ty = &slot_ty;
            let this = if i + 1 == elems.len() {
                if is_mutable {
                    self.next_temp()
                } else {
                    format!("%_{}", dest.0)
                }
            } else {
                self.next_temp()
            };
            self.emit_line(&format!(
                "  {this} = insertvalue {agg_ty} {prev}, {elem_ty} {elem_val}, {i}"
            ));
            if i + 1 == elems.len() && is_mutable {
                self.emit_line(&format!("  store {agg_ty} {this}, ptr %_{}.addr", dest.0));
            }
            prev = this;
        }
        // Register the destination local's actual type so downstream readers
        // (terminator, sret-store) see the aggregate type instead of falling
        // back to `i64`. Without this, Return(Some(tuple)) emits
        //   store { i64, i64 } undef, ptr %_sret
        // because operand_type(%_<dest>) returned `i64`.
        if !elems.is_empty() {
            self.local_types.insert(dest.0, agg_ty.clone());
            self.track_type(&format!("%_{}", dest.0), &agg_ty);
        }

        if elems.is_empty() {
            if is_mutable {
                let tmp = self.next_temp();
                self.emit_line(&format!("  {tmp} = insertvalue {dest_ty} undef, i8 0, 0"));
                self.emit_line(&format!("  store {dest_ty} {tmp}, ptr %_{}.addr", dest.0));
            } else {
                self.emit_line(&format!(
                    "  %_{} = insertvalue {dest_ty} undef, i8 0, 0",
                    dest.0
                ));
            }
        }

        Ok(())
    }

    fn emit_aggregate_struct(
        &mut self,
        dest: LocalId,
        fields: &[(String, Operand)],
        dest_ty: &str,
        func: &MirFunction,
        is_mutable: bool,
    ) -> Result<(), CodegenError> {
        // Structs are lowered identically to tuples in LLVM IR (insertvalue by index).
        // When the destination is mutable, the final value is stored to its alloca
        // via a temporary so subsequent loads from %_X.addr see the correct value.
        //
        // Look up the declared struct field types so we can coerce the
        // initializer value to match (e.g. literal `10: i64` into an `i32` field).
        let struct_name = dest_ty.strip_prefix('%').unwrap_or(dest_ty);
        // MIR field types, to clone heap (array/str/map) fields at construction
        // (see clone note in the loop below).
        let field_mir_tys: Vec<MirType> = self
            .struct_defs
            .get(struct_name)
            .map(|fs| fs.iter().map(|(_, t)| t.clone()).collect())
            .unwrap_or_default();
        // Declared LLVM field types via sig_ty_to_llvm (enum-aware), matching
        // emit_struct_type_decls - so an enum field's initializer is inserted as
        // the `{ i64, <payloads> }` aggregate, not coerced to a bare i64.
        let declared_field_tys: Vec<String> =
            field_mir_tys.iter().map(|t| self.sig_ty_to_llvm(t)).collect();
        // Thread chained insertvalue temps through fresh SSA names from next_temp()
        // instead of dest-indexed names. Dest-indexed names ("%_3_fld_0", ...) collide
        // when the same mutable local is re-assigned in the same function, e.g. an
        // `if`-each-arm sets a Ctx struct: LLVM rejects the second insertvalue chain
        // as "multiple definition of local value named '_3_fld_0'".
        // Start from zeroinitializer (not undef) so any struct field NOT set
        // by this literal defaults to 0/null -- matching the Cranelift backend,
        // which calloc's struct bodies. With `undef`, omitted fields held
        // garbage that read non-deterministically (different bytes each run),
        // which made the LLVM-built stage-1 emit non-deterministic object code
        // (e.g. a bool/discriminant field read as 0 -> `xor`, nonzero -> `mov`).
        // This was the dominant remaining source of stage-1 codegen non-determinism.
        // Build a lookup from field name to struct-definition index.
        // This lets us use the struct-definition order for `insertvalue` indices even
        // when the literal lists fields in a different order. Without this, a literal
        // `Outer { name: "x", mid: Mid{..} }` for `struct Outer { mid: Mid, name: str }`
        // would insert `name` at index 0 (literal order) instead of index 1 (def order),
        // producing an IR type mismatch that clang rejects.
        let def_index_of: HashMap<String, usize> = self
            .struct_defs
            .get(struct_name)
            .map(|fs| {
                fs.iter()
                    .enumerate()
                    .map(|(i, (n, _))| (n.clone(), i))
                    .collect()
            })
            .unwrap_or_default();

        let mut prev = "zeroinitializer".to_string();
        for (literal_i, (field_name, op)) in fields.iter().enumerate() {
            // Use the struct-definition index for insertvalue, falling back to the
            // literal iteration index only if the field name isn't in the def (shouldn't happen).
            let def_i = def_index_of
                .get(field_name.as_str())
                .copied()
                .unwrap_or(literal_i);
            let val = self.operand_to_llvm(op, func);
            let actual_ty = self.operand_type(op, func);
            let expected_ty = declared_field_tys
                .get(def_i)
                .cloned()
                .unwrap_or_else(|| actual_ty.clone());
            let mut coerced_val = self.coerce_value(&val, &actual_ty, &expected_ty);
            // Clone heap (array/str/map) field VALUES so each field owns an
            // independent buffer. Without this, a constructor that assigns the
            // SAME array handle to two fields (e.g. cg_new's reused `empty_ints`
            // for func_positions + string_positions + block_offsets) makes those
            // fields share one buffer -- a push to one grows the others, which
            // desynced parallel arrays and corrupted function-offset lookups
            // (every internal call jumped to garbage). The Cranelift backend
            // clones these on @copy struct construction, which is why stage-0
            // was immune. Shallow clone (new buffer, shared elements), so no
            // per-element recursion and no O(N^2) blow-up; big collections live
            // in module-globals, not struct fields.
            //
            // A plain header clone (`kryos_array_clone`) is NOT enough when the
            // array's OWN elements are themselves heap-owning (str/array/map):
            // it copies the raw element pointers into the new buffer without
            // bumping their ref_count, so the new field-owned array and the
            // SOURCE array (e.g. a named local `let cells: [str] = ...; Row {
            // cells: cells }`) both end up pointing at the same element data
            // with no compensating reference. The source local's ordinary
            // scope-end drop then frees that shared data out from under the
            // struct's field the moment the loop iteration ends -- silent
            // AOT-only corruption (kryos-lang struct-literal-from-named-local
            // hunt; Cranelift locals alias without a destructive per-scope
            // free, so JIT never showed it). `kryos_array_dup(ptr, elem_kind)`
            // is the existing (previously-unused) element-refcount-aware
            // sibling of `kryos_array_clone`: elem_kind=0 degenerates to the
            // exact same plain clone (no behavior change for scalar-element
            // arrays), elem_kind=1 additionally retains each non-null element
            // once so both the source local's drop and this new field's
            // eventual drop each release their own reference safely.
            // A `str` FIELD needs its own reference for exactly the same
            // reason the array field below does, and it did not have one: the
            // handle was moved in bare, so whichever scope drop ran first --
            // the caller's temp drop, or the callee's return-path drop of a
            // named local it had already handed to a constructor -- freed the
            // buffer the struct still pointed at. Every `--release` HTTP
            // response body came back EMPTY while Content-Length still
            // reported the original length, and `kryos run` was unaffected
            // because the Cranelift struct literal already clones str fields.
            // Clone here too, so both backends agree and the struct owns what
            // it stores.
            if let Some(MirType::Str) = field_mir_tys.get(def_i) {
                if coerced_val != "null" && coerced_val != "zeroinitializer" {
                    let cl = self.next_temp();
                    self.emit_line(&format!(
                        "  {cl} = call ptr @kryos_string_clone(ptr {coerced_val})"
                    ));
                    coerced_val = cl;
                }
            }
            if let Some(MirType::Array(elem_ty, _)) = field_mir_tys.get(def_i) {
                if coerced_val != "null" && coerced_val != "zeroinitializer" {
                    // A STRUCT element is shared by a header clone too, so it
                    // needs its own owner. Without this, `struct Tree { kids:
                    // [Tree] }` corrupted the heap: the struct literal cloned
                    // the array, then the source array's drop freed the
                    // element boxes the new field still pointed at. (Enum and
                    // closure elements the same way: array_dup_kind.)
                    let elem_kind = array_dup_kind(elem_ty.as_ref());
                    let cl = self.next_temp();
                    if elem_kind == 0 {
                        self.emit_line(&format!("  {cl} = call ptr @kryos_array_clone(ptr {coerced_val})"));
                    } else {
                        self.emit_line(&format!(
                            "  {cl} = call ptr @kryos_array_dup(ptr {coerced_val}, i64 {elem_kind})"
                        ));
                    }
                    coerced_val = cl;
                }
            }
            // A non-@copy literal takes its OWN owner of a shareable nested
            // struct field, like Cranelift's kryos_struct_retain at the same
            // site: the source (a local, a field read, a call temp) keeps its
            // reference and is dropped by its owner (MIR, 2026-10-07).
            if let Some(MirType::Enum(inner)) = field_mir_tys.get(def_i) {
                // Same contract for a shareable enum field (MIR treats the
                // literal as taking its own owner; Cranelift retains the box).
                if !self.copy_structs.contains(struct_name)
                    && self.enum_shareable(inner)
                    && expected_ty.starts_with('{')
                    && coerced_val != "zeroinitializer"
                {
                    let inner = inner.clone();
                    let buf = self.next_temp();
                    self.emit_line(&format!("  {buf} = alloca {expected_ty}"));
                    self.emit_line(&format!("  store {expected_ty} {coerced_val}, ptr {buf}"));
                    self.emit_enum_share_payload(&buf, &inner);
                }
            }
            if let Some(MirType::Struct(inner)) = field_mir_tys.get(def_i) {
                if !self.copy_structs.contains(struct_name)
                    && !self.copy_structs.contains(inner)
                    && self.struct_shareable(inner)
                    && coerced_val != "zeroinitializer"
                {
                    let inner = inner.clone();
                    if expected_ty.starts_with('%') {
                        let buf = self.next_temp();
                        self.emit_line(&format!("  {buf} = alloca {expected_ty}"));
                        self.emit_line(&format!("  store {expected_ty} {coerced_val}, ptr {buf}"));
                        self.emit_struct_share(&buf, &inner);
                    } else if expected_ty == "ptr" && coerced_val != "null" {
                        self.emit_line(&format!("  call ptr @kryos_struct_retain(ptr {coerced_val})"));
                    }
                }
            }
            let this = if literal_i + 1 == fields.len() {
                if is_mutable {
                    // Use a temp name; we will store it to the alloca below.
                    self.next_temp()
                } else {
                    format!("%_{}", dest.0)
                }
            } else {
                // Fresh SSA name per step in the chain - never reuses dest.0.
                self.next_temp()
            };
            self.emit_line(&format!(
                "  {this} = insertvalue {dest_ty} {prev}, {expected_ty} {coerced_val}, {def_i} ; .{field_name}"
            ));
            // If this was the last field and the local is mutable, store to alloca.
            if literal_i + 1 == fields.len() && is_mutable {
                self.emit_line(&format!("  store {dest_ty} {this}, ptr %_{}.addr", dest.0));
            }
            prev = this;
        }

        if fields.is_empty() {
            if is_mutable {
                let tmp = self.next_temp();
                self.emit_line(&format!("  {tmp} = insertvalue {dest_ty} undef, i8 0, 0"));
                self.emit_line(&format!("  store {dest_ty} {tmp}, ptr %_{}.addr", dest.0));
            } else {
                self.emit_line(&format!(
                    "  %_{} = insertvalue {dest_ty} undef, i8 0, 0",
                    dest.0
                ));
            }
        }

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Cast
    // -----------------------------------------------------------------------

    fn emit_cast(
        &mut self,
        dest: LocalId,
        operand: &Operand,
        target_ty: &MirType,
        func: &MirFunction,
        is_mutable: bool,
    ) -> Result<(), CodegenError> {
        let src_val = self.operand_to_llvm(operand, func);
        let src_ty = self.operand_type(operand, func);
        // For enums use the proper aggregate type so recursive payloads
        // (an Expr-inside-Expr) get loaded as `{ i64, i64, ... }`, not
        // bitcast to an opaque `%Expr`. The bare named type emission
        // produced  `bitcast i64 X to %Expr`  which LLVM rejects because
        // `%Expr` is forward-declared opaque at the bitcast site.
        let dst_ty = self.sig_ty_to_llvm(target_ty);

        if src_ty == dst_ty {
            if is_mutable {
                let tmp = self.next_temp();
                self.emit_identity_copy(&tmp, &dst_ty, &src_val);
                self.emit_line(&format!("  store {dst_ty} {tmp}, ptr %_{}.addr", dest.0));
            } else {
                let name = format!("%_{}", dest.0);
                self.emit_identity_copy(&name, &dst_ty, &src_val);
            }
            return Ok(());
        }

        // i64 → enum aggregate (`{ i64, i64, ... }`). The i64 is a
        // heap-handle to the enum value; dereference it.
        if src_ty == "i64" && (dst_ty.starts_with('{') || dst_ty.starts_with('%')) {
            let ptr = self.next_temp();
            self.emit_line(&format!("  {ptr} = inttoptr i64 {src_val} to ptr"));
            if is_mutable {
                let tmp = self.next_temp();
                self.emit_line(&format!("  {tmp} = load {dst_ty}, ptr {ptr}"));
                self.emit_line(&format!("  store {dst_ty} {tmp}, ptr %_{}.addr", dest.0));
            } else {
                self.emit_line(&format!(
                    "  %_{} = load {dst_ty}, ptr {ptr}",
                    dest.0
                ));
            }
            return Ok(());
        }

        let src_is_float = is_float_type(&src_ty);
        let dst_is_float = is_float_type(&dst_ty);
        let src_is_ptr = src_ty == "ptr";
        let dst_is_ptr = dst_ty == "ptr";
        // Signedness comes from the MIR types (LLVM iN strings carry none).
        let src_unsigned = Self::operand_is_unsigned(operand, func);
        let dst_unsigned = matches!(
            target_ty,
            MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64 | MirType::U128
        );

        // float -> int: use the saturating intrinsic instead of bare `fptosi`.
        // `fptosi`/`fptoui` are undefined (poison) for out-of-range / NaN
        // inputs; the `.sat` intrinsics saturate to the target's min/max (and
        // yield 0 for NaN), matching the Cranelift JIT. An UNSIGNED destination
        // must use `fptoui.sat` so an in-range value like 1.5e19 reaches the
        // unsigned range instead of clamping at i64::MAX. The intrinsic suffix
        // uses `f64`/`f32`, not the IR names `double`/`float`.
        if src_is_float && !dst_is_float {
            let src_suffix = match src_ty.as_str() {
                "double" => "f64",
                "float" => "f32",
                other => other,
            };
            let conv = if dst_unsigned { "fptoui" } else { "fptosi" };
            let intrinsic = format!("@llvm.{conv}.sat.{dst_ty}.{src_suffix}");
            if is_mutable {
                let tmp = self.next_temp();
                self.emit_line(&format!(
                    "  {tmp} = call {dst_ty} {intrinsic}({src_ty} {src_val})"
                ));
                self.emit_line(&format!("  store {dst_ty} {tmp}, ptr %_{}.addr", dest.0));
            } else {
                self.emit_line(&format!(
                    "  %_{} = call {dst_ty} {intrinsic}({src_ty} {src_val})",
                    dest.0
                ));
            }
            return Ok(());
        }

        let inst = if src_is_float && dst_is_float {
            // float -> float: fpext or fptrunc.
            if llvm_type_width(&dst_ty) > llvm_type_width(&src_ty) {
                "fpext"
            } else {
                "fptrunc"
            }
        } else if src_is_float && !dst_is_float {
            unreachable!("float->int is handled by the saturating intrinsic above")
        } else if !src_is_float && dst_is_float {
            // Unsigned source converts from unsigned (u64::MAX -> 1.8e19, not
            // -1.0).
            if src_unsigned {
                "uitofp"
            } else {
                "sitofp"
            }
        } else if src_is_ptr && !dst_is_ptr {
            "ptrtoint"
        } else if !src_is_ptr && dst_is_ptr {
            "inttoptr"
        } else {
            // int -> int: sext/zext or trunc. Unsigned sources (and booleans)
            // widen with ZERO extension - `true as i64` must be 1 not -1
            // (sext i1 1 = -1), and u8 200 -> u64 must stay 200 not sign-flip.
            if llvm_type_width(&dst_ty) > llvm_type_width(&src_ty) {
                if src_ty == "i1" || src_unsigned {
                    "zext"
                } else {
                    "sext"
                }
            } else if llvm_type_width(&dst_ty) < llvm_type_width(&src_ty) {
                "trunc"
            } else {
                "bitcast"
            }
        };

        if is_mutable {
            let tmp = self.next_temp();
            self.emit_line(&format!("  {tmp} = {inst} {src_ty} {src_val} to {dst_ty}"));
            self.emit_line(&format!("  store {dst_ty} {tmp}, ptr %_{}.addr", dest.0));
        } else {
            self.emit_line(&format!(
                "  %_{} = {inst} {src_ty} {src_val} to {dst_ty}",
                dest.0
            ));
        }

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Terminator emission
    // -----------------------------------------------------------------------

    fn emit_terminator(
        &mut self,
        term: &Terminator,
        func: &MirFunction,
    ) -> Result<(), CodegenError> {
        match term {
            Terminator::Return(None) => {
                if self.options.debug_info {
                    self.emit_line("  call void @kryos_trace_exit()");
                }
                if func.name == "main" {
                    self.emit_line(
                        "  call void @kryos_exception_report_uncaught_if_pending()",
                    );
                }
                if self.aggregate_llvm_ty(&func.ret_ty).is_some() {
                    // sret return - nothing to store, just exit.
                    self.emit_line("  ret void");
                } else {
                    let ret_ty = self.sig_ty_to_llvm(&func.ret_ty);
                    if ret_ty == "void" {
                        self.emit_line("  ret void");
                    } else {
                        let zero = default_value_for_type(&ret_ty);
                        self.emit_line(&format!("  ret {ret_ty} {zero}"));
                    }
                }
            }
            Terminator::Return(Some(op)) => {
                if self.options.debug_info {
                    self.emit_line("  call void @kryos_trace_exit()");
                }
                if func.name == "main" {
                    self.emit_line(
                        "  call void @kryos_exception_report_uncaught_if_pending()",
                    );
                }
                if let Some(agg) = self.aggregate_llvm_ty(&func.ret_ty) {
                    let from_ty = self.operand_type(op, func);
                    let val = self.operand_to_llvm(op, func);
                    // Mirror the scalar-return coercion logic. The operand type may
                    // not match the aggregate return type after a `kryos_exception_throw`
                    // fallthrough (void/i64 result feeds a Return in an aggregate-returning
                    // function). The value is NOT dead: the caller binds it, sees the
                    // pending exception, and drops the binding at scope end -- so store
                    // a ZERO aggregate (null heap fields, which every drop guards), not
                    // undef: an undef sret left stack garbage that the caller's drop
                    // freed (test_throw_null_struct_drop crashed on Linux/macOS AOT).
                    if from_ty == agg {
                        self.emit_line(&format!("  store {agg} {val}, ptr %_sret"));
                    } else {
                        self.emit_line(&format!("  store {agg} zeroinitializer, ptr %_sret"));
                    }
                    self.emit_line("  ret void");
                } else {
                    let mut from_ty = self.operand_type(op, func);
                    let mut val = self.operand_to_llvm(op, func);
                    // Trust the TRACKED SSA type over the declared local type
                    // when they disagree: a returned closure's env is built as
                    // a `ptr` SSA value while its fn-typed local renders i64,
                    // so `fn make<T>(..) -> fn(T) -> T` emitted `ret i64 %ptr`
                    // (invalid IR -- the generic-closure-return AOT build
                    // failure). With the real type known, the ptr->i64
                    // coercion below ptrtoints it into the declared slot.
                    if let Some(real) = self.actual_type(&val) {
                        if real != from_ty && (real == "ptr" || from_ty == "ptr") {
                            from_ty = real;
                        }
                    }
                    // Use sig_ty_to_llvm so enum returns get the correct
                    // aggregate type (`{ i64, i64 }`) rather than the bare
                    // tag (`i64`).
                    let want_ty = self.sig_ty_to_llvm(&func.ret_ty);
                    // Coerce when the operand's LLVM type differs from the
                    // function's declared return type.
                    if from_ty != want_ty {
                        // If the destination is an aggregate but the source
                        // is a scalar, we need a different strategy. For
                        // enums, the source is usually already the aggregate
                        // SSA value - trust the operand and bypass coerce.
                        if (want_ty.starts_with('{') || want_ty.starts_with('%'))
                            && !(from_ty.starts_with('{') || from_ty.starts_with('%'))
                        {
                            // Scalar → aggregate: synthesize the aggregate by
                            // inserting the scalar into the tag slot. Best-effort.
                            let agg_tmp = self.next_temp();
                            self.emit_line(&format!(
                                "  {agg_tmp} = insertvalue {want_ty} undef, {from_ty} {val}, 0"
                            ));
                            self.emit_line(&format!("  ret {want_ty} {agg_tmp}"));
                            return Ok(());
                        }
                        val = self.coerce_value(&val, &from_ty, &want_ty);
                    }
                    self.emit_line(&format!("  ret {want_ty} {val}"));
                }
            }
            Terminator::Goto(target) => {
                self.emit_line(&format!("  br label %bb{}", target.0));
            }
            Terminator::Branch {
                cond,
                then_block,
                else_block,
            } => {
                let from_ty = self.operand_type(cond, func);
                let mut cond_val = self.operand_to_llvm(cond, func);
                if from_ty != "i1" {
                    cond_val = self.coerce_value(&cond_val, &from_ty, "i1");
                }
                self.emit_line(&format!(
                    "  br i1 {cond_val}, label %bb{}, label %bb{}",
                    then_block.0, else_block.0
                ));
            }
            Terminator::Switch { targets, default, .. } if targets.is_empty() => {
                // A match with only a `_` arm (1.4.1: on a struct with an array
                // field the subject is a `ptr`, and `switch i64 %ptr` was invalid IR).
                self.emit_line(&format!("  br label %bb{}", default.0));
            }
            Terminator::Switch {
                value,
                targets,
                default,
            } => {
                let ty = self.operand_type(value, func);
                let val = self.operand_to_llvm(value, func);
                // Coerce subject to i64 if needed - LLVM `switch` requires
                // all case constants to share the subject's integer type, and
                // MIR lowering emits case constants sized for i64.
                // For enum aggregates ({ i64, i64 } etc.), extract the tag field.
                let (switch_ty, switch_val) = if ty.starts_with('{') || ty.starts_with('%') {
                    let tag = self.next_temp();
                    self.emit_line(&format!(
                        "  {tag} = extractvalue {ty} {val}, 0"
                    ));
                    ("i64".to_string(), tag)
                } else if ty != "i64" && Self::operand_is_unsigned(value, func) && matches!(ty.as_str(), "i8" | "i16" | "i32") {
                    // Follow-up 18: an unsigned subject widens with zext, so a u8 200 meets the case
                    // constant 200 (coerce_value sign-extends: 200 became -56 and took `_`).
                    let wide = self.next_temp();
                    self.emit_line(&format!("  {wide} = zext {ty} {val} to i64"));
                    ("i64".to_string(), wide)
                } else if ty != "i64" {
                    let coerced = self.coerce_value(&val, &ty, "i64");
                    ("i64".to_string(), coerced)
                } else {
                    (ty, val)
                };
                let cases = targets
                    .iter()
                    .map(|(v, b)| format!("    {switch_ty} {v}, label %bb{}", b.0))
                    .collect::<Vec<_>>()
                    .join("\n");
                // Use the MIR-supplied default block as the LLVM switch default.
                // This is where wildcard `_` arms live.
                self.emit_line(&format!(
                    "  switch {switch_ty} {switch_val}, label %bb{} [\n{cases}\n  ]",
                    default.0
                ));
            }
            Terminator::Unreachable => {
                self.emit_line("  unreachable");
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Operand helpers
    // -----------------------------------------------------------------------

    /// Convert an MIR Operand to its LLVM IR textual representation (the value part).
    /// For mutable locals, this emits a `load` instruction and returns the temp name.
    fn operand_to_llvm(&mut self, op: &Operand, _func: &MirFunction) -> String {
        match op {
            Operand::Local(id) => {
                if self.mutable_locals.contains(&id.0) {
                    let ty = self.local_type(*id);
                    if ty != "void" {
                        let tmp = self.next_temp();
                        self.emit_line(&format!("  {tmp} = load {ty}, ptr %_{}.addr", id.0));
                        // Track the load result's actual LLVM type so callers
                        // that inspect actual_type (e.g. kryos_array_push,
                        // kryos_string_concat) coerce ptr↔i64 correctly.
                        self.value_types.insert(tmp.clone(), ty);
                        return tmp;
                    }
                }
                format!("%_{}", id.0)
            }
            Operand::Constant(Constant::Str(s)) => {
                // String constants reference the static immortal KryosString
                // header directly (leak fix -- was a fresh kryos_string_new
                // heap copy per evaluation; literals in loops leaked GBs).
                if let Some(global_name) = self.string_constants.get(s.as_str()) {
                    format!("{global_name}.hdr")
                } else {
                    "null".into()
                }
            }
            Operand::Constant(c) => constant_to_llvm(c),
        }
    }

    /// Get the LLVM type string for an operand.
    /// Returns the max number of payload fields across all variants of an enum.
    fn enum_max_fields(&self, enum_name: &str) -> usize {
        self.enum_defs
            .get(enum_name)
            .map(|variants| variants.iter().map(|v| v.fields.len()).max().unwrap_or(0))
            .unwrap_or(0)
    }

    /// Build the LLVM struct type for an enum: `{ i64, <payload fields> }`.
    /// All payload slots use i64 for uniform layout.
    /// Resolve an MIR type to its LLVM representation for function signatures
    /// and locals - uses the proper enum aggregate instead of the i64 fallback.
    fn sig_ty_to_llvm(&self, ty: &MirType) -> String {
        match ty {
            MirType::Enum(name) => {
                let max = self.enum_max_fields(name);
                self.enum_llvm_type(name, max)
            }
            // An unresolved generic type parameter (e.g. the `T` left in a
            // partially monomorphized struct like `Probable___T`) is not a real
            // struct or enum. Erase it to the i64 ABI slot rather than emitting
            // `%T`, which LLVM treats as an opaque (unsized) named type and then
            // rejects as a GEP base ("base element of getelementptr must be
            // sized"). Generic payload slots are i64-sized under the erased ABI.
            MirType::Struct(name)
                if !self.struct_defs.contains_key(name)
                    && !self.enum_defs.contains_key(name) =>
            {
                "i64".to_string()
            }
            _ => mir_type_to_llvm(ty),
        }
    }

    fn enum_llvm_type(&self, _enum_name: &str, max_fields: usize) -> String {
        if max_fields == 0 {
            "{ i64 }".to_string()
        } else {
            let fields: Vec<&str> = (0..max_fields).map(|_| "i64").collect();
            format!("{{ i64, {} }}", fields.join(", "))
        }
    }

    fn operand_type(&self, op: &Operand, _func: &MirFunction) -> String {
        match op {
            Operand::Local(id) => self.local_type(*id),
            Operand::Constant(c) => constant_type(c),
        }
    }

    /// Check if an operand has a floating-point type.
    fn operand_is_float(&self, op: &Operand, func: &MirFunction) -> bool {
        let ty = self.operand_type(op, func);
        is_float_type(&ty)
    }

    /// Check if an operand has an unsigned integer type at the MIR level.
    /// LLVM type strings (i8/i16/i32/i64) carry no signedness, so this must
    /// come from the MIR local type. Drives unsigned div/rem, comparison,
    /// logical shift-right, zero-extension, and unsigned float conversions.
    fn operand_is_unsigned(op: &Operand, func: &MirFunction) -> bool {
        match op {
            Operand::Local(id) => func.locals.iter().find(|l| l.id == *id).is_some_and(|l| {
                matches!(
                    l.ty,
                    MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64 | MirType::U128
                )
            }),
            _ => false,
        }
    }

    /// Check if an operand has string type at the MIR level.
    fn operand_is_string(op: &Operand, func: &MirFunction) -> bool {
        match op {
            Operand::Local(id) => func
                .locals
                .iter()
                .find(|l| l.id == *id)
                .is_some_and(|l| l.ty == MirType::Str),
            Operand::Constant(Constant::Str(_)) => true,
            _ => false,
        }
    }

    /// For a local whose MIR-declared type resolves to `void`, statically
    /// recover the real LLVM backing type it needs -- if any -- by scanning
    /// every assignment to it. Two `RValue` arms are known to store a REAL
    /// value through `%_N.addr` for a mutable local even when its declared
    /// type is void (both confirmed by AOT build failures -- `emit_assign`
    /// never checks the entry alloca actually exists):
    ///   - `Use(op)`: recovers `effective_dest_ty` from the operand, falling
    ///     back to `ptr` if the operand is ALSO void-typed (chained
    ///     placeholders, e.g. one match-fallback local copied into another).
    ///   - `ConstNone`: always stores a null `ptr` (`None()`/unit sentinel),
    ///     unconditionally, with no dest-type check at all.
    ///
    /// Every other `RValue` arm either has a genuine non-void dest type
    /// already, or explicitly skips the store when `dest_ty == "void"` (the
    /// safe pattern) -- so no override is needed there, and this function
    /// deliberately does NOT guess a size for them (guessing wrong for an
    /// aggregate would under-allocate the slot, trading a build error for a
    /// stack-memory bug -- worse). Returns `None` when neither arm applies.
    /// See the call site in `emit_function_as` for why this exists: it lets
    /// the entry-alloca pass back these locals with a real slot instead of
    /// skipping them outright.
    fn void_local_effective_type(&self, id: u32, func: &MirFunction) -> Option<String> {
        let is_aggregate = |t: &str| t.starts_with('{') || t.starts_with('[') || t.starts_with('%');
        let mut found: Option<String> = None;
        for block in &func.blocks {
            for inst in &block.instructions {
                let Instruction::Assign { dest, value } = inst else {
                    continue;
                };
                if dest.0 != id {
                    continue;
                }
                let effective = match value {
                    RValue::Use(op) => {
                        let val_ty = self.operand_type(op, func);
                        if val_ty == "void" {
                            "ptr".to_string()
                        } else {
                            val_ty
                        }
                    }
                    RValue::ConstNone => "ptr".to_string(),
                    // A void-declared placeholder assigned a literal in one arm
                    // (e.g. `let r = match x { 0 => throw .., _ => "s" }`) needs
                    // its slot sized to that literal, or emit_assign stores into
                    // an un-allocated `%_N.addr` -> LLVM "use of undefined value"
                    // on build (the throw arm now lowers to a real unwind, not a
                    // void assert call, so this placeholder path is newly live).
                    RValue::ConstString(_) => "ptr".to_string(),
                    RValue::ConstInt(_) => "i64".to_string(),
                    RValue::ConstFloat(_) => "double".to_string(),
                    RValue::ConstBool(_) => "i1".to_string(),
                    _ => continue,
                };
                match &found {
                    None => found = Some(effective),
                    // Prefer an aggregate type over a scalar/ptr one if
                    // different assigns disagree -- the aggregate needs
                    // the larger slot; a scalar/ptr slot is a strict
                    // subset in size on every supported 64-bit target.
                    Some(cur) if !is_aggregate(cur) && is_aggregate(&effective) => {
                        found = Some(effective)
                    }
                    _ => {}
                }
            }
        }
        found
    }

    /// `(tuple type, element type)` for element `idx` of a tuple-typed local
    /// whose LLVM type is the plain inline aggregate of its elements.
    fn tuple_elem_llvm_ty(&self, object: &Operand, idx: usize, func: &MirFunction) -> Option<(String, String)> {
        let Operand::Local(id) = object else { return None };
        let ty = &func.locals.iter().find(|l| l.id == *id)?.ty;
        let MirType::Tuple(elems) = ty else { return None };
        let tuple_ty = mir_type_to_llvm(ty);
        if self.local_type(*id) != tuple_ty {
            return None;
        }
        Some((tuple_ty, mir_type_to_llvm(elems.get(idx)?)))
    }

    /// Get the LLVM type for a local from the cached map.
    fn local_type(&self, id: LocalId) -> String {
        self.local_types
            .get(&id.0)
            .cloned()
            .unwrap_or_else(|| "i64".to_string())
    }

    // -----------------------------------------------------------------------
    // Type coercion helpers
    // -----------------------------------------------------------------------

    /// Track the actual LLVM type produced by a temp value.
    fn track_type(&mut self, name: &str, ty: &str) {
        self.value_types.insert(name.to_string(), ty.to_string());
    }

    /// Look up the actual LLVM type of an SSA value.
    /// For `%_N` locals, returns their declared type. For `%tN` temps,
    /// returns the tracked type. For anything else, returns `None`.
    #[allow(dead_code)]
    fn actual_type(&self, value: &str) -> Option<String> {
        // Check tracked temp types first.
        if let Some(ty) = self.value_types.get(value) {
            return Some(ty.clone());
        }
        // Check local types (%_N pattern).
        if let Some(suffix) = value.strip_prefix("%_") {
            if let Ok(id) = suffix.parse::<u32>() {
                return self.local_types.get(&id).cloned();
            }
        }
        None
    }

    /// Coerce a value from one LLVM type to another, emitting the necessary
    /// conversion instruction. Returns the (possibly new) value name.
    fn coerce_value(&mut self, value: &str, from_type: &str, to_type: &str) -> String {
        // Default (signedness-unaware) coercion sign-extends narrow ints, which
        // is correct for signed sources and the historical behavior for every
        // existing caller. Unsigned narrow sources must go through
        // `coerce_value_ext(.., true)` so they ZERO-extend instead.
        self.coerce_value_ext(value, from_type, to_type, false)
    }

    fn coerce_value_ext(
        &mut self,
        value: &str,
        from_type: &str,
        to_type: &str,
        unsigned: bool,
    ) -> String {
        // The caller's from_type comes from MIR, which carries booleans as
        // i64; the SSA value may really be an i1 (a stored comparison read
        // back from a bool local). Trust the tracked type across the
        // i1/i64 divide, or `not b` / `b or c` on a bool VARIABLE emits
        // `icmp ne i64 %v, 0` on an i1 and clang rejects the module.
        let mut from_type = from_type;
        if from_type == "i64" {
            if let Some(real) = self.actual_type(value) {
                if real == "i1" {
                    from_type = "i1";
                }
            }
        }
        // Symmetric trust for narrow ints: a narrow struct field (i8/i16/i32)
        // may have been widened to i64 already at its extract site (the
        // narrow-int field fix tracks the sext result as i64). Re-sexting an
        // i64 as i32 is invalid IR ("defined with type 'i64' but expected
        // 'i32'"), so believe the tracked SSA type over the declared width.
        if matches!(from_type, "i8" | "i16" | "i32") {
            if let Some(real) = self.actual_type(value) {
                if real == "i64" {
                    from_type = "i64";
                }
            }
        }
        if from_type == to_type {
            return value.to_string();
        }
        // Aggregate -> aggregate of the same arity (a tuple literal typed by
        // its literals, `(1, 2, s)` = `{ i64, i64, ptr }`, stored into a
        // `(i32, i32, str)` field): coerce element by element. Without this
        // the mismatched aggregate went into the IR as-is and clang rejected
        // the module.
        if from_type.starts_with('{') && to_type.starts_with('{') {
            let ff = split_aggregate_fields(from_type);
            let tf = split_aggregate_fields(to_type);
            if ff.len() == tf.len() && !ff.is_empty() {
                let mut acc = "undef".to_string();
                for i in 0..ff.len() {
                    let e = self.next_temp();
                    self.emit_line(&format!("  {e} = extractvalue {from_type} {value}, {i}"));
                    let c = self.coerce_value_ext(&e, &ff[i], &tf[i], unsigned);
                    let n = self.next_temp();
                    self.emit_line(&format!("  {n} = insertvalue {to_type} {acc}, {} {c}, {i}", tf[i]));
                    acc = n;
                }
                return acc;
            }
        }
        // void operands cannot be coerced - substitute a typed zero/null.
        // This arises when a MIR local was assigned the result of a
        // void-returning call (try/catch lowering pre-allocates payload
        // slots) and is later read in an expression position.
        if from_type == "void" {
            return match to_type {
                "ptr" => "null".to_string(),
                "double" | "float" => "0.0".to_string(),
                _ => "0".to_string(),
            };
        }
        // Generic integer width conversion: the pair table below misses some
        // combinations (i16<->i64 had none at all). Route every intN->intM
        // through sext/trunc here; i1 stays with its dedicated arms.
        let int_rank = |t: &str| -> Option<u8> {
            match t {
                "i8" => Some(1),
                "i16" => Some(2),
                "i32" => Some(3),
                "i64" => Some(4),
                _ => None,
            }
        };
        if let (Some(rf), Some(rt)) = (int_rank(from_type), int_rank(to_type)) {
            let tmp = self.next_temp();
            if rf < rt {
                // Unsigned narrow sources ZERO-extend (u8 200 -> i64 stays 200,
                // not -56); signed sources sign-extend as before.
                let ext = if unsigned { "zext" } else { "sext" };
                self.emit_line(&format!("  {tmp} = {ext} {from_type} {value} to {to_type}"));
            } else {
                self.emit_line(&format!("  {tmp} = trunc {from_type} {value} to {to_type}"));
            }
            self.track_type(&tmp, to_type);
            return tmp;
        }
        let tmp = self.next_temp();
        match (from_type, to_type) {
            ("i64", "ptr") => {
                self.emit_line(&format!("  {tmp} = inttoptr i64 {value} to ptr"));
                self.track_type(&tmp, "ptr");
            }
            ("ptr", "i64") => {
                self.emit_line(&format!("  {tmp} = ptrtoint ptr {value} to i64"));
                self.track_type(&tmp, "i64");
            }
            ("i64", "double") => {
                self.emit_line(&format!("  {tmp} = bitcast i64 {value} to double"));
                self.track_type(&tmp, "double");
            }
            ("double", "i64") => {
                self.emit_line(&format!("  {tmp} = bitcast double {value} to i64"));
                self.track_type(&tmp, "i64");
            }
            // f32 in a uniform i64 slot (a `_dyn` vtable thunk's parameter or
            // return, a trait object's data word): its 32 bits, zero-extended,
            // like `double`'s bitcast. Without these arms the value went into
            // the IR untouched (`call @f32__wide(float %u0)` with an i64 %u0)
            // and clang rejected any program with `impl Trait for f32`
            // (1.4.1 verifier round 4).
            ("i64", "float") if self.actual_type(value).is_some_and(|t| t == "float") => {
                return value.to_string();
            }
            ("i64", "float") => {
                let bits = self.next_temp();
                self.emit_line(&format!("  {bits} = trunc i64 {value} to i32"));
                self.emit_line(&format!("  {tmp} = bitcast i32 {bits} to float"));
                self.track_type(&tmp, "float");
            }
            ("float", "i64") => {
                let bits = self.next_temp();
                self.emit_line(&format!("  {bits} = bitcast float {value} to i32"));
                self.emit_line(&format!("  {tmp} = zext i32 {bits} to i64"));
                self.track_type(&tmp, "i64");
            }
            // Integer width changes - used by `fn -> i32` returns and i32
            // arithmetic that the rest of the codegen carries as i64.
            ("i64", "i32") => {
                self.emit_line(&format!("  {tmp} = trunc i64 {value} to i32"));
                self.track_type(&tmp, "i32");
            }
            ("i32", "i64") => {
                self.emit_line(&format!("  {tmp} = sext i32 {value} to i64"));
                self.track_type(&tmp, "i64");
            }
            ("i64", "i8") => {
                self.emit_line(&format!("  {tmp} = trunc i64 {value} to i8"));
                self.track_type(&tmp, "i8");
            }
            ("i8", "i64") => {
                self.emit_line(&format!("  {tmp} = sext i8 {value} to i64"));
                self.track_type(&tmp, "i64");
            }
            // Bool conversions - Kryos carries booleans as i64; LLVM `br` and
            // `select` require i1, and the typechecker carries booleans as i64
            // when read from variables.
            ("i64", "i1") => {
                self.emit_line(&format!("  {tmp} = icmp ne i64 {value}, 0"));
                self.track_type(&tmp, "i1");
            }
            ("i1", "i64") => {
                self.emit_line(&format!("  {tmp} = zext i1 {value} to i64"));
                self.track_type(&tmp, "i64");
            }
            ("i32", "i1") => {
                self.emit_line(&format!("  {tmp} = icmp ne i32 {value}, 0"));
                self.track_type(&tmp, "i1");
            }
            ("i1", "i32") => {
                self.emit_line(&format!("  {tmp} = zext i1 {value} to i32"));
                self.track_type(&tmp, "i32");
            }
            // i32 <-> ptr: widen/narrow via i64.
            ("i32", "ptr") => {
                let wide = self.next_temp();
                self.emit_line(&format!("  {wide} = sext i32 {value} to i64"));
                self.emit_line(&format!("  {tmp} = inttoptr i64 {wide} to ptr"));
                self.track_type(&tmp, "ptr");
            }
            ("ptr", "i32") => {
                let wide = self.next_temp();
                self.emit_line(&format!("  {wide} = ptrtoint ptr {value} to i64"));
                self.emit_line(&format!("  {tmp} = trunc i64 {wide} to i32"));
                self.track_type(&tmp, "i32");
            }
            // i32 <-> double.
            ("i32", "double") => {
                self.emit_line(&format!("  {tmp} = sitofp i32 {value} to double"));
                self.track_type(&tmp, "double");
            }
            ("double", "i32") => {
                self.emit_line(&format!(
                    "  {tmp} = call i32 @llvm.fptosi.sat.i32.f64(double {value})"
                ));
                self.track_type(&tmp, "i32");
            }
            (from, "i64") if from.starts_with('%') || from.starts_with('{') => {
                // Struct/aggregate → i64. Two cases:
                //
                // MULTI-FIELD aggregate: this value is being stored into a
                // pointer-sized slot (array element, map value, etc.). The
                // read side (RValue::Index/Field on an aggregate dest) does
                // `inttoptr i64 raw; load %T, ptr` - i.e. it expects the i64
                // to be a POINTER to a heap copy of the struct. So we must BOX
                // it: heap-allocate, store the aggregate, return the pointer
                // as i64. The old code did `extractvalue ..., 0` (field 0
                // only), which stored a single field's value where a pointer
                // was expected -> `load` from a tiny integer address ->
                // segfault. This was THE stage-2 array-of-struct corruption.
                //
                // SINGLE-FIELD newtype: keep the by-value `extractvalue 0`
                // semantics (dyn-trait lowering depends on it).
                let nfields: Option<usize> = if let Some(name) = from.strip_prefix('%') {
                    self.struct_defs.get(name).map(|fields| fields.len())
                } else {
                    // inline aggregate `{a, b, ...}`: multi-field iff it has a
                    // top-level comma. Conservative: treat any comma as multi.
                    Some(if from.contains(',') { 2 } else { 1 })
                };
                if nfields.is_some_and(|n| n > 1) {
                    let size_ptr = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_ptr} = getelementptr {from}, ptr null, i64 1"
                    ));
                    let size_int = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_int} = ptrtoint ptr {size_ptr} to i64"
                    ));
                    let heap_i64 = self.next_temp();
                    self.emit_line(&format!(
                        "  {heap_i64} = call i64 @kryos_arc_alloc_i64(i64 {size_int})"
                    ));
                    let heap_ptr = self.next_temp();
                    self.emit_line(&format!(
                        "  {heap_ptr} = inttoptr i64 {heap_i64} to ptr"
                    ));
                    self.emit_line(&format!("  store {from} {value}, ptr {heap_ptr}"));
                    self.track_type(&heap_i64, "i64");
                    return heap_i64;
                }
                let field0_llvm_ty = if let Some(name) = from.strip_prefix('%') {
                    self.struct_defs
                        .get(name)
                        .and_then(|fields| fields.first())
                        .map(|(_, t)| mir_type_to_llvm(t))
                } else {
                    None
                };
                self.emit_line(&format!(
                    "  {tmp} = extractvalue {from} {value}, 0"
                ));
                match field0_llvm_ty.as_deref() {
                    Some("ptr") => {
                        self.track_type(&tmp, "ptr");
                        let i = self.next_temp();
                        self.emit_line(&format!("  {i} = ptrtoint ptr {tmp} to i64"));
                        self.track_type(&i, "i64");
                        return i;
                    }
                    Some(narrow) if narrow == "i8" || narrow == "i16" || narrow == "i32" => {
                        self.track_type(&tmp, narrow);
                        let i = self.next_temp();
                        self.emit_line(&format!("  {i} = sext {narrow} {tmp} to i64"));
                        self.track_type(&i, "i64");
                        return i;
                    }
                    Some("double") | Some("float") => {
                        // Float field stored as i64 via bitcast.
                        let ft = field0_llvm_ty.as_deref().unwrap();
                        self.track_type(&tmp, ft);
                        let i = self.next_temp();
                        self.emit_line(&format!("  {i} = bitcast {ft} {tmp} to i64"));
                        self.track_type(&i, "i64");
                        return i;
                    }
                    _ => {
                        // i64 or unknown: track as i64 and pass through.
                        self.track_type(&tmp, "i64");
                    }
                }
            }
            (from, "ptr") if from.starts_with('%') || from.starts_with('{') => {
                // Struct/aggregate → ptr. A MULTI-FIELD aggregate flowing into
                // a pointer slot must be BOXED (heap copy, pointer returned),
                // mirroring the struct→i64 case. The old `extractvalue 0 +
                // inttoptr` produced a pointer out of field 0's value -> wild
                // pointer -> segfault/garbage. Single-field newtypes keep the
                // field-0 unwrap.
                let nfields: Option<usize> = if let Some(name) = from.strip_prefix('%') {
                    self.struct_defs.get(name).map(|fields| fields.len())
                } else {
                    Some(if from.contains(',') { 2 } else { 1 })
                };
                if nfields.is_some_and(|n| n > 1) {
                    let size_ptr = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_ptr} = getelementptr {from}, ptr null, i64 1"
                    ));
                    let size_int = self.next_temp();
                    self.emit_line(&format!(
                        "  {size_int} = ptrtoint ptr {size_ptr} to i64"
                    ));
                    let heap_i64 = self.next_temp();
                    self.emit_line(&format!(
                        "  {heap_i64} = call i64 @kryos_arc_alloc_i64(i64 {size_int})"
                    ));
                    self.emit_line(&format!("  {tmp} = inttoptr i64 {heap_i64} to ptr"));
                    self.emit_line(&format!("  store {from} {value}, ptr {tmp}"));
                    self.track_type(&tmp, "ptr");
                    return tmp;
                }
                let f0 = self.next_temp();
                self.emit_line(&format!(
                    "  {f0} = extractvalue {from} {value}, 0"
                ));
                self.emit_line(&format!("  {tmp} = inttoptr i64 {f0} to ptr"));
                self.track_type(&tmp, "ptr");
            }
            ("i64", to) if to.starts_with('%') || to.starts_with('{') => {
                // i64 -> aggregate: the inverse of the aggregate->i64 box arm
                // above. A MULTI-FIELD aggregate was boxed (the i64 is a pointer
                // to a heap copy), so unbox via inttoptr + load. A SINGLE-FIELD
                // newtype was passed by value (the i64 IS field 0), so rebuild
                // via insertvalue. Without this arm an i64 produced by a
                // collection get whose element/value type is an aggregate (e.g.
                // a `map<_, Struct>` value via kryos_map_get) was used directly
                // as the aggregate -> garbage on the LLVM backend (the Cranelift
                // JIT happened to tolerate it). Mirrors the array element read.
                let nfields: Option<usize> = if let Some(name) = to.strip_prefix('%') {
                    self.struct_defs.get(name).map(|fields| fields.len())
                } else {
                    Some(if to.contains(',') { 2 } else { 1 })
                };
                if nfields.is_none_or(|n| n > 1) {
                    // A null box (`m["missing"]` of a struct/enum-valued map)
                    // reads as the all-zero value instead of segfaulting.
                    let p = self.next_temp();
                    self.emit_line(&format!("  {p} = inttoptr i64 {value} to ptr"));
                    let isnull = self.next_temp();
                    self.emit_line(&format!("  {isnull} = icmp eq ptr {p}, null"));
                    let src = self.next_temp();
                    self.emit_line(&format!(
                        "  {src} = select i1 {isnull}, ptr @__kryos_zero_box, ptr {p}"
                    ));
                    self.emit_line(&format!("  {tmp} = load {to}, ptr {src}"));
                    self.track_type(&tmp, to);
                } else {
                    // The field's type as the struct declares it
                    // (emit_struct_type_decls uses sig_ty_to_llvm): an enum
                    // field is `{ i64, i64 }` there, not `i64` (1.4.1 round 12).
                    let f0ty = if let Some(name) = to.strip_prefix('%') {
                        self.struct_defs
                            .get(name)
                            .and_then(|fields| fields.first())
                            .map(|(_, t)| self.sig_ty_to_llvm(t))
                            .unwrap_or_else(|| "i64".to_string())
                    } else {
                        "i64".to_string()
                    };
                    let fv = self.coerce_value(value, "i64", &f0ty);
                    self.emit_line(&format!(
                        "  {tmp} = insertvalue {to} undef, {f0ty} {fv}, 0"
                    ));
                    self.track_type(&tmp, to);
                }
            }
            // General integer width change between LLVM iN types not covered by
            // the explicit arms above (e.g. i16<->i64, i128<->i64, i16->i32).
            // Without this, a narrow int (e.g. `x as i16`) passed where i64 is
            // expected - like `to_string(x as i16)` - was emitted unchanged,
            // producing `call ...(i64 %v)` with %v actually i16, which clang
            // rejects. Signedness is not tracked at the LLVM type level, so
            // widen with sext (matching the existing i8/i32 arms); narrow with
            // trunc. i1 (bool) is handled by the explicit arms above.
            (a, b)
                if a != "i1"
                    && b != "i1"
                    && a.strip_prefix('i').and_then(|n| n.parse::<u32>().ok()).is_some()
                    && b.strip_prefix('i').and_then(|n| n.parse::<u32>().ok()).is_some() =>
            {
                let aw = a[1..].parse::<u32>().unwrap_or(64);
                let bw = b[1..].parse::<u32>().unwrap_or(64);
                if aw < bw {
                    self.emit_line(&format!("  {tmp} = sext {a} {value} to {b}"));
                } else {
                    self.emit_line(&format!("  {tmp} = trunc {a} {value} to {b}"));
                }
                self.track_type(&tmp, b);
            }
            _ => return value.to_string(), // no conversion needed/possible
        }
        tmp
    }

    /// Emit an identity copy that works for any LLVM type (not just integer types).
    /// For `ptr` types, uses `getelementptr i8, ptr {val}, i64 0` instead of
    /// the illegal `add ptr {val}, 0`.
    /// For `double` types, uses `fadd double {val}, -0.0` (x + -0.0 == x for every x incl. -0.0; +0.0 would flip -0.0 to +0.0).
    /// For integer types, uses `add {ty} {val}, 0`.
    fn emit_identity_copy(&mut self, target: &str, ty: &str, val: &str) {
        if ty == "ptr" {
            self.emit_line(&format!("  {target} = getelementptr i8, ptr {val}, i64 0"));
            self.track_type(target, "ptr");
        } else if ty == "void" {
            // Void-typed locals are unrepresentable in LLVM as first-class values.
            // The source value usually came from a runtime call returning ptr.
            // Treat as ptr identity copy. Track as ptr so subsequent uses are sound.
            self.emit_line(&format!("  {target} = getelementptr i8, ptr {val}, i64 0"));
            self.track_type(target, "ptr");
        } else if is_float_type(ty) {
            self.emit_line(&format!("  {target} = fadd {ty} {val}, -0.0"));
            self.track_type(target, ty);
        } else if ty.starts_with('%') || ty.starts_with('{') {
            // Named struct types and inline aggregate types do not support
            // `add ty x, 0`. Use `select` on a true constant - LLVM optimizes
            // this away, but it is type-correct for any first-class value.
            self.emit_line(&format!(
                "  {target} = select i1 true, {ty} {val}, {ty} {val}"
            ));
            self.track_type(target, ty);
        } else {
            self.emit_line(&format!("  {target} = add {ty} {val}, 0"));
            self.track_type(target, ty);
        }
    }

    // -----------------------------------------------------------------------
    // Temp counter
    // -----------------------------------------------------------------------

    fn next_temp(&mut self) -> String {
        let t = format!("%t{}", self.temp_counter);
        self.temp_counter += 1;
        t
    }

    /// True when EVERY `Instruction::Assign` to `local_id` anywhere in `func`
    /// is a direct `RValue::EnumVariant` construction (and at least one such
    /// assignment exists). A local meeting this bar can never hold an alias
    /// of an existing box -- a freshly-constructed SSA aggregate has no
    /// other owner by definition, since `RValue::EnumVariant` construction
    /// (5c611fa) already gives it independent references to its own
    /// heap-typed fields. Used to skip a redundant, leak-causing dup at a
    /// push aggregate-boxing site (see its call site's comment). A local fed
    /// from ANY other source (call return, container read, reassignment
    /// from another local, ...) conservatively returns false, since it may
    /// be aliasing something else.
    fn local_is_always_fresh_enum_construction(&self, local_id: LocalId, func: &MirFunction) -> bool {
        let mut found_any = false;
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::Assign { dest, value } = inst {
                    if *dest == local_id {
                        found_any = true;
                        if !matches!(value, RValue::EnumVariant { .. }) {
                            return false;
                        }
                    }
                }
            }
        }
        found_any
    }

    /// If `src` is an `@copy` struct local with heap-backed fields, rebuild
    /// the aggregate value with cloned str/array/map fields (and retained
    /// fn/shared fields) so the copy owns its own data. Mirrors the Cranelift
    /// backend's `emit_struct_deep_copy` on assignment; nested struct fields
    /// stay shared (H21). Returns the (possibly new) SSA value name.
    fn maybe_deep_copy_struct_fields(
        &mut self,
        val: &str,
        src: LocalId,
        func: &MirFunction,
        dest_ty: &str,
    ) -> String {
        // Only aggregate-valued destinations (`%Name`) carry fields here.
        if !dest_ty.starts_with('%') {
            return val.to_string();
        }
        let Some(sname) = func.locals.iter().find(|l| l.id == src).and_then(|l| match &l.ty {
            MirType::Struct(n) => Some(n.clone()),
            _ => None,
        }) else {
            return val.to_string();
        };
        if !self.copy_structs.contains(&sname) {
            return val.to_string();
        }
        self.clone_struct_heap_fields(val, &sname, dest_ty)
    }

    /// Rebuild aggregate `val` (an in-register `dest_ty` struct value, named
    /// `sname`) with its heap-owning fields (str/array/map cloned, fn/shared
    /// retained) replaced by independent copies. Extracted from the body of
    /// `maybe_deep_copy_struct_fields` so a SECOND, UNGATED caller --
    /// `RValue::Closure`'s struct-capture box (see its call site) -- can
    /// reuse the exact same per-field logic without the `@copy` gate: a
    /// closure's captured-struct independent copy must be deep regardless of
    /// whether the struct is `@copy`, or a heap-owning field (e.g. an
    /// `[i64]`/`str` field) stays ALIASED with the outer variable's own
    /// field, and an in-place mutation of it (like `push`, which grows the
    /// array's buffer in place rather than allocating fresh) is then visible
    /// through BOTH the closure's copy and the outer variable -- an isolation
    /// leak distinct from (and not fixed by) `mutated_capture_ptr_slot`'s
    /// container-level independence. No `needs_work` short-circuit here: the
    /// caller already knows the destination is an aggregate; scanning fields
    /// again would just duplicate the loop below for structs with no heap
    /// fields, which is already a no-op per-field (the `_ => {}` arm).
    fn clone_struct_heap_fields(&mut self, val: &str, sname: &str, dest_ty: &str) -> String {
        let Some(fields) = self.struct_defs.get(sname).cloned() else {
            return val.to_string();
        };
        let mut cur = val.to_string();
        for (idx, (_, fty)) in fields.iter().enumerate() {
            let fty_ll = self.sig_ty_to_llvm(fty);
            match fty {
                MirType::Str | MirType::Array(_, _) => {
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {fv} = extractvalue {dest_ty} {cur}, {idx}"
                    ));
                    let fp = self.coerce_value(&fv, &fty_ll, "ptr");
                    let cl = self.next_temp();
                    if let MirType::Array(elem, _) = fty {
                        // The copy's array must own its elements: a plain
                        // `kryos_array_clone` copies the buffer only, so the
                        // copy's element-aware release (a closure assigning
                        // the captured struct's array field) freed strings
                        // the original array still held (AOT, real frees).
                        // Kinds as `array_elem_dup_kind` in kryos-mir.
                        let kind = array_dup_kind(elem.as_ref());
                        self.emit_line(&format!("  {cl} = call ptr @kryos_array_dup(ptr {fp}, i64 {kind})"));
                    } else {
                        self.emit_line(&format!("  {cl} = call ptr @kryos_string_clone(ptr {fp})"));
                    }
                    let back = self.coerce_value(&cl, "ptr", &fty_ll);
                    let nv = self.next_temp();
                    self.emit_line(&format!(
                        "  {nv} = insertvalue {dest_ty} {cur}, {fty_ll} {back}, {idx}"
                    ));
                    cur = nv;
                }
                MirType::Map { .. } => {
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {fv} = extractvalue {dest_ty} {cur}, {idx}"
                    ));
                    let fh = self.coerce_value(&fv, &fty_ll, "i64");
                    let cl = self.next_temp();
                    self.emit_line(&format!("  {cl} = call i64 @kryos_map_clone(i64 {fh})"));
                    let back = self.coerce_value(&cl, "i64", &fty_ll);
                    let nv = self.next_temp();
                    self.emit_line(&format!(
                        "  {nv} = insertvalue {dest_ty} {cur}, {fty_ll} {back}, {idx}"
                    ));
                    cur = nv;
                }
                MirType::Function { .. } | MirType::Shared(_) | MirType::DynTrait(_) => {
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {fv} = extractvalue {dest_ty} {cur}, {idx}"
                    ));
                    let fp = self.coerce_value(&fv, &fty_ll, "ptr");
                    self.emit_line(&format!("  call void @kryos_arc_retain(ptr {fp})"));
                }
                _ => {}
            }
        }
        cur
    }

    /// Deep-copy the heap-owning fields of a struct value produced by the
    /// `__kryos_struct_index_clone` marker (`push(dest_arr,
    /// struct_index_or_field_read)` -- see the call site in `emit_assign`
    /// and `kryos-mir/src/lower.rs`). Unlike `maybe_deep_copy_struct_fields`
    /// (gated to `@copy` structs, whose OWN drop is a no-op -- so a shallow,
    /// unretained field clone there merely leaks, never double-frees), this
    /// runs for ANY struct (no `copy_structs` gate, matching Cranelift's
    /// unconditional `emit_struct_deep_copy`) because an ordinary struct
    /// really is dropped -- both the source container's copy and this one.
    /// A bare aggregate `load`/`extractvalue` already gives `val` its own
    /// independent SSA value, but a heap-owning field's bytes are a POINTER;
    /// copying those bytes verbatim aliases the SAME array/string/map the
    /// source struct still owns. Retain/clone each such field so the two
    /// owners each hold an independent reference:
    ///   - `str`/`map`: `kryos_string_clone`/`kryos_map_clone` are refcount
    ///     retains (bump + return same pointer) -- always safe.
    ///   - array: `kryos_array_dup` (NOT the bare `kryos_array_clone` used
    ///     in `maybe_deep_copy_struct_fields`) -- it allocates an
    ///     independent header AND retains the array's own elements per
    ///     `elem_kind`, so a `[str]`/`[[T]]`/`[map]` field's inner elements
    ///     don't alias between the two arrays (a plain header clone would
    ///     leave both arrays' drops freeing the same un-retained elements
    ///     -- the exact double-free this function closes).
    ///   - `fn`/`Shared<T>`: `kryos_arc_retain`.
    ///   - nested struct: recurse (see below) when the inner struct itself
    ///     owns heap fields; otherwise untouched. Cranelift's H21 rule
    ///     ("share nested @copy struct fields") is only safe when the
    ///     nested struct's OWN drop is a no-op (`@copy`); an ordinary
    ///     (non-`@copy`) nested struct with its own str/array/map field is
    ///     dropped for real by BOTH the source's and destination's Big-level
    ///     drop, so a bare inline-aggregate share aliases that nested
    ///     field's heap data the exact same way the top-level fields did --
    ///     recursing here closes that one-level-deeper instance of the same
    ///     bug class instead of reproducing Cranelift's narrower rule.
    fn deep_copy_struct_index_clone(&mut self, val: &str, sname: &str, dest_ty: &str) -> String {
        if !dest_ty.starts_with('%') {
            return val.to_string();
        }
        let Some(fields) = self.struct_defs.get(sname).cloned() else {
            return val.to_string();
        };
        let needs_work = fields.iter().any(|(_, t)| match t {
            MirType::Str
            | MirType::Array(_, _)
            | MirType::Map { .. }
            | MirType::Function { .. }
            | MirType::Shared(_)
            | MirType::DynTrait(_) => true,
            MirType::Struct(inner) => self.struct_has_heap_fields(inner),
            MirType::Enum(inner) => self.enum_shareable(inner),
            MirType::Tuple(_) => true,
            _ => false,
        });
        if !needs_work {
            return val.to_string();
        }
        let mut cur = val.to_string();
        for (idx, (_, fty)) in fields.iter().enumerate() {
            let fty_ll = self.sig_ty_to_llvm(fty);
            // A tuple field: the copy keeps the same element handles, so it
            // takes its own reference to each (the struct drop releases them).
            if let MirType::Tuple(tes) = fty {
                if fty_ll.starts_with('{') {
                    let tes = tes.clone();
                    let buf = self.next_temp();
                    self.emit_line(&format!("  {buf} = alloca {dest_ty}"));
                    self.emit_line(&format!("  store {dest_ty} {cur}, ptr {buf}"));
                    let gep = self.next_temp();
                    self.emit_line(&format!(
                        "  {gep} = getelementptr {dest_ty}, ptr {buf}, i32 0, i32 {idx}"
                    ));
                    self.emit_tuple_share(&gep, &fty_ll, &tes);
                }
                continue;
            }
            // A shareable enum field: the copy keeps the same payload words,
            // so it needs its own reference to each (skipped before -- the
            // copy and the source both freed the payload: `let w = w0;
            // return w` double-freed on AOT).
            if let MirType::Enum(inner) = fty {
                if self.enum_shareable(inner) {
                    let inner = inner.clone();
                    let buf = self.next_temp();
                    self.emit_line(&format!("  {buf} = alloca {dest_ty}"));
                    self.emit_line(&format!("  store {dest_ty} {cur}, ptr {buf}"));
                    let gep = self.next_temp();
                    self.emit_line(&format!(
                        "  {gep} = getelementptr {dest_ty}, ptr {buf}, i32 0, i32 {idx}"
                    ));
                    self.emit_enum_share_payload(&gep, &inner);
                }
                continue;
            }
            match fty {
                MirType::Str => {
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {fv} = extractvalue {dest_ty} {cur}, {idx}"
                    ));
                    let fp = self.coerce_value(&fv, &fty_ll, "ptr");
                    let cl = self.next_temp();
                    self.emit_line(&format!("  {cl} = call ptr @kryos_string_clone(ptr {fp})"));
                    let back = self.coerce_value(&cl, "ptr", &fty_ll);
                    let nv = self.next_temp();
                    self.emit_line(&format!(
                        "  {nv} = insertvalue {dest_ty} {cur}, {fty_ll} {back}, {idx}"
                    ));
                    cur = nv;
                }
                MirType::Array(elem_ty, _) => {
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {fv} = extractvalue {dest_ty} {cur}, {idx}"
                    ));
                    let fp = self.coerce_value(&fv, &fty_ll, "ptr");
                    // Same elem_kind scheme as emit_aggregate_struct's
                    // struct-literal array-field clone (4a804f2): 1 for
                    // refcounted elements (str/array/map) that need their
                    // own retain, 0 for scalars (kryos_array_dup degenerates
                    // to a plain header clone in that case).
                    // A STRUCT element is shared by a header clone too, so it
                    // needs its own owner. Without this, `struct Tree { kids:
                    // [Tree] }` corrupted the heap: the struct literal cloned
                    // the array, then the source array's drop freed the
                    // element boxes the new field still pointed at. An enum
                    // or closure element too: a copy of `PA { es: [E.A(s)]
                    // }` left the copy's elements to the source's drop.
                    let elem_kind = array_dup_kind(elem_ty.as_ref());
                    let cl = self.next_temp();
                    self.emit_line(&format!(
                        "  {cl} = call ptr @kryos_array_dup(ptr {fp}, i64 {elem_kind})"
                    ));
                    let back = self.coerce_value(&cl, "ptr", &fty_ll);
                    let nv = self.next_temp();
                    self.emit_line(&format!(
                        "  {nv} = insertvalue {dest_ty} {cur}, {fty_ll} {back}, {idx}"
                    ));
                    cur = nv;
                }
                MirType::Map { .. } => {
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {fv} = extractvalue {dest_ty} {cur}, {idx}"
                    ));
                    let fh = self.coerce_value(&fv, &fty_ll, "i64");
                    let cl = self.next_temp();
                    self.emit_line(&format!("  {cl} = call i64 @kryos_map_clone(i64 {fh})"));
                    let back = self.coerce_value(&cl, "i64", &fty_ll);
                    let nv = self.next_temp();
                    self.emit_line(&format!(
                        "  {nv} = insertvalue {dest_ty} {cur}, {fty_ll} {back}, {idx}"
                    ));
                    cur = nv;
                }
                MirType::Function { .. } | MirType::Shared(_) | MirType::DynTrait(_) => {
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {fv} = extractvalue {dest_ty} {cur}, {idx}"
                    ));
                    let fp = self.coerce_value(&fv, &fty_ll, "ptr");
                    self.emit_line(&format!("  call void @kryos_arc_retain(ptr {fp})"));
                }
                MirType::Struct(inner_name)
                    // Inline-embedded nested struct (see emit_struct_drop's
                    // layout comment): only recurse when it transitively
                    // owns heap fields worth cloning; a scalar-only or
                    // already-`@copy`-shared inner struct is left as a plain
                    // by-value share (matching Cranelift H21 for that case).
                    if self.struct_has_heap_fields(inner_name) => {
                        let fv = self.next_temp();
                        self.emit_line(&format!(
                            "  {fv} = extractvalue {dest_ty} {cur}, {idx}"
                        ));
                        let cloned_inner =
                            self.deep_copy_struct_index_clone(&fv, inner_name, &fty_ll);
                        let nv = self.next_temp();
                        self.emit_line(&format!(
                            "  {nv} = insertvalue {dest_ty} {cur}, {fty_ll} {cloned_inner}, {idx}"
                        ));
                        cur = nv;
                    }
                _ => {}
            }
        }
        cur
    }

    /// Transitively checks whether struct `sname` (or any struct nested
    /// inline inside it) has a heap-owning field (str/array/map/fn/shared).
    /// Struct field nesting cannot cycle (fields are embedded by VALUE, so a
    /// struct containing itself would be infinite-sized and is rejected
    /// earlier in the pipeline), so plain recursion terminates.
    fn struct_has_heap_fields(&self, sname: &str) -> bool {
        let Some(fields) = self.struct_defs.get(sname) else {
            return false;
        };
        fields.iter().any(|(_, t)| match t {
            MirType::Str
            | MirType::Array(_, _)
            | MirType::Map { .. }
            | MirType::Function { .. }
            | MirType::Shared(_)
            | MirType::DynTrait(_) => true,
            MirType::Struct(inner) => self.struct_has_heap_fields(inner),
            MirType::Enum(inner) => self.enum_shareable(inner),
            // A tuple field (as deep_copy_struct_index_clone's own check): a
            // nested struct whose only heap field was a tuple was copied bit
            // for bit, so both copies released the tuple's elements.
            MirType::Tuple(_) => true,
            _ => false,
        })
    }

    /// Rounds 63-64: the locals the exception early return releases - the
    /// set the Cranelift backend's `exception_cleanup_locals` releases. Owned
    /// (not borrowed, not a written-back capture), named or a hold MIR lists
    /// in `exception_hold_locals` (a `for` loop's iterable, a parameter the
    /// function owns), of a releasable type. A map, tuple or `dyn` counts
    /// only where the function itself drops it: MIR keeps those drops only
    /// where the function is the one owner. An `@copy` struct counts where
    /// its `Drop` frees something (`owned_copy_locals`).
    /// Each gets a `%_N.excl` slot of its own LLVM type, struct and enum
    /// aggregates included, and a `%_N.exf` live flag that every `Drop`
    /// clears, so nothing is released twice.
    fn exception_cleanup_locals(&self, func: &MirFunction) -> Vec<(u32, MirType)> {
        let attrs = &func.attributes;
        let hold: HashSet<u32> = attrs.exception_hold_locals.iter().copied().collect();
        let dropped = kryos_mir::ir::dropped_local_ids(func);
        // A param with no `Drop` at all (partly moved out) stays the caller's.
        let skip: HashSet<u32> = func
            .params
            .iter()
            .map(|p| p.local.0)
            .filter(|id| !(hold.contains(id) && dropped.contains(id)))
            .chain(attrs.non_owned_locals.iter().copied())
            .chain(attrs.mutated_scalar_writeback_pairs.iter().map(|p| p.1))
            .collect();
        // Round 65: a local a `return` moves out is owned until then, too.
        let mut owned = dropped.clone();
        owned.extend(kryos_mir::ir::returned_local_ids(func));
        func.locals
            .iter()
            .filter(|l| !skip.contains(&l.id.0) && !self.stackable_locals.contains(&l.id.0))
            .filter(|l| l.name.is_some() || hold.contains(&l.id.0))
            .filter(|l| kryos_mir::ir::exception_cleanup_kind(&l.ty, owned.contains(&l.id.0)))
            .filter(|l| match &l.ty {
                MirType::Struct(name) => !self.copy_structs.contains(name) || self.owned_copy_locals.contains(&l.id.0),
                _ => true,
            })
            .filter(|l| !matches!(self.local_type(l.id).as_str(), "void" | ""))
            .map(|l| (l.id.0, l.ty.clone()))
            .collect()
    }

    fn exc_slot_of(&self, id: LocalId, func: &MirFunction) -> bool {
        self.exc_cleanup_fn == func.name && self.exc_cleanup_locals.iter().any(|(l, _)| *l == id.0)
    }

    /// Keep a cleanup local's `%_N.excl` slot equal to its current value and
    /// mark it live.
    fn mirror_exc_slot(&mut self, id: LocalId, func: &MirFunction) {
        if !self.exc_slot_of(id, func) {
            return;
        }
        let op = Operand::Local(id);
        let lty = self.local_type(id);
        let oty = self.operand_type(&op, func);
        if oty == "void" {
            return;
        }
        let v = self.operand_to_llvm(&op, func);
        let v = if oty == lty { v } else { self.coerce_value(&v, &oty, &lty) };
        self.emit_line(&format!("  store {lty} {v}, ptr %_{}.excl", id.0));
        self.emit_line(&format!("  store i1 true, ptr %_{}.exf", id.0));
    }

    /// Release a local's value `val` by its MIR type: the body of the
    /// `Instruction::Drop` arm, also run for each live cleanup local by the
    /// exception early return (1.4.1 round 64, so both release alike).
    fn emit_local_drop_value(&mut self, local: LocalId, val: &str, func: &MirFunction) {
        let local_ty = func.locals.iter().find(|l| l.id == local).map(|l| l.ty.clone());
        match local_ty.as_ref() {
            Some(MirType::Str) => {
                self.emit_line(&format!("  call void @kryos_string_free(ptr {val})"));
            }
            Some(MirType::Array(ref elem_ty, _)) => {
                let et = elem_ty.as_ref().clone();
                self.emit_array_drop(val, &et, func);
            }
            Some(MirType::Function { .. }) | Some(MirType::Shared(_)) => {
                self.emit_line(&format!("  call void @kryos_arc_release(ptr {val})"));
            }
            // A trait object is an ARC fat box; the last release runs
            // `kryos_dyn_drop`, which releases the data it owns.
            Some(MirType::DynTrait(_)) => {
                let local_llvm = self.local_type(local);
                let p = self.coerce_value(val, &local_llvm, "ptr");
                self.emit_line(&format!("  call void @kryos_arc_release(ptr {p})"));
            }
            Some(MirType::Map { key, value }) => {
                // A map local is already an i64 handle (MirType::Map -> i64),
                // so pass it straight to free; ptrtoint-ing it would treat an
                // i64 as a ptr and fail LLVM verification.
                //
                // `kryos_map_free` alone is type-erased: it frees the
                // entries buffer + header but has no idea an occupied
                // entry's key/value i64 is actually a heap pointer
                // (e.g. the string `kryos_map_insert_str` deep-copies
                // per key) -- that content leaked unconditionally.
                // Route through the type-aware free whenever key or
                // value is heap-typed; scalar-only maps keep calling
                // the plain free (identical codegen to before).
                let (key, value) = (key.as_ref().clone(), value.as_ref().clone());
                self.emit_map_free(val, &key, &value);
            }
            Some(MirType::Struct(name)) => {
                // @copy structs are passed by value and share field pointers;
                // do not free them here -- the original owner will free.
                if self.copy_structs.contains(name) {
                    // An @copy struct that solely owns its value
                    // (copy_own): free the str fields it cloned. Only
                    // an in-register aggregate carries them here.
                    let local_llvm = self.local_type(local);
                    if self.owned_copy_locals.contains(&local.0)
                        && local_llvm.starts_with('%')
                    {
                        let agg = local_llvm;
                        let buf = self.next_temp();
                        self.emit_line(&format!("  {buf} = alloca {agg}"));
                        self.emit_line(&format!("  store {agg} {val}, ptr {buf}"));
                        let name = name.clone();
                        self.emit_struct_drop(&buf, &name, func);
                        // A drop on a path where the local is stale
                        // (declared in one arm, dropped at the join or
                        // at the end of a loop body) must free nothing.
                        if self.mutable_locals.contains(&local.0) {
                            self.emit_line(&format!(
                                "  store {agg} zeroinitializer, ptr %_{}.addr",
                                local.0
                            ));
                        }
                    }
                } else {
                    let local_llvm = self.local_type(local);
                    if local_llvm.starts_with('%') {
                        // SSA aggregate struct value - spill to alloca to
                        // give emit_struct_drop a ptr; do not free the alloca.
                        let agg = local_llvm;
                        let buf = self.next_temp();
                        self.emit_line(&format!("  {buf} = alloca {agg}"));
                        self.emit_line(&format!("  store {agg} {val}, ptr {buf}"));
                        self.emit_struct_drop(&buf, name, func);
                    } else {
                        // Boxed struct: honor the owner count like
                        // `__kryos_drop_<T>` does, or a box another
                        // owner retained (STRUCT_SHARE_FN) has its
                        // fields freed under that owner.
                        let uid = self.temp_counter;
                        self.temp_counter += 1;
                        let sh = self.next_temp();
                        let is_sh = self.next_temp();
                        self.emit_line(&format!(
                            "  {sh} = call i64 @kryos_struct_release_shared(ptr {val})"
                        ));
                        self.emit_line(&format!("  {is_sh} = icmp ne i64 {sh}, 0"));
                        self.emit_line(&format!(
                            "  br i1 {is_sh}, label %sdrop_skip_{uid}, label %sdrop_own_{uid}"
                        ));
                        self.emit_line(&format!("sdrop_own_{uid}:"));
                        self.emit_struct_drop(val, name, func);
                        self.emit_line(&format!("  call void @kryos_free(ptr {val})"));
                        self.emit_line(&format!("  br label %sdrop_skip_{uid}"));
                        self.emit_line(&format!("sdrop_skip_{uid}:"));
                    }
                }
            }
            Some(MirType::Tuple(elems)) => {
                // MIR keeps a tuple's Drop only where the tuple has
                // one owner (strip_escaping_tuple_drops).
                let local_llvm = self.local_type(local);
                if local_llvm.starts_with('{') {
                    let buf = self.next_temp();
                    self.emit_line(&format!("  {buf} = alloca {local_llvm}"));
                    self.emit_line(&format!("  store {local_llvm} {val}, ptr {buf}"));
                    let elems = elems.clone();
                    self.emit_tuple_drop(&buf, &local_llvm, &elems, func);
                }
            }
            Some(MirType::Enum(name)) => {
                // emit_enum_drop expects a ptr to enum data.
                // - If the local is held as an SSA aggregate (or as
                //   storage backing an alloca, i.e. mutable), the
                //   buffer is stack-allocated - drop the payload but
                //   do NOT free the buffer.
                // - Otherwise the enum is heap-allocated via malloc
                //   and the buffer itself must be freed.
                let local_llvm = self.local_type(local);
                if local_llvm.starts_with('{') {
                    // Aggregate value. If this is a mutable local, the
                    // buffer is already %_N.addr (stack); otherwise spill.
                    if self.mutable_locals.contains(&local.0) {
                        let buf = format!("%_{}.addr", local.0);
                        self.emit_enum_drop_payload(&buf, name, func);
                    } else {
                        let max = self.enum_max_fields(name);
                        let agg = self.enum_llvm_type(name, max);
                        let buf = self.next_temp();
                        self.emit_line(&format!("  {buf} = alloca {agg}"));
                        self.emit_line(&format!("  store {agg} {val}, ptr {buf}"));
                        self.emit_enum_drop_payload(&buf, name, func);
                    }
                } else {
                    // Heap-allocated enum via malloc - free after drop.
                    self.emit_enum_drop(val, name, func);
                }
            }
            _ => {
                self.emit_line("  ; drop (no-op)");
            }
        }
    }

    /// Emit a pending-exception check after a user-function call: if the
    /// thread-local exception flag is set, return a default value so the
    /// exception keeps unwinding; `main`'s returns report it (see
    /// emit_terminator). Labels are derived from the temp counter so they
    /// are unique within the function.
    fn emit_post_call_exception_check(&mut self, dest: LocalId, func: &MirFunction) {
        let chk = self.next_temp();
        let pend = self.next_temp();
        let id = chk.trim_start_matches('%').to_string();
        let exc_lbl = format!("exc.ret.{id}");
        let cont_lbl = format!("exc.cont.{id}");
        self.emit_line(&format!("  {chk} = call i64 @kryos_exception_check()"));
        self.emit_line(&format!("  {pend} = icmp ne i64 {chk}, 0"));
        self.emit_line(&format!("  br i1 {pend}, label %{exc_lbl}, label %{cont_lbl}"));
        self.emit_line(&format!("{exc_lbl}:"));
        // LEDGER item 21: this early-return path is synthesized here in
        // codegen, never as a MIR `Terminator::Return` block, so the
        // normal-return epilogue in kryos-mir/src/lower.rs never gets a
        // chance to insert its mutated-scalar-capture `StoreDeref`
        // write-backs into it. Replay them here (same store shape as the
        // `Instruction::StoreDeref` case below) so a capture mutated before
        // a `throw` mid-body persists into the closure's box instead of
        // silently reverting on the closure's next call.
        for (ptr_id, value_id) in func.attributes.mutated_scalar_writeback_pairs.clone() {
            let ptr_op = Operand::Local(LocalId(ptr_id));
            let val_op = Operand::Local(LocalId(value_id));
            let ptr_val = self.operand_to_llvm(&ptr_op, func);
            let ptr_ty = self.operand_type(&ptr_op, func);
            let val = self.operand_to_llvm(&val_op, func);
            let val_ty = self.operand_type(&val_op, func);
            let real_ptr = if ptr_ty == "ptr" || ptr_ty == "void" {
                ptr_val
            } else {
                let tmp = self.next_temp();
                self.emit_line(&format!("  {tmp} = inttoptr {ptr_ty} {ptr_val} to ptr"));
                tmp
            };
            let (store_val_ty, store_val) = if val_ty == "void" {
                ("i64".to_string(), "0".to_string())
            } else {
                (val_ty, val)
            };
            self.emit_line(&format!("  store {store_val_ty} {store_val}, ptr {real_ptr}"));
        }
        // Rounds 63-64: release the owned locals still live here, last first,
        // exactly as their `Drop` would (emit_local_drop_value).
        if self.exc_cleanup_fn == func.name {
            for (id, _) in self.exc_cleanup_locals.clone().iter().rev() {
                let uid = self.temp_counter;
                self.temp_counter += 1;
                let live = self.next_temp();
                self.emit_line(&format!("  {live} = load i1, ptr %_{id}.exf"));
                self.emit_line(&format!("  br i1 {live}, label %excl_chk_{uid}, label %excl_skip_{uid}"));
                self.emit_line(&format!("excl_chk_{uid}:"));
                let lty = self.local_type(LocalId(*id));
                let v = self.next_temp();
                self.emit_line(&format!("  {v} = load {lty}, ptr %_{id}.excl"));
                if lty == "ptr" {
                    let nn = self.next_temp();
                    self.emit_line(&format!("  {nn} = icmp ne ptr {v}, null"));
                    self.emit_line(&format!("  br i1 {nn}, label %excl_drop_{uid}, label %excl_skip_{uid}"));
                } else {
                    self.emit_line(&format!("  br label %excl_drop_{uid}"));
                }
                self.emit_line(&format!("excl_drop_{uid}:"));
                // Round 65 (V65-2, LLVM): a mutable aggregate enum's drop reads
                // its `.addr` storage, which the throwing call's result already
                // overwrote (`e = renum(..)`): release the slot's value, the one
                // the local owned before that call. The function is returning,
                // so nothing reads `.addr` after this.
                if self.mutable_locals.contains(id)
                    && lty.starts_with('{')
                    && func.locals.iter().any(|l| l.id.0 == *id && matches!(l.ty, MirType::Enum(_)))
                {
                    self.emit_line(&format!("  store {lty} {v}, ptr %_{id}.addr"));
                }
                self.emit_local_drop_value(LocalId(*id), &v, func);
                self.emit_line(&format!("  br label %excl_skip_{uid}"));
                self.emit_line(&format!("excl_skip_{uid}:"));
            }
        }
        // Round 64: the unnamed statement temps owned at this call (MIR's
        // `exception_call_temps`), skipping any the slot loop above releases.
        let temps: Vec<u32> = func
            .attributes
            .exception_call_temps
            .iter()
            .find(|(d, _)| *d == dest.0)
            .map(|(_, t)| t.clone())
            .unwrap_or_default();
        for id in temps.iter().rev() {
            if self.exc_cleanup_fn == func.name
                && self.exc_cleanup_locals.iter().any(|(l, _)| l == id)
            {
                continue;
            }
            let op = Operand::Local(LocalId(*id));
            let lty = self.operand_type(&op, func);
            if lty == "void" || lty.is_empty() {
                continue;
            }
            let v = self.operand_to_llvm(&op, func);
            let uid = self.temp_counter;
            self.temp_counter += 1;
            if lty == "ptr" {
                let nn = self.next_temp();
                self.emit_line(&format!("  {nn} = icmp ne ptr {v}, null"));
                self.emit_line(&format!("  br i1 {nn}, label %exct_drop_{uid}, label %exct_skip_{uid}"));
            } else {
                self.emit_line(&format!("  br label %exct_drop_{uid}"));
            }
            self.emit_line(&format!("exct_drop_{uid}:"));
            self.emit_local_drop_value(LocalId(*id), &v, func);
            self.emit_line(&format!("  br label %exct_skip_{uid}"));
            self.emit_line(&format!("exct_skip_{uid}:"));
        }
        if func.name == "main" {
            self.emit_line("  call void @kryos_exception_report_uncaught_if_pending()");
        }
        if self.aggregate_llvm_ty(&func.ret_ty).is_some() {
            // sret aggregate: leave the out-param untouched (dead value) and exit.
            self.emit_line("  ret void");
        } else {
            let ret_ty = self.sig_ty_to_llvm(&func.ret_ty);
            if ret_ty == "void" {
                self.emit_line("  ret void");
            } else {
                let zero = default_value_for_type(&ret_ty);
                self.emit_line(&format!("  ret {ret_ty} {zero}"));
            }
        }
        self.emit_line(&format!("{cont_lbl}:"));
    }

    // -----------------------------------------------------------------------
    // Output helpers
    // -----------------------------------------------------------------------

    fn emit_line(&mut self, line: &str) {
        // Debug free-site tagging: prefix every emitted container-free call
        // with a site marker so a runtime double-free report can name the
        // exact emitting Kryos function. Instruction lines only (declares
        // start with "declare" and fail the call-prefix check).
        if self.free_tags_out.is_some() {
            let t = line.trim_start();
            let is_free_call = (t.starts_with("call ") || t.contains(" = call "))
                && (line.contains("@kryos_string_free(")
                    || line.contains("@kryos_array_free(")
                    || line.contains("@kryos_map_free(")
                    || line.contains("release_if_ne"))
                && !line.contains("@kryos_diag_site");
            if is_free_call {
                let id = self.free_tag_next;
                self.free_tag_next += 1;
                self.free_tag_table
                    .push(format!("{id}	{}	{}", self.cur_emit_fn, line.trim()));
                let tag_tmp = format!("%dtag{id}");
                self.output
                    .push_str(&format!("  {tag_tmp} = call i64 @kryos_diag_site(i64 {id})
"));
            }
        }
        // When DI is active inside a function body, LLVM's verifier requires
        // every inlinable call instruction in a function with !dbg to also
        // carry a !dbg location. To avoid touching all 55+ call-emission
        // sites, we centralize the suffix here: any line whose trimmed-left
        // text begins with `call `, `tail call `, `musttail call `, or
        // `notail call ` gets a `, !dbg !<loc>` suffix appended automatically.
        //
        // We deliberately do NOT auto-suffix `ret` or `br` because the
        // emission_kind=LineTablesOnly setting permits them to be bare, and
        // attaching !dbg to terminators in unreachable / synthetic blocks
        // can produce verifier errors.
        //
        // Sites that already include `!dbg` (rare) are passed through.
        if let Some(loc_id) = self.current_fn_loc_md {
            let trimmed = line.trim_start();
            let is_call = trimmed.starts_with("call ")
                || trimmed.starts_with("tail call ")
                || trimmed.starts_with("musttail call ")
                || trimmed.starts_with("notail call ")
                || (trimmed.contains(" = call ") && !trimmed.contains("!dbg"))
                || (trimmed.contains(" = tail call ") && !trimmed.contains("!dbg"));
            if is_call && !line.contains("!dbg") {
                self.output.push_str(line);
                self.output.push_str(&format!(", !dbg !{}", loc_id));
                self.output.push('\n');
                return;
            }
        }
        self.output.push_str(line);
        self.output.push('\n');
    }

    fn emit_blank(&mut self) {
        self.output.push('\n');
    }

    // -----------------------------------------------------------------------
    // Drop helpers
    // -----------------------------------------------------------------------

    /// Emit drop logic for a struct value: recursively free heap-allocated
    /// fields (strings, arrays, maps, enums, nested structs), then free the
    /// struct pointer itself.
    ///
    /// `val` is a `ptr` pointing to the struct in memory.
    /// We use struct-indexed GEP (`getelementptr %S, ptr val, i32 0, i32 idx`)
    /// so that multi-word fields (e.g. inline enums = 16 bytes) are addressed
    /// at the correct byte offset regardless of field size.
    /// Mirror of `emit_struct_drop`: one more reference on every heap leaf
    /// `emit_struct_drop` would release, so the drop of either copy of an
    /// inline aggregate leaves the other intact. Only reached for structs
    /// with no Enum field (MIR's `struct_is_shareable`).
    /// Mirror of MIR's `struct_is_shareable`: no Enum field anywhere inside.
    fn struct_shareable(&self, name: &str) -> bool {
        self.shareable_walk(name, false, 0)
    }

    /// 1.4.1 verifier round 37 (V37-9): an enum none of whose variants holds a
    /// droppable field. Its `__kryos_drop_<name>` is the ARC-box stub, so a
    /// `kryos_calloc` payload box of it (an enum's enum payload) is freed with
    /// `kryos_free` instead (the stub ignored it: one box leaked per value).
    fn enum_is_plain(&self, name: &str) -> bool {
        self.enum_defs.get(name).is_some_and(|vs| {
            vs.iter().all(|v| {
                v.fields.iter().all(|f| {
                    !matches!(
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
            })
        })
    }

    /// 1.4.1 verifier round 38 (V38-6): an enum whose LLVM type is one word
    /// (`{ i64 }`, payload-less variants only). Its value sits in a tuple's
    /// i64 slot BY VALUE (the tag), like `coerce_value` stores and the
    /// `RValue::Field` unboxing reads it, never as a box pointer.
    fn enum_slot_by_value(&self, name: &str) -> bool {
        let lt = self.sig_ty_to_llvm(&MirType::Enum(name.to_string()));
        lt.starts_with('{') && !lt.contains(',')
    }

    /// Mirror of MIR's `shareable_enum_walk`: no Enum payload; struct
    /// payloads shareable.
    fn enum_shareable(&self, name: &str) -> bool {
        self.shareable_walk(name, true, 0)
    }

    fn shareable_walk(&self, name: &str, is_enum: bool, depth: u32) -> bool {
        self.shareable_walk_v(name, is_enum, depth, &mut Vec::new())
    }

    /// Mirrors kryos-mir's `shareable_walk_v`: a type already on the walk's
    /// stack (a recursive enum, or enums containing each other) is assumed
    /// shareable -- the share retains a nested enum's box and never recurses
    /// into it.
    fn shareable_walk_v(&self, name: &str, is_enum: bool, depth: u32, on_stack: &mut Vec<(bool, String)>) -> bool {
        if depth > 32 {
            return false;
        }
        if on_stack.iter().any(|(e, n)| *e == is_enum && n == name) {
            return true;
        }
        on_stack.push((is_enum, name.to_string()));
        let ok = if is_enum {
            match self.enum_defs.get(name) {
                None => false,
                Some(variants) => variants.iter().all(|v| {
                    v.fields.iter().all(|f| match f {
                        MirType::Enum(n) => self.shareable_walk_v(n, true, depth + 1, on_stack),
                        MirType::Struct(n) => {
                            !self.copy_structs.contains(n) && self.shareable_walk_v(n, false, depth + 1, on_stack)
                        }
                        _ => true,
                    })
                }),
            }
        } else {
            match self.struct_defs.get(name) {
                None => false,
                Some(fields) => fields.iter().all(|(_, t)| match t {
                    MirType::Enum(n) => self.shareable_walk_v(n, true, depth + 1, on_stack),
                    MirType::Struct(n) => self.shareable_walk_v(n, false, depth + 1, on_stack),
                    _ => true,
                }),
            }
        };
        on_stack.pop();
        ok
    }

    fn emit_struct_share(&mut self, val: &str, struct_name: &str) {
        let Some(struct_def) = self.struct_defs.get(struct_name).cloned() else {
            return;
        };
        let llvm_struct_ty = format!("%{struct_name}");
        for (field_idx, (_field_name, field_ty)) in struct_def.iter().enumerate() {
            let gep = self.next_temp();
            self.emit_line(&format!(
                "  {gep} = getelementptr {llvm_struct_ty}, ptr {val}, i32 0, i32 {field_idx}"
            ));
            match field_ty {
                MirType::Str | MirType::Array(_, _) => {
                    let f = if matches!(field_ty, MirType::Str) {
                        "kryos_string_retain_opt"
                    } else {
                        "kryos_array_retain_opt"
                    };
                    let fv = self.next_temp();
                    self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                    self.emit_line(&format!("  call i64 @{f}(ptr {fv})"));
                }
                MirType::Map { .. } => {
                    let fv = self.next_temp();
                    self.emit_line(&format!("  {fv} = load i64, ptr {gep}"));
                    self.emit_line(&format!("  call i64 @kryos_map_retain_opt(i64 {fv})"));
                }
                MirType::Function { .. } | MirType::Shared(_) | MirType::DynTrait(_) => {
                    let fv = self.next_temp();
                    self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                    self.emit_line(&format!("  call void @kryos_arc_retain(ptr {fv})"));
                }
                MirType::Struct(inner) if !self.copy_structs.contains(inner) => {
                    let inner = inner.clone();
                    self.emit_struct_share(&gep, &inner);
                }
                // Inline `{ tag, words.. }` enum field.
                MirType::Enum(inner) => {
                    let inner = inner.clone();
                    self.emit_enum_share_payload(&gep, &inner);
                }
                // An inline tuple field: each heap element gets its own
                // reference (the struct drop releases them).
                MirType::Tuple(tes) => {
                    let tty = self.sig_ty_to_llvm(field_ty);
                    if tty.starts_with('{') {
                        let tes = tes.clone();
                        self.emit_tuple_share(&gep, &tty, &tes);
                    }
                }
                _ => {}
            }
        }
    }

    #[allow(clippy::collapsible_match)]
    fn emit_struct_drop(&mut self, val: &str, struct_name: &str, _func: &MirFunction) {
        let struct_def = match self.struct_defs.get(struct_name).cloned() {
            Some(def) => def,
            None => return,
        };

        // Use struct-indexed GEP so that variable-size fields (enums, tuples)
        // are accessed at the correct byte offset rather than at an i64 stride.
        let llvm_struct_ty = format!("%{struct_name}");

        for (field_idx, (_field_name, field_ty)) in struct_def.iter().enumerate() {
            match field_ty {
                MirType::Str => {
                    let gep = self.next_temp();
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {gep} = getelementptr {llvm_struct_ty}, ptr {val}, i32 0, i32 {field_idx}"
                    ));
                    self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                    self.emit_line(&format!("  call void @kryos_string_free(ptr {fv})"));
                }
                MirType::Array(ref inner_elem, _) => {
                    let gep = self.next_temp();
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {gep} = getelementptr {llvm_struct_ty}, ptr {val}, i32 0, i32 {field_idx}"
                    ));
                    self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                    let et = inner_elem.as_ref().clone();
                    self.emit_array_drop(&fv, &et, _func);
                }
                MirType::Function { .. } | MirType::DynTrait(_) => {
                    let gep = self.next_temp();
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {gep} = getelementptr {llvm_struct_ty}, ptr {val}, i32 0, i32 {field_idx}"
                    ));
                    self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                    self.emit_line(&format!("  call void @kryos_arc_release(ptr {fv})"));
                }
                MirType::Map { key, value } => {
                    let gep = self.next_temp();
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {gep} = getelementptr {llvm_struct_ty}, ptr {val}, i32 0, i32 {field_idx}"
                    ));
                    self.emit_line(&format!("  {fv} = load i64, ptr {gep}"));
                    let (k, v) = (key.as_ref().clone(), value.as_ref().clone());
                    self.emit_map_free(&fv, &k, &v);
                }
                MirType::Struct(inner_name) => {
                    // @copy structs embedded in a containing struct share field
                    // pointers with their source; skip recursive drop to avoid
                    // double-free. The original owner handles cleanup.
                    if !self.copy_structs.contains(inner_name) {
                        // Nested struct fields are stored INLINE (by value) in
                        // the parent's LLVM aggregate layout: emit_aggregate_struct
                        // inserts the field using its real `%Inner` type, and
                        // emit_struct_type_decls declares the parent as
                        // `%Outer = type { %Inner, ... }` -- not `{ ptr, ... }`.
                        // The struct-indexed GEP below already yields a pointer
                        // DIRECTLY to the embedded Inner sub-object. Loading a
                        // `ptr` from it and treating that as "the address of a
                        // separately-boxed Inner" (the old code) read the nested
                        // struct's own first field bytes (e.g. a str pointer) as
                        // if they were a struct base pointer, then freed garbage
                        // derived from that misread -- a segfault/invalid-free at
                        // teardown for any `Outer` with a non-copy nested struct
                        // field. Recurse directly on the GEP (no load, no extra
                        // kryos_free): the nested struct's storage is part of
                        // THIS allocation, not a separate one.
                        let gep = self.next_temp();
                        self.emit_line(&format!(
                            "  {gep} = getelementptr {llvm_struct_ty}, ptr {val}, i32 0, i32 {field_idx}"
                        ));
                        let inner = inner_name.clone();
                        self.emit_struct_drop(&gep, &inner, _func);
                    }
                }
                MirType::Enum(inner_name) => {
                    // Enum fields in structs are INLINE (not heap-allocated).
                    // The struct-indexed GEP gives a ptr to the inline enum.
                    // Use emit_enum_drop_payload (which drops payload WITHOUT
                    // freeing the buffer, since it's stack-allocated).
                    let gep = self.next_temp();
                    self.emit_line(&format!(
                        "  {gep} = getelementptr {llvm_struct_ty}, ptr {val}, i32 0, i32 {field_idx}"
                    ));
                    let inner = inner_name.clone();
                    self.emit_enum_drop_payload(&gep, &inner, _func);
                }
                MirType::Shared(_) => {
                    // Shared<T> fields: the struct field holds a ptr to the arc block.
                    // Load that ptr and release the arc reference.
                    let gep = self.next_temp();
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {gep} = getelementptr {llvm_struct_ty}, ptr {val}, i32 0, i32 {field_idx}"
                    ));
                    self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                    self.emit_line(&format!("  call void @kryos_arc_release(ptr {fv})"));
                }
                // A tuple field is stored inline: release its heap elements in
                // place (a struct holding a tuple leaked it).
                MirType::Tuple(tes) => {
                    let tty = self.sig_ty_to_llvm(field_ty);
                    if tty.starts_with('{') {
                        let gep = self.next_temp();
                        self.emit_line(&format!(
                            "  {gep} = getelementptr {llvm_struct_ty}, ptr {val}, i32 0, i32 {field_idx}"
                        ));
                        let tes = tes.clone();
                        self.emit_tuple_drop(&gep, &tty, &tes, _func);
                    }
                }
                _ => {}
            }
        }
    }

    /// Emit drop logic for an array value: iterate elements and drop each
    /// heap-allocated element, then call kryos_array_free.
    fn emit_array_drop(&mut self, val: &str, elem_ty: &MirType, _func: &MirFunction) {
        let is_droppable = matches!(
            elem_ty,
            MirType::Str
                | MirType::Array(_, _)
                | MirType::Struct(_)
                | MirType::Function { .. }
                | MirType::Enum(_)
                | MirType::Shared(_)
                | MirType::Map { .. }
        ) || kryos_mir::ir::tuple_array_elem_releasable(elem_ty);

        if is_droppable {
            let uid = self.temp_counter;
            self.temp_counter += 1;

            let null_ck_label = format!("arr_nullck_{uid}");
            let rc_ck_label = format!("arr_rcck_{uid}");
            let pre_label = format!("arr_pre_{uid}");
            let hdr_label = format!("arr_hdr_{uid}");
            let body_label = format!("arr_body_{uid}");
            let tail_label = format!("arr_tail_{uid}");
            let exit_label = format!("arr_exit_{uid}");
            let skip_label = format!("arr_skip_{uid}");
            let i_name = format!("%arr_i_{uid}");
            let i_next_name = format!("%arr_inext_{uid}");

            // Null guard: skip element cleanup for null arrays.
            self.emit_line(&format!("  br label %{null_ck_label}"));
            self.emit_line(&format!("{null_ck_label}:"));
            let null_cmp = self.next_temp();
            self.emit_line(&format!("  {null_cmp} = icmp ne ptr {val}, null"));
            self.emit_line(&format!(
                "  br i1 {null_cmp}, label %{rc_ck_label}, label %{skip_label}"
            ));

            // Refcount guard: element contents are owned exactly ONCE, by
            // whichever drop is the array's LAST reference -- this must mirror
            // kryos_array_free's own decrement-then-free-at-zero contract.
            // A named local of array/map/str-in-array element type that was
            // retained (kryos_array_retain_opt) before being aliased into an
            // outer array/struct/map still runs its own scope-end drop() on
            // the local; that drop only owns ONE of the (now >=2) references
            // to the header. Without this guard, every drop() unconditionally
            // freed every element regardless of ref_count, so pushing a named
            // `[str]` local into a `[[str]]` (by reference, not deep clone)
            // freed the inner strings out from under the surviving `rows`
            // owner the instant the pushed-from local's scope ended -- a
            // silent AOT-only miscompile (Cranelift locals alias without a
            // destructive per-scope free, so JIT never showed it). Skip the
            // element-free loop whenever another owner still holds the array
            // (ref_count > 1); only the final drop (ref_count <= 1, including
            // the already-freed sentinel) actually releases element data.
            self.emit_line(&format!("{rc_ck_label}:"));
            let rc_gep = self.next_temp();
            self.emit_line(&format!(
                "  {rc_gep} = getelementptr i8, ptr {val}, i64 24"
            ));
            let rc_val = self.next_temp();
            self.emit_line(&format!("  {rc_val} = load i64, ptr {rc_gep}"));
            let rc_shared = self.next_temp();
            self.emit_line(&format!("  {rc_shared} = icmp sgt i64 {rc_val}, 1"));
            self.emit_line(&format!(
                "  br i1 {rc_shared}, label %{skip_label}, label %{pre_label}"
            ));

            // Pre-block: load array length and data pointer.
            //
            // KryosArray (kryos-rt/src/array.rs) is #[repr(C)] with layout:
            //   offset  0: len: i64
            //   offset  8: cap: i64
            //   offset 16: elem_size: i64
            //   offset 24: ref_count: i64
            //   offset 32: data: *mut u8
            //
            // The drop loop previously read offset 24 expecting `data`, which
            // is actually `ref_count`. Iterating a ref_count-as-pointer
            // segfaulted on the very first element access. Closes the
            // 4-line minimum repro `let p = ["hello"]` segfault that
            // surfaced test_generics' cleanup crash.
            self.emit_line(&format!("{pre_label}:"));
            let len = self.next_temp();
            self.emit_line(&format!("  {len} = load i64, ptr {val}"));
            let data_gep = self.next_temp();
            self.emit_line(&format!(
                "  {data_gep} = getelementptr i8, ptr {val}, i64 32"
            ));
            let data = self.next_temp();
            self.emit_line(&format!("  {data} = load ptr, ptr {data_gep}"));
            self.emit_line(&format!("  br label %{hdr_label}"));

            // Header: loop counter phi, compare against length.
            self.emit_line(&format!("{hdr_label}:"));
            self.emit_line(&format!(
                "  {i_name} = phi i64 [0, %{pre_label}], [{i_next_name}, %{tail_label}]"
            ));
            let cmp = self.next_temp();
            self.emit_line(&format!("  {cmp} = icmp sge i64 {i_name}, {len}"));
            self.emit_line(&format!(
                "  br i1 {cmp}, label %{exit_label}, label %{body_label}"
            ));

            // Body: load element, drop based on type.
            self.emit_line(&format!("{body_label}:"));
            let elem_gep = self.next_temp();
            self.emit_line(&format!(
                "  {elem_gep} = getelementptr i64, ptr {data}, i64 {i_name}"
            ));

            // For struct/enum elements, use named drop helpers that recursively
            // free nested heap fields. This breaks compile-time recursion since
            // the helpers are standalone functions that can call each other.
            // An array of arrays releases each inner array element-wise too:
            // a bare kryos_array_free on `[[str]]`'s rows leaked every string.
            if let MirType::Array(inner, _) = elem_ty {
                let fv = self.next_temp();
                self.emit_line(&format!("  {fv} = load ptr, ptr {elem_gep}"));
                let inner = inner.as_ref().clone();
                self.emit_array_drop(&fv, &inner, _func);
                self.emit_line(&format!("  br label %{tail_label}"));
                self.emit_line(&format!("{tail_label}:"));
                self.emit_line(&format!("  {i_next_name} = add i64 {i_name}, 1"));
                self.emit_line(&format!("  br label %{hdr_label}"));
                self.emit_line(&format!("{exit_label}:"));
                self.emit_line(&format!("  br label %{skip_label}"));
                self.emit_line(&format!("{skip_label}:"));
                self.emit_line(&format!("  call void @kryos_array_free(ptr {val})"));
                return;
            }
            // A tuple element is a counted `kryos_calloc` box: a copy of the
            // array retained it (dup kind 4), so only the LAST owner releases
            // the tuple's heap elements and the box.
            if let MirType::Tuple(tes) = elem_ty {
                let tty = self.sig_ty_to_llvm(elem_ty);
                let tes = tes.clone();
                let fv = self.next_temp();
                self.emit_line(&format!("  {fv} = load ptr, ptr {elem_gep}"));
                let sh = self.next_temp();
                self.emit_line(&format!("  {sh} = call i64 @kryos_struct_release_shared(ptr {fv})"));
                let last = self.next_temp();
                self.emit_line(&format!("  {last} = icmp eq i64 {sh}, 0"));
                let tdrop = format!("arr_tdrop_{uid}");
                self.emit_line(&format!("  br i1 {last}, label %{tdrop}, label %{tail_label}"));
                self.emit_line(&format!("{tdrop}:"));
                self.emit_tuple_drop(&fv, &tty, &tes, _func);
                self.emit_line(&format!("  call void @kryos_free(ptr {fv})"));
                self.emit_line(&format!("  br label %{tail_label}"));
                self.emit_line(&format!("{tail_label}:"));
                self.emit_line(&format!("  {i_next_name} = add i64 {i_name}, 1"));
                self.emit_line(&format!("  br label %{hdr_label}"));
                self.emit_line(&format!("{exit_label}:"));
                self.emit_line(&format!("  br label %{skip_label}"));
                self.emit_line(&format!("{skip_label}:"));
                self.emit_line(&format!("  call void @kryos_array_free(ptr {val})"));
                return;
            }
            let (load_ty, free_call) = match elem_ty {
                MirType::Str => (
                    "ptr".to_string(),
                    "call void @kryos_string_free(ptr {fv})".to_string(),
                ),
                MirType::Array(_, _) => (
                    "ptr".to_string(),
                    "call void @kryos_array_free(ptr {fv})".to_string(),
                ),
                MirType::Function { .. } | MirType::Shared(_) => (
                    "ptr".to_string(),
                    "call void @kryos_arc_release(ptr {fv})".to_string(),
                ),
                MirType::Map { .. } => (
                    "i64".to_string(),
                    "call void @kryos_map_free(i64 {fv})".to_string(),
                ),
                MirType::Struct(n) | MirType::Enum(n)
                    if self.struct_defs.contains_key(n) || self.enum_defs.contains_key(n) =>
                {
                    let drop_name = format!("__kryos_drop_{n}");
                    (
                        "ptr".to_string(),
                        format!("call void @{drop_name}(ptr {{fv}})"),
                    )
                }
                // An unresolved generic placeholder type (`Struct("U")`) has no
                // drop helper -- skip it (opaque i64 slot). Emitting the call
                // was an undefined `@__kryos_drop_U` symbol on AOT.
                _ => ("i64".to_string(), String::new()),
            };
            if let MirType::Map { key, value } = elem_ty {
                // The typed free: a bare kryos_map_free left every str key of
                // a `[map<str, T>]` behind.
                let (key, value) = (key.as_ref().clone(), value.as_ref().clone());
                let fv = self.next_temp();
                self.emit_line(&format!("  {fv} = load i64, ptr {elem_gep}"));
                self.emit_map_free(&fv, &key, &value);
            } else if !free_call.is_empty() {
                let fv = self.next_temp();
                self.emit_line(&format!("  {fv} = load {load_ty}, ptr {elem_gep}"));
                self.emit_line(&format!("  {}", free_call.replace("{fv}", &fv)));
            }

            // Tail: increment counter, loop back.
            self.emit_line(&format!("  br label %{tail_label}"));
            self.emit_line(&format!("{tail_label}:"));
            self.emit_line(&format!("  {i_next_name} = add i64 {i_name}, 1"));
            self.emit_line(&format!("  br label %{hdr_label}"));

            self.emit_line(&format!("{exit_label}:"));
            self.emit_line(&format!("  br label %{skip_label}"));
            self.emit_line(&format!("{skip_label}:"));
        }

        self.emit_line(&format!("  call void @kryos_array_free(ptr {val})"));
    }

    /// Emit drop logic for an enum value: load the tag, dispatch on it to
    /// drop heap-owning payload fields for the active variant, then free
    /// the enum pointer.
    /// Drop the heap-managed payload fields of an enum (strings, arrays, etc.)
    /// without freeing the enum's backing storage itself. Use this for
    /// stack-allocated enum locals (alloca).
    fn emit_enum_drop_payload(&mut self, val: &str, enum_name: &str, func: &MirFunction) {
        self.emit_enum_drop_inner(val, enum_name, func, /*free_buf=*/ false);
    }

    /// Release a map value of type `map<key, value>`: the type-aware free
    /// when its keys or values are heap-typed (str / array / map / struct /
    /// enum / tuple / closure), so the entries are released with the map.
    /// Shared by a map local and a map held in a struct field, an enum
    /// payload, a tuple or a closure env, which used the type-erased
    /// `kryos_map_free` and leaked every entry.
    fn emit_map_free(&mut self, val: &str, key: &MirType, value: &MirType) {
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
        let key_kind = kind_of(key);
        let value_kind = kind_of(value);
        // When the value is itself an Array, the array's OWN
        // element kind is needed so the runtime frees
        // heap-typed elements (e.g. `map<K, [str]>`) instead
        // of only the array's flat buffer + header -- see
        // `kryos_map_free_typed`'s doc comment (kryos-rt).
        // A map-valued map: the inner map's key/value kinds,
        // packed, and its own value's element kind above them,
        // 8 bits per level (see `free_entry_slot` in kryos-rt)
        // -- with one level only, every map below the second
        // was freed untyped and leaked its keys.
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
        let value_elem_kind = elem_kind_of(value, &kind_of, 0);
        // Struct/enum values are released through their type's
        // drop helper (the same one an array element gets); the
        // type-erased runtime free left every one behind.
        let value_drop_fn = match value {
            MirType::Struct(n) | MirType::Enum(n) if self.enum_defs.contains_key(n) => {
                Some(format!("__kryos_mapval_drop_{n}"))
            }
            MirType::Struct(n)
                if self.struct_defs.contains_key(n)
                    && !self.copy_structs.contains(n)
                    && n != "Map" =>
            {
                Some(format!("__kryos_mapval_drop_{n}"))
            }
            _ => None,
        };
        // Tuple values: an arc box holding the inline tuple. Released
        // element-by-element when every element is one 8-byte slot
        // (str/array/map/i64/f64), so the runtime can find each at
        // offset 8*i; other layouts keep the plain free.
        let tuple_value_kinds = match value {
            MirType::Tuple(tes)
                if tes.len() <= 16
                    && tes.iter().all(|t| {
                        matches!(
                            t,
                            MirType::Str
                                | MirType::Array(_, _)
                                | MirType::Map { .. }
                                | MirType::I64
                                | MirType::F64
                        )
                    })
                    && tes.iter().any(|t| kind_of(t) != 0) =>
            {
                Some(tes.iter().enumerate().fold(0i64, |acc, (k, t)| acc | (kind_of(t) << (k * 4))))
            }
            _ => None,
        };
        // A tuple value the tuple owns whole (`tuple_array_elem_releasable`, the
        // predicate MIR's overwrite release uses) holding an enum, struct,
        // closure, `shared` value or nested tuple, a heap element beside a
        // narrower-than-8-byte one (`(str, bool)`), an array / map element
        // (the flat kinds free it shallowly, leaking its own strings) or only
        // scalars (no kind at all, so the box itself leaked): the flat kinds
        // cannot describe it, so it was left in the map (1.4.1). Released by
        // a per-type helper.
        let value_drop_fn = value_drop_fn.or_else(|| match value {
            MirType::Tuple(tes)
                if kryos_mir::ir::tuple_array_elem_releasable(value)
                    && (tuple_value_kinds.is_none()
                        || tes.iter().any(|t| matches!(t, MirType::Array(_, _) | MirType::Map { .. }))) =>
            {
                let name = kryos_mir::ir::mapval_tuple_drop_name(value);
                if !self.mapval_tuple_drops.iter().any(|(n, _, _)| *n == name) {
                    self.mapval_tuple_drops.push((name.clone(), value.clone(), false));
                }
                Some(name)
            }
            // A map value that is a map of structs / enums / tuples: the packed
            // kinds free each inner value as a bare box (1.4.1 verifier round 6).
            MirType::Map { .. } | MirType::Array(_, _) if kryos_mir::ir::map_value_map_needs_typed_drop(value) => {
                let name = kryos_mir::ir::mapval_tuple_drop_name(value);
                if !self.mapval_tuple_drops.iter().any(|(n, _, _)| *n == name) {
                    self.mapval_tuple_drops.push((name.clone(), value.clone(), false));
                }
                Some(name)
            }
            _ => None,
        });
        if let Some(drop_fn) = value_drop_fn {
            self.emit_line(&format!(
                "  call void @kryos_map_free_with(i64 {val}, i64 {key_kind}, ptr @{drop_fn})"
            ));
        } else if let Some(kinds) = tuple_value_kinds {
            self.emit_line(&format!(
                "  call void @kryos_map_free_tuple_values(i64 {val}, i64 {key_kind}, i64 {kinds}, i64 1)"
            ));
        } else if key_kind == 0 && value_kind == 0 {
            self.emit_line(&format!("  call void @kryos_map_free(i64 {val})"));
        } else {
            self.emit_line(&format!(
                "  call void @kryos_map_free_typed(i64 {val}, i64 {key_kind}, i64 {value_kind}, i64 {value_elem_kind})"
            ));
        }
    }

    /// Release the heap elements of an inline tuple at `buf` (ptr to
    /// `llvm_ty`). Elements boxed into an i64 slot (an enum, or an aggregate
    /// the tuple type erased) live in ARC boxes this cannot release, so they
    /// are left alone -- a leak, never a free of something shared.
    fn emit_tuple_drop(&mut self, buf: &str, llvm_ty: &str, elems: &[MirType], func: &MirFunction) {
        let slots = split_aggregate_fields(llvm_ty);
        for (i, ety) in elems.iter().enumerate() {
            let Some(slot) = slots.get(i).cloned() else { continue };
            let gep = self.next_temp();
            self.emit_line(&format!("  {gep} = getelementptr {llvm_ty}, ptr {buf}, i32 0, i32 {i}"));
            match ety {
                MirType::Str if slot == "ptr" => {
                    let v = self.next_temp();
                    self.emit_line(&format!("  {v} = load ptr, ptr {gep}"));
                    self.emit_line(&format!("  call void @kryos_string_free(ptr {v})"));
                }
                MirType::Array(et, _) if slot == "ptr" => {
                    let v = self.next_temp();
                    self.emit_line(&format!("  {v} = load ptr, ptr {gep}"));
                    let et = et.as_ref().clone();
                    self.emit_array_drop(&v, &et, func);
                }
                MirType::Map { key, value } if slot == "i64" => {
                    let v = self.next_temp();
                    self.emit_line(&format!("  {v} = load i64, ptr {gep}"));
                    let (mk, mv) = (key.as_ref().clone(), value.as_ref().clone());
                    self.emit_map_free(&v, &mk, &mv);
                }
                // A closure element is an arc the tuple owns one reference to
                // (1.4.1: it was never released).
                MirType::Shared(_) | MirType::Function { .. } if slot == "ptr" => {
                    let v = self.next_temp();
                    self.emit_line(&format!("  {v} = load ptr, ptr {gep}"));
                    self.emit_line(&format!("  call void @kryos_arc_release(ptr {v})"));
                }
                MirType::Struct(n) if slot == format!("%{n}") && !self.copy_structs.contains(n) => {
                    let n = n.clone();
                    self.emit_struct_drop(&gep, &n, func);
                }
                MirType::Tuple(inner) if slot.starts_with('{') => {
                    let inner = inner.clone();
                    self.emit_tuple_drop(&gep, &slot, &inner, func);
                }
                // An inline `{ tag, words.. }` enum element (1.4.1), released like a
                // struct's inline enum field.
                MirType::Enum(n)
                    if (slot.starts_with('{') || slot == format!("%{n}"))
                        && !self.tuple_enum_drop_stack.contains(n) =>
                {
                    let n = n.clone();
                    self.tuple_enum_drop_stack.push(n.clone());
                    self.emit_enum_drop_payload(&gep, &n, func);
                    self.tuple_enum_drop_stack.pop();
                }
                // A payload-less enum's tag sits in the slot by value: nothing
                // to release (V38-6: the tag was released as a box pointer).
                MirType::Enum(n) if slot == "i64" && self.enum_slot_by_value(n) => {}
                // A tuple literal boxes its enum element (kryos_arc_alloc_i64): each
                // holder owns one reference to the box and to each payload leaf.
                MirType::Enum(n) if slot == "i64" && !self.tuple_enum_drop_stack.contains(n) => {
                    let n = n.clone();
                    self.tuple_enum_drop_stack.push(n.clone());
                    let (v, p) = (self.next_temp(), self.next_temp());
                    self.emit_line(&format!("  {v} = load i64, ptr {gep}"));
                    self.emit_line(&format!("  {p} = inttoptr i64 {v} to ptr"));
                    let (nn, l_body, l_done) = (self.next_temp(), format!("tup_enum_drop_{}", self.temp_counter), format!("tup_enum_done_{}", self.temp_counter));
                    self.temp_counter += 1;
                    self.emit_line(&format!("  {nn} = icmp eq ptr {p}, null"));
                    self.emit_line(&format!("  br i1 {nn}, label %{l_done}, label %{l_body}"));
                    self.emit_line(&format!("{l_body}:"));
                    self.emit_enum_drop_payload(&p, &n, func);
                    self.emit_line(&format!("  call void @kryos_arc_release(ptr {p})"));
                    self.emit_line(&format!("  br label %{l_done}"));
                    self.emit_line(&format!("{l_done}:"));
                    self.tuple_enum_drop_stack.pop();
                }
                // The same boxed element of an enum already being dropped
                // inline (`A((bool, E))` two levels deep): the out-of-line
                // helper does the same release, recursing at run time.
                MirType::Enum(n) if slot == "i64" && self.enum_defs.contains_key(n) => {
                    let (v, p) = (self.next_temp(), self.next_temp());
                    self.emit_line(&format!("  {v} = load i64, ptr {gep}"));
                    self.emit_line(&format!("  {p} = inttoptr i64 {v} to ptr"));
                    self.emit_line(&format!("  call void @__kryos_mapval_drop_{n}(ptr {p})"));
                }
                _ => {}
            }
        }
    }

    /// One more reference on every heap leaf of an inline tuple at `buf`
    /// (the elements `emit_tuple_drop` releases).
    fn emit_tuple_share(&mut self, buf: &str, llvm_ty: &str, elems: &[MirType]) {
        let slots = split_aggregate_fields(llvm_ty);
        for (i, ety) in elems.iter().enumerate() {
            let Some(slot) = slots.get(i).cloned() else { continue };
            let gep = self.next_temp();
            self.emit_line(&format!("  {gep} = getelementptr {llvm_ty}, ptr {buf}, i32 0, i32 {i}"));
            match ety {
                MirType::Str if slot == "ptr" => {
                    let v = self.next_temp();
                    self.emit_line(&format!("  {v} = load ptr, ptr {gep}"));
                    let t = self.next_temp();
                    self.emit_line(&format!("  {t} = call i64 @kryos_string_retain_opt(ptr {v})"));
                }
                MirType::Array(_, _) if slot == "ptr" => {
                    let v = self.next_temp();
                    self.emit_line(&format!("  {v} = load ptr, ptr {gep}"));
                    let t = self.next_temp();
                    self.emit_line(&format!("  {t} = call i64 @kryos_array_retain_opt(ptr {v})"));
                }
                MirType::Map { .. } if slot == "i64" => {
                    let v = self.next_temp();
                    self.emit_line(&format!("  {v} = load i64, ptr {gep}"));
                    let t = self.next_temp();
                    self.emit_line(&format!("  {t} = call i64 @kryos_map_retain_opt(i64 {v})"));
                }
                MirType::Shared(_) | MirType::Function { .. } if slot == "ptr" => {
                    let v = self.next_temp();
                    self.emit_line(&format!("  {v} = load ptr, ptr {gep}"));
                    self.emit_line(&format!("  call void @kryos_arc_retain(ptr {v})"));
                }
                MirType::Struct(n) if slot == format!("%{n}") && !self.copy_structs.contains(n) => {
                    let n = n.clone();
                    self.emit_struct_share(&gep, &n);
                }
                MirType::Tuple(inner) if slot.starts_with('{') => {
                    let inner = inner.clone();
                    self.emit_tuple_share(&gep, &slot, &inner);
                }
                MirType::Enum(n) if slot.starts_with('{') || slot == format!("%{n}") => {
                    let n = n.clone();
                    self.emit_enum_share_payload(&gep, &n);
                }
                MirType::Enum(n) if slot == "i64" && !self.enum_slot_by_value(n) => {
                    let n = n.clone();
                    let (v, p) = (self.next_temp(), self.next_temp());
                    self.emit_line(&format!("  {v} = load i64, ptr {gep}"));
                    self.emit_line(&format!("  {p} = inttoptr i64 {v} to ptr"));
                    let (nn, l_body, l_done) = (self.next_temp(), format!("tup_enum_sh_{}", self.temp_counter), format!("tup_enum_shd_{}", self.temp_counter));
                    self.temp_counter += 1;
                    self.emit_line(&format!("  {nn} = icmp eq ptr {p}, null"));
                    self.emit_line(&format!("  br i1 {nn}, label %{l_done}, label %{l_body}"));
                    self.emit_line(&format!("{l_body}:"));
                    self.emit_enum_share_payload(&p, &n);
                    self.emit_line(&format!("  call void @kryos_arc_retain(ptr {p})"));
                    self.emit_line(&format!("  br label %{l_done}"));
                    self.emit_line(&format!("{l_done}:"));
                }
                _ => {}
            }
        }
    }

    fn emit_enum_drop(&mut self, val: &str, enum_name: &str, func: &MirFunction) {
        self.emit_enum_drop_inner(val, enum_name, func, /*free_buf=*/ true);
    }

    /// Mirror of `emit_enum_drop_inner`'s payload walk for an inline enum at
    /// `val` (ptr to `{ tag, words.. }`): one more reference on every heap word
    /// of the ACTIVE variant. Struct payloads are kryos_calloc boxes freed by
    /// the owner-aware `__kryos_drop_<S>`, so they take a box owner. Only
    /// reached for MIR-shareable enums (no Enum payload).
    fn emit_enum_share_payload(&mut self, val: &str, enum_name: &str) {
        let Some(variants) = self.enum_defs.get(enum_name).cloned() else {
            return;
        };
        let uid = self.temp_counter;
        self.temp_counter += 1;
        let done = format!("eshare_done_{uid}");
        let tag = self.next_temp();
        self.emit_line(&format!("  {tag} = load i64, ptr {val}"));
        for (idx, v) in variants.iter().enumerate() {
            let heap: Vec<(usize, MirType)> = v
                .fields
                .iter()
                .cloned()
                .enumerate()
                .filter(|(_, f)| {
                    matches!(
                        f,
                        MirType::Str
                            | MirType::Array(_, _)
                            | MirType::Map { .. }
                            | MirType::Function { .. }
                            | MirType::Shared(_)
                            | MirType::Struct(_)
                            | MirType::Enum(_)
                            | MirType::Tuple(_)
                    )
                })
                .collect();
            if heap.is_empty() {
                continue;
            }
            let hit = format!("eshare_v{idx}_{uid}");
            let next = format!("eshare_n{idx}_{uid}");
            let cmp = self.next_temp();
            self.emit_line(&format!("  {cmp} = icmp eq i64 {tag}, {idx}"));
            self.emit_line(&format!("  br i1 {cmp}, label %{hit}, label %{next}"));
            self.emit_line(&format!("{hit}:"));
            for (fi, fty) in heap {
                let gep = self.next_temp();
                let w = self.next_temp();
                self.emit_line(&format!("  {gep} = getelementptr i64, ptr {val}, i32 {}", fi + 1));
                self.emit_line(&format!("  {w} = load i64, ptr {gep}"));
                match fty {
                    MirType::Map { .. } => {
                        self.emit_line(&format!("  call i64 @kryos_map_retain_opt(i64 {w})"));
                    }
                    other => {
                        let p = self.next_temp();
                        self.emit_line(&format!("  {p} = inttoptr i64 {w} to ptr"));
                        let line = match other {
                            MirType::Str => format!("  call i64 @kryos_string_retain_opt(ptr {p})"),
                            MirType::Array(_, _) => format!("  call i64 @kryos_array_retain_opt(ptr {p})"),
                            MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_) => {
                                format!("  call ptr @kryos_struct_retain(ptr {p})")
                            }
                            _ => format!("  call void @kryos_arc_retain(ptr {p})"),
                        };
                        self.emit_line(&line);
                    }
                }
            }
            self.emit_line(&format!("  br label %{done}"));
            self.emit_line(&format!("{next}:"));
        }
        self.emit_line(&format!("  br label %{done}"));
        self.emit_line(&format!("{done}:"));
    }

    fn emit_enum_drop_inner(
        &mut self,
        val: &str,
        enum_name: &str,
        func: &MirFunction,
        free_buf: bool,
    ) {
        // Guard: an enum local can legitimately hold null - a callee that
        // throws returns a scalar default 0 before the exception check
        // routes to catch, so the binding's drop at scope exit sees a null
        // pointer. Loading the tag from it was a segfault-after-catch
        // (backlog #16). Mirrors the Cranelift backend's guard.
        let is_null = self.next_temp();
        let body_label = format!("enum_drop_body_{}", self.temp_counter);
        let done_label = format!("enum_drop_done_{}", self.temp_counter);
        self.temp_counter += 1;
        self.emit_line(&format!("  {is_null} = icmp eq ptr {val}, null"));
        self.emit_line(&format!(
            "  br i1 {is_null}, label %{done_label}, label %{body_label}"
        ));
        self.emit_line(&format!("{body_label}:"));
        if free_buf {
            // A boxed enum (kryos_calloc) can have another owner (a
            // callee-owned enum param's entry share): consume it and stop,
            // or the payload is freed under that owner.
            let sh = self.next_temp();
            let is_sh = self.next_temp();
            let owned_label = format!("enum_drop_owned_{}", self.temp_counter);
            self.temp_counter += 1;
            self.emit_line(&format!("  {sh} = call i64 @kryos_struct_release_shared(ptr {val})"));
            self.emit_line(&format!("  {is_sh} = icmp ne i64 {sh}, 0"));
            self.emit_line(&format!(
                "  br i1 {is_sh}, label %{done_label}, label %{owned_label}"
            ));
            self.emit_line(&format!("{owned_label}:"));
        }

        let variants = match self.enum_defs.get(enum_name).cloned() {
            Some(v) => v,
            None => {
                // Unknown enum - free the pointer if requested.
                if free_buf {
                    self.emit_line(&format!("  call void @kryos_free(ptr {val})"));
                }
                self.emit_line(&format!("  br label %{done_label}"));
                self.emit_line(&format!("{done_label}:"));
                return;
            }
        };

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
            // Load the tag (i64 at offset 0).
            let tag = self.next_temp();
            self.emit_line(&format!("  {tag} = load i64, ptr {val}"));

            let merge_label = format!("enum_drop_merge_{}", self.temp_counter);
            self.temp_counter += 1;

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

                let cmp = self.next_temp();
                let variant_label = format!("enum_drop_v{}_{}", idx, self.temp_counter);
                let skip_label = format!("enum_drop_skip{}_{}", idx, self.temp_counter);
                self.temp_counter += 1;

                self.emit_line(&format!("  {cmp} = icmp eq i64 {tag}, {idx}"));
                self.emit_line(&format!(
                    "  br i1 {cmp}, label %{variant_label}, label %{skip_label}"
                ));
                self.emit_line(&format!("{variant_label}:"));

                for (field_idx, field_ty) in &droppable_fields {
                    let offset = (*field_idx + 1) as u32; // +1 to skip tag
                    let gep = self.next_temp();
                    let fv = self.next_temp();
                    self.emit_line(&format!(
                        "  {gep} = getelementptr i64, ptr {val}, i32 {offset}"
                    ));

                    match field_ty {
                        MirType::Str => {
                            self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                            self.emit_line(&format!("  call void @kryos_string_free(ptr {fv})"));
                        }
                        MirType::Array(inner_elem, _) => {
                            self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                            let et = inner_elem.as_ref().clone();
                            self.emit_array_drop(&fv, &et, func);
                        }
                        MirType::Function { .. } => {
                            self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                            self.emit_line(&format!("  call void @kryos_arc_release(ptr {fv})"));
                        }
                        MirType::Map { key, value } => {
                            self.emit_line(&format!("  {fv} = load i64, ptr {gep}"));
                            let (k, v) = (key.as_ref().clone(), value.as_ref().clone());
                            self.emit_map_free(&fv, &k, &v);
                        }
                        MirType::Struct(name) => {
                            // Route through the pre-generated named
                            // `__kryos_drop_<name>` helper (see
                            // emit_type_drop_helpers) instead of inlining
                            // emit_struct_drop again here. A monomorphized
                            // generic enum variant field can be the SAME
                            // struct/enum type currently being dropped (e.g.
                            // `List<T>`'s `Cons(T, List<T>)` -- the tail field
                            // is `List___i64` again); recursing straight into
                            // emit_struct_drop/emit_enum_drop re-enters this
                            // exact generation logic for the same type name
                            // forever -- an unbounded compile-time Rust
                            // recursion that overflows the COMPILER's own
                            // stack while emitting LLVM IR text (confirmed:
                            // crashes `kryos build` itself, before any user
                            // code runs). `__kryos_drop_<name>` is a real
                            // standalone `define void @__kryos_drop_<name>`
                            // that recurses via a genuine LLVM `call`, bounded
                            // at runtime by the actual data depth, not by
                            // Rust call-stack depth at compile time.
                            self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                            let inner = name.clone();
                            self.emit_line(&format!("  call void @__kryos_drop_{inner}(ptr {fv})"));
                        }
                        MirType::Enum(name) => {
                            self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                            let inner = name.clone();
                            // 1.4.1 verifier round 37 (V37-9): an enum payload is a
                            // `kryos_calloc` box (see `enum_is_plain`).
                            if self.enum_is_plain(&inner) {
                                self.emit_line(&format!("  call void @kryos_free(ptr {fv})"));
                            } else {
                                self.emit_line(&format!("  call void @__kryos_drop_{inner}(ptr {fv})"));
                            }
                        }
                        MirType::Shared(_) => {
                            self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                            self.emit_line(&format!("  call void @kryos_arc_release(ptr {fv})"));
                        }
                        MirType::Tuple(tes) => {
                            // A tuple payload is a kryos_calloc box holding the
                            // inline tuple; the variant owns one box owner. The
                            // last owner releases the tuple's heap leaves and
                            // frees the box (same shape as a struct payload).
                            let tty = self.sig_ty_to_llvm(field_ty);
                            if tty.starts_with('{') {
                                let tes = tes.clone();
                                self.emit_line(&format!("  {fv} = load ptr, ptr {gep}"));
                                let sh = self.next_temp();
                                let is_sh = self.next_temp();
                                let uid = self.temp_counter;
                                self.temp_counter += 1;
                                let own = format!("tup_pl_own_{uid}");
                                let end = format!("tup_pl_end_{uid}");
                                self.emit_line(&format!(
                                    "  {sh} = call i64 @kryos_struct_release_shared(ptr {fv})"
                                ));
                                self.emit_line(&format!("  {is_sh} = icmp ne i64 {sh}, 0"));
                                self.emit_line(&format!("  br i1 {is_sh}, label %{end}, label %{own}"));
                                self.emit_line(&format!("{own}:"));
                                self.emit_tuple_drop(&fv, &tty, &tes, func);
                                self.emit_line(&format!("  call void @kryos_free(ptr {fv})"));
                                self.emit_line(&format!("  br label %{end}"));
                                self.emit_line(&format!("{end}:"));
                            }
                        }
                        _ => {}
                    }
                }

                self.emit_line(&format!("  br label %{merge_label}"));
                self.emit_line(&format!("{skip_label}:"));
            }

            // Final skip block falls through to merge.
            self.emit_line(&format!("  br label %{merge_label}"));
            self.emit_line(&format!("{merge_label}:"));
        }

        // Free the heap-allocated enum itself (only when free_buf is true).
        if free_buf {
            self.emit_line(&format!("  call void @kryos_free(ptr {val})"));
        }
        self.emit_line(&format!("  br label %{done_label}"));
        self.emit_line(&format!("{done_label}:"));
    }
}

// ===========================================================================
// Free functions - type mapping and utilities
// ===========================================================================

/// Map a MIR type to its LLVM IR textual representation.
pub fn mir_type_to_llvm(ty: &MirType) -> String {
    match ty {
        MirType::I8 => "i8".into(),
        MirType::I16 => "i16".into(),
        MirType::I32 => "i32".into(),
        MirType::I64 => "i64".into(),
        MirType::I128 => "i128".into(),
        // LLVM has no unsigned integer types - signedness is on the operations.
        MirType::U8 => "i8".into(),
        MirType::U16 => "i16".into(),
        MirType::U32 => "i32".into(),
        MirType::U64 => "i64".into(),
        MirType::U128 => "i128".into(),
        MirType::F32 => "float".into(),
        MirType::F64 => "double".into(),
        MirType::Bool => "i1".into(),
        MirType::Char => "i32".into(),
        MirType::Str => "ptr".into(),
        MirType::Void => "void".into(),
        // Opaque pointers since LLVM 15+.
        MirType::Ptr(_) | MirType::Ref { .. } => "ptr".into(),
        MirType::Shared(_) => "ptr".into(),
        MirType::Array(_, _) => {
            // All arrays are heap-allocated runtime objects (KryosArray*).
            // Sized arrays `[T; N]` lower to the same ptr as `[T]`; the size
            // hint is preserved only at the MIR/type-check level.
            "ptr".into()
        }
        MirType::Tuple(elems) => {
            let parts: Vec<String> = elems.iter().map(mir_type_to_llvm).collect();
            format!("{{ {} }}", parts.join(", "))
        }
        MirType::Struct(name) => format!("%{name}"),
        MirType::Enum(_) => {
            // Enum type is resolved dynamically by enum_llvm_type().
            // Fallback: treat as i64 (just the tag).
            "i64".into()
        }
        MirType::Function { params: _, ret: _ } => {
            // Function types in LLVM IR: ret_ty (param_tys)
            // But in most contexts we use `ptr` for function pointers.
            "ptr".into()
        }
        MirType::DynTrait(_) => {
            // Fat pointer: (data_ptr, vtable_ptr) - represented as i64.
            "i64".into()
        }
        MirType::Map { .. } => {
            // Heap-allocated map: runtime handle stored as i64.
            "i64".into()
        }
    }
}

/// Map an inline constant to its LLVM IR value string.
fn constant_to_llvm(c: &Constant) -> String {
    match c {
        Constant::Int(v) => v.to_string(),
        Constant::Float(v) => float_to_llvm_hex(*v),
        Constant::Bool(true) => "1".into(),
        Constant::Bool(false) => "0".into(),
        Constant::Str(_) => {
            // String constants are referenced via their global pointer;
            // this path is for operands, which shouldn't normally appear
            // as bare Constant::Str in non-assign positions.
            "null".into()
        }
        Constant::None => "null".into(),
    }
}

/// Infer the LLVM type for an inline constant.
fn constant_type(c: &Constant) -> String {
    match c {
        Constant::Int(_) => "i64".into(),
        Constant::Float(_) => "double".into(),
        Constant::Bool(_) => "i1".into(),
        Constant::Str(_) => "ptr".into(),
        Constant::None => "ptr".into(),
    }
}

/// Every string `type_of()` can resolve to -- interned up front during prescan
/// so the chosen name's string global is always defined (see prescan_rvalue).
const TYPE_OF_NAMES: &[&str] = &[
    "i8", "i16", "i32", "i64", "i128", "u8", "u16", "u32", "u64", "u128", "f32", "f64", "bool",
    "char", "str", "void", "ptr", "ref", "shared", "array", "tuple", "struct", "enum", "fn", "dyn",
    "map",
];

/// The Kryos `type_of()` name string for an operand's STATIC MIR type. Mirrors
/// the Cranelift backend so both agree; resolving at compile time is required
/// because `type_of` was routed to a runtime `kryos_builtin_type_of(i64)` that
/// only saw the erased i64 slot, reporting "i64" for a concretely-typed
/// array/struct/str on AOT while the JIT returned the real tag.
/// `kryos_array_dup`'s element kind for an array of `elem`: 1 retains a
/// str/array/map header, 4 a struct or enum box (`kryos_struct_retain`), 2 an
/// arc box (a closure, `Shared`); 0 copies the buffer only. The array drop
/// releases every one of those element types, so a dup that skips them
/// leaves two arrays owning one reference. As `array_elem_dup_kind` in
/// kryos-mir.
fn array_dup_kind(elem: &MirType) -> i64 {
    match elem {
        MirType::Str | MirType::Array(_, _) | MirType::Map { .. } => 1,
        MirType::Struct(_) | MirType::Enum(_) => 4,
        MirType::Function { .. } | MirType::Shared(_) => 2,
        // A tuple element is a `kryos_calloc` box here, so a copy takes an
        // owner-count retain (kind 4), released by the array drop below.
        MirType::Tuple(_) if kryos_mir::ir::tuple_array_elem_releasable(elem) => 4,
        _ => 0,
    }
}

/// MIR names a tuple-array dup with `TUPLE_ELEM_DUP_KIND` (it cannot know a
/// backend's tuple representation); LLVM's array element is a counted box,
/// dup kind 4.
fn remap_tuple_dup_kind(func: &str, args: &[Operand]) -> Option<Vec<Operand>> {
    if func == "kryos_array_dup"
        && args.len() == 2
        && matches!(&args[1], Operand::Constant(Constant::Int(k)) if *k == kryos_mir::ir::TUPLE_ELEM_DUP_KIND)
    {
        return Some(vec![args[0].clone(), Operand::Constant(Constant::Int(4))]);
    }
    if func == "kryos_array_concat_owned"
        && args.len() == 3
        && matches!(&args[2], Operand::Constant(Constant::Int(k)) if *k == kryos_mir::ir::TUPLE_ELEM_DUP_KIND)
    {
        return Some(vec![args[0].clone(), args[1].clone(), Operand::Constant(Constant::Int(4))]);
    }
    None
}

fn mir_type_name_of_operand(op: &Operand, func: &MirFunction) -> &'static str {
    match op {
        Operand::Local(id) => func
            .locals
            .iter()
            .find(|l| l.id == *id)
            .map(|l| mir_type_name(&l.ty))
            .unwrap_or("i64"),
        Operand::Constant(c) => match c {
            Constant::Int(_) => "i64",
            Constant::Float(_) => "f64",
            Constant::Bool(_) => "bool",
            Constant::Str(_) => "str",
            Constant::None => "void",
        },
    }
}

/// Maps a MIR type to its Kryos `type_of()` name string.
fn mir_type_name(ty: &MirType) -> &'static str {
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

/// Check if an LLVM type string represents a floating-point type.
fn is_float_type(ty: &str) -> bool {
    ty == "float" || ty == "double"
}

/// Get a rough bit-width for an LLVM type (for deciding sext vs trunc, etc.).
fn llvm_type_width(ty: &str) -> u32 {
    match ty {
        "i1" => 1,
        "i8" => 8,
        "i16" => 16,
        "i32" => 32,
        "i64" => 64,
        "i128" => 128,
        "float" => 32,
        "double" => 64,
        "ptr" => 64,
        _ => 64, // Default
    }
}

/// Convert an f64 to LLVM's hexadecimal floating-point representation.
/// LLVM uses IEEE 754 double in hex: `0xHHHHHHHHHHHHHHHH`.
fn float_to_llvm_hex(v: f64) -> String {
    if v == 0.0 && !v.is_sign_negative() {
        return "0.0".to_string();
    }
    let bits = v.to_bits();
    format!("0x{:016X}", bits)
}

/// Return a suitable zero/default value for an LLVM type string.
/// Split a top-level LLVM aggregate type string `{ T1, T2, ... }` into its
/// field type strings, respecting nesting (`{`/`[`/`(`). Returns empty for
/// non-aggregate inputs.
fn split_aggregate_fields(agg: &str) -> Vec<String> {
    let t = agg.trim();
    let inner = match t.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        Some(i) => i,
        None => return Vec::new(),
    };
    let mut fields = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in inner.chars() {
        match c {
            '{' | '[' | '(' => {
                depth += 1;
                cur.push(c);
            }
            '}' | ']' | ')' => {
                depth -= 1;
                cur.push(c);
            }
            ',' if depth == 0 => {
                fields.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        fields.push(cur.trim().to_string());
    }
    fields
}


/// Mirror of the Cranelift backend's post-call exception-check filter:
/// check after user-function and indirect/vtable calls; skip the runtime's
/// own kryos_* helpers and pure builtins that can never throw.
///
/// `assert_eq` is only skipped when it matches the true builtin intrinsic's
/// own arity (exactly 2 args -- see the `"assert_eq" if args.len() == 2`
/// dispatch above, which lowers to `kryos_builtin_assert_eq` and aborts the
/// process directly, never returning). Any other arg count -- e.g.
/// `std::test`'s 3-arg `assert_eq(actual, expected, msg)`, or a user
/// function reusing the name -- is a real function call that can throw and
/// return normally, so it must not be excluded. See the matching comment on
/// `is_unwind_source` in kryos-mir/src/lower.rs.
fn post_call_exception_check_applies(value: &RValue) -> bool {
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

/// True if any function in the module calls `kryos_exception_throw` (what
/// `throw` lowers to, and the only thing that sets the catchable-exception
/// flag - native panics abort the process instead). When this is false the
/// auto post-call exception check is provably dead and can be elided.
/// Conservative: a CallIndirect/VtableCall to an unknown target could in
/// principle reach a throw, so their presence also forces `true`.
fn module_has_throw(functions: &[MirFunction]) -> bool {
    functions.iter().any(|f| {
        f.blocks.iter().any(|bb| {
            bb.instructions.iter().any(|inst| {
                if let Instruction::Assign { value, .. } = inst {
                    match value {
                        RValue::Call { func, .. } => func == "kryos_exception_throw",
                        RValue::CallIndirect { .. } | RValue::VtableCall { .. } => true,
                        _ => false,
                    }
                } else {
                    false
                }
            })
        })
    })
}

fn default_value_for_type(ty: &str) -> &str {
    match ty {
        "float" | "double" => "0.0",
        "ptr" => "null",
        "void" => "void",
        // Aggregate types (struct %Name, tuple/struct {..}, array [..]) cannot
        // use the integer literal `0` - `ret {i64,i64,i64} 0` is malformed IR.
        // This fires on the implicit fallthrough return of an aggregate-returning
        // function (e.g. every std::json `-> JsonValue` helper's dead default
        // block emitted `ret {i64,i64,i64} 0`).
        _ if ty.starts_with('{') || ty.starts_with('%') || ty.starts_with('[') => {
            "zeroinitializer"
        }
        _ => "0", // i1, i8, i16, i32, i64, i128
    }
}

/// Escape a string for use in an LLVM IR constant array.
/// Non-printable and special characters become `\xx`.
fn llvm_escape_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'\\' => out.push_str("\\5C"),
            b'"' => out.push_str("\\22"),
            b'\n' => out.push_str("\\0A"),
            b'\r' => out.push_str("\\0D"),
            b'\t' => out.push_str("\\09"),
            0x20..=0x7E => out.push(b as char),
            _ => out.push_str(&format!("\\{:02X}", b)),
        }
    }
    out
}

/// Return the known LLVM parameter types for Kryos runtime functions.
/// These are used to coerce arguments correctly when calling runtime functions
/// that are not in the user-defined function table (func_param_types).
fn runtime_param_types(fname: &str) -> Option<Vec<String>> {
    match fname {
        "kryos_array_typed_release_if_ne" => Some(vec!["ptr".into(), "ptr".into(), "i64".into()]),
        "kryos_fn_retain" => Some(vec!["i64".into()]),
        "kryos_fn_release_if_ne" => Some(vec!["i64".into(), "i64".into()]),
        "kryos_tuple_box_release_if_ne" => Some(vec!["i64".into(), "i64".into(), "i64".into()]),
        // kryos_array_set(ptr arr, i64 idx, i64 val) -> void
        // Values are stored as raw i64 bits (floats bitcast to i64).
        "kryos_array_set" => Some(vec!["ptr".into(), "i64".into(), "i64".into()]),
        // kryos_array_push(ptr arr, i64 val) -> void
        "kryos_array_push" => Some(vec!["ptr".into(), "i64".into()]),
        // kryos_array_get(ptr arr, i64 idx) -> i64
        "kryos_array_get" => Some(vec!["ptr".into(), "i64".into()]),
        // kryos_map_insert(i64 map, i64 key, i64 val) -> void
        "kryos_map_insert" => Some(vec!["i64".into(), "i64".into(), "i64".into()]),
        // kryos_map_get(i64 map, i64 key) -> i64
        "kryos_map_get" => Some(vec!["i64".into(), "i64".into()]),
        // str-key map variants: the string key is coerced to an i64 handle. Without
        // these the string key was passed as `ptr`, mismatching the i64 declares.
        "kryos_map_insert_str" => Some(vec!["i64".into(), "i64".into(), "i64".into()]),
        // http_request(method, url, headers, body, timeout_ms) - all str
        // handles + i64, passed as i64 slots to kryos_http_request_ks.
        "http_request" => Some(vec![
            "i64".into(),
            "i64".into(),
            "i64".into(),
            "i64".into(),
            "i64".into(),
        ]),
        "kryos_map_get_str" => Some(vec!["i64".into(), "i64".into()]),
        "kryos_map_get_or_empty" | "kryos_map_get_str_or_empty" => {
            Some(vec!["i64".into(), "i64".into(), "i64".into()])
        }
        // Borrow-to-own retains for container reads (double-free fix).
        "kryos_string_retain_opt" | "kryos_array_retain_opt" => Some(vec!["ptr".into()]),
        "kryos_array_dup"
        | "kryos_array_contains"
        | "kryos_array_contains_str"
        | "kryos_array_contains_f64" => {
            Some(vec!["ptr".into(), "i64".into()])
        }
        "kryos_map_retain_opt" => Some(vec!["i64".into()]),
        // An f64 key is passed as its raw bits, like kryos_map_get/insert
        // (without this a `map<f64, S>` read always took the missing-key
        // default on AOT).
        "kryos_map_delete_str" | "kryos_map_has_str" | "kryos_map_has" | "kryos_map_delete" => {
            Some(vec!["i64".into(), "i64".into()])
        }
        "kryos_map_keys_str" => Some(vec!["i64".into()]),
        // C math functions - single double argument
        "sqrt" | "floor" | "ceil" | "round" | "sin" | "cos" | "tan"
        | "log" | "log2" | "log10" | "fabs" => Some(vec!["double".into()]),
        _ => None,
    }
}
