//! MIR data structures - instructions, basic blocks, control flow graph.
//!
//! The MIR is a low-level representation that sits between the AST and codegen
//! backends (Cranelift / LLVM). It uses a control-flow graph of basic blocks
//! where each block contains a list of instructions and a single terminator.

use std::collections::{HashMap, HashSet};
use std::fmt;

// ---------------------------------------------------------------------------
// Identifiers
// ---------------------------------------------------------------------------

/// Index into `MirFunction::locals`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocalId(pub u32);

/// Index into `MirFunction::blocks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlockId(pub u32);

impl fmt::Display for LocalId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "_{}", self.0)
    }
}

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bb{}", self.0)
    }
}

// ---------------------------------------------------------------------------
// Enum definitions
// ---------------------------------------------------------------------------

/// A single variant in an enum definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumVariantDef {
    pub name: String,
    pub fields: Vec<MirType>,
}

// ---------------------------------------------------------------------------
// Trait definitions (for MIR-level trait tracking)
// ---------------------------------------------------------------------------

/// A single method signature within a trait definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraitMethodSig {
    pub name: String,
    pub param_types: Vec<MirType>,
    pub ret_ty: MirType,
}

// ---------------------------------------------------------------------------
// Types (MIR-level, decoupled from AST TypeExpr)
// ---------------------------------------------------------------------------

/// Pseudo-call `RValue::Call { func: STRUCT_SHARE_FN, args: [s] }`: give the
/// struct value in local `s` one more owner. Not a runtime symbol -- every
/// backend lowers it: Cranelift to `kryos_struct_retain(box)`, LLVM to a
/// retain of each heap leaf of the inline aggregate, WASM to nothing.
pub const STRUCT_SHARE_FN: &str = "kryos_struct_share";

/// A synthesized value-copy helper (`__kryos_vcopy_<T>` / `__kryos_pcopy_<T>`,
/// finish item A20). Its body only builds structs / tuples / arrays from
/// copies of its argument: nothing in it can throw. The call is an ordinary
/// user-function call everywhere else, but the post-call exception check (and
/// the early return that drops every named local) is dead code for it, and one
/// per copy made a function with K copy sites cost O(K^2) blocks.
pub fn is_nothrow_copy_helper(name: &str) -> bool {
    name.starts_with("__kryos_vcopy_") || name.starts_with("__kryos_pcopy_")
}

/// The calls after which the Cranelift and LLVM backends check the exception
/// flag and return from the function if it is set (unless the MIR puts its own
/// `kryos_exception_check` right after the call: a throwing call in a `try`).
/// A throw in any other call stays pending until the next check. Both
/// backends and the ownership verifier read this one list.
///
/// `assert_eq` is excluded only at the true intrinsic's arity (exactly 2
/// args, which lowers to `kryos_builtin_assert_eq` and aborts, never
/// returning). Any other arg count (`std::test`'s 3-arg `assert_eq`, or a
/// user function reusing the name) is a real call that can throw and return.
/// See the matching comment on `is_unwind_source` in lower.rs.
pub fn backend_checks_after_call(value: &RValue) -> bool {
    match value {
        RValue::Call { func, args } => {
            let true_assert_eq_intrinsic = func == "assert_eq" && args.len() == 2;
            !func.starts_with("kryos_")
                && !true_assert_eq_intrinsic
                && !is_nothrow_copy_helper(func)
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

/// The per-type helper a backend emits to release one tuple map value whose
/// elements the runtime's flat tuple kinds cannot describe (an enum, a struct,
/// a closure, a nested tuple), passed to `kryos_map_free_with`. Named by an
/// FNV-1a hash of the type so every use of one tuple type shares one helper.
pub fn mapval_tuple_drop_name(ty: &MirType) -> String {
    let h = format!("{ty:?}")
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("__kryos_mapval_tdrop_{h:016x}")
}

/// A map value that is itself a map whose values need a per-type release
/// (a struct, an enum or a tuple, also one more map level down). The
/// runtime's packed map kinds name such a value only as "a box": freeing the
/// outer map released each inner struct's box but not what it owns (a map of
/// maps of structs with a map field leaked every inner map, 1.4.1 verifier
/// round 6). Such a value is released through a per-type helper named by
/// [`mapval_tuple_drop_name`] that drops it like a local of its type.
///
/// An ARRAY map value whose elements own memory beyond a flat `str` (a
/// struct, an enum, a tuple, a closure, a nested array or map) takes the same
/// helper: the runtime's array kinds free one level only and cannot run a
/// struct's drop, so `map<str, [T]>` leaked every element box and its fields
/// and `map<str, [[str]]>` every inner string (1.4.1 verifier round 7).
pub fn map_value_map_needs_typed_drop(ty: &MirType) -> bool {
    match ty {
        MirType::Map { value, .. } => match value.as_ref() {
            MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_) => true,
            inner @ (MirType::Map { .. } | MirType::Array(_, _)) => map_value_map_needs_typed_drop(inner),
            _ => false,
        },
        MirType::Array(e, _) => matches!(
            e.as_ref(),
            MirType::Struct(_)
                | MirType::Enum(_)
                | MirType::Tuple(_)
                | MirType::Function { .. }
                | MirType::Shared(_)
                | MirType::Array(_, _)
                | MirType::Map { .. }
        ),
        _ => false,
    }
}

/// Every tuple type that is the value type of a map somewhere inside `ty`,
/// and every map-typed map value [`map_value_map_needs_typed_drop`] accepts.
pub fn collect_map_tuple_values(ty: &MirType, out: &mut Vec<MirType>) {
    match ty {
        MirType::Map { key, value } => {
            if (matches!(value.as_ref(), MirType::Tuple(_)) || map_value_map_needs_typed_drop(value))
                && !out.contains(value)
            {
                out.push(value.as_ref().clone());
            }
            collect_map_tuple_values(key, out);
            collect_map_tuple_values(value, out);
        }
        MirType::Array(e, _) | MirType::Shared(e) | MirType::Ptr(e) | MirType::Ref { inner: e, .. } => {
            collect_map_tuple_values(e, out)
        }
        MirType::Tuple(es) => es.iter().for_each(|e| collect_map_tuple_values(e, out)),
        MirType::Function { params, ret } => {
            params.iter().for_each(|e| collect_map_tuple_values(e, out));
            collect_map_tuple_values(ret, out);
        }
        _ => {}
    }
}

/// `kryos_array_dup` element kind for an array of tuples. A tuple element is a
/// refcounted KryosArray on Cranelift (the dup retains it like any array
/// header, kind 1) but a `kryos_calloc` box on LLVM (an owner-count retain,
/// kind 4), so MIR cannot name the runtime kind: each backend rewrites this
/// one to its own when it lowers the call.
pub const TUPLE_ELEM_DUP_KIND: i64 = 6;

/// The locals some `Drop` instruction of `func` releases.
pub fn dropped_local_ids(func: &MirFunction) -> HashSet<u32> {
    func.blocks
        .iter()
        .flat_map(|b| b.instructions.iter())
        .filter_map(|i| match i {
            Instruction::Drop { local } => Some(local.0),
            _ => None,
        })
        .collect()
}

/// The locals some `return` of `func` hands to the caller. Such a local has
/// no `Drop` (the return moves it out), yet the function owns it until that
/// return, so a throw before it must release it (1.4.1 round 65: `let s =
/// "s" + ..` then a throwing call then `return s` leaked one `s` per throw).
pub fn returned_local_ids(func: &MirFunction) -> HashSet<u32> {
    func.blocks
        .iter()
        .filter_map(|b| match &b.terminator {
            Terminator::Return(Some(Operand::Local(l))) => Some(l.0),
            _ => None,
        })
        .collect()
}

/// Whether a local of type `ty` is one the exception early return of both
/// backends releases (1.4.1 rounds 63-65): a heap kind, and only when
/// `dropped` (the function drops it somewhere, or a `return` moves it out:
/// `returned_local_ids`). MIR keeps a local's drops only
/// where the function owns it (a tuple an escape shares keeps none,
/// `strip_escaping_tuple_drops`; a `?` arm binding whose reference moved into
/// the join slot has none), so a local with none is not ours: releasing it
/// freed the moved value twice (round 64, `let e = rea(i)?` then a throw).
pub fn exception_cleanup_kind(ty: &MirType, dropped: bool) -> bool {
    dropped
        && matches!(
            ty,
            MirType::Str
                | MirType::Function { .. }
                | MirType::Struct(_)
                | MirType::Array(_, _)
                | MirType::Enum(_)
                | MirType::Shared(_)
                | MirType::Map { .. }
                | MirType::Tuple(_)
                | MirType::DynTrait(_)
        )
}

/// A tuple whose array-element release is sound on both backends: every
/// element a scalar, `str`, array, map, an owned struct or enum, a closure, or
/// such a tuple (what a tuple local's
/// Drop releases without any ownership context). An array of such tuples owns
/// each element once: the literal / `push` stores one reference, a copy
/// retains it (`TUPLE_ELEM_DUP_KIND`), the array's last drop releases it.
pub fn tuple_array_elem_releasable(elem: &MirType) -> bool {
    let MirType::Tuple(es) = elem else { return false };
    !es.is_empty()
        && es.iter().all(|e| match e {
            MirType::I8
            | MirType::I16
            | MirType::I32
            | MirType::I64
            | MirType::U8
            | MirType::U16
            | MirType::U32
            | MirType::U64
            | MirType::F32
            | MirType::F64
            | MirType::Bool
            | MirType::Char
            | MirType::Str
            | MirType::Array(_, _)
            | MirType::Map { .. } => true,
            MirType::Tuple(_) => tuple_array_elem_releasable(e),
            MirType::Struct(n) => owned_struct_registered(n),
            // A shareable enum element (1.4.1): owned by the tuple like a
            // tuple local's, so a container's overwrite / drop releases it.
            MirType::Enum(n) => owned_enum_registered(n),
            // A closure or `shared` element: an arc the tuple owns (the literal
            // retains it).
            MirType::Function { .. } | MirType::Shared(_) => true,
            _ => false,
        })
}

/// Names of struct/enum types that can reach themselves through owning fields
/// (directly, through another type, or through an array/tuple/map element).
/// Their drop helpers are split into a body plus a `kryos_drop_call` wrapper so
/// a 1M-deep chain is dropped from a worklist, not by one native frame per node.
pub fn recursive_drop_types(
    struct_defs: &HashMap<String, Vec<(String, MirType)>>,
    enum_defs: &HashMap<String, Vec<EnumVariantDef>>,
) -> HashSet<String> {
    fn refs(t: &MirType, out: &mut Vec<String>) {
        match t {
            MirType::Struct(n) | MirType::Enum(n) => out.push(n.clone()),
            MirType::Array(e, _) => refs(e, out),
            MirType::Tuple(es) => es.iter().for_each(|e| refs(e, out)),
            MirType::Map { key, value } => {
                refs(key, out);
                refs(value, out);
            }
            _ => {}
        }
    }
    let mut edges: HashMap<&str, Vec<String>> = HashMap::new();
    for (n, fields) in struct_defs {
        let mut v = Vec::new();
        fields.iter().for_each(|(_, t)| refs(t, &mut v));
        edges.insert(n.as_str(), v);
    }
    for (n, variants) in enum_defs {
        let mut v = Vec::new();
        variants.iter().for_each(|var| var.fields.iter().for_each(|t| refs(t, &mut v)));
        edges.entry(n.as_str()).or_default().extend(v);
    }
    let mut out = HashSet::new();
    for &start in edges.keys() {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut stack: Vec<&str> = edges[start].iter().map(|s| s.as_str()).collect();
        while let Some(n) = stack.pop() {
            if n == start {
                out.insert(start.to_string());
                break;
            }
            if seen.insert(n) {
                if let Some(next) = edges.get(n) {
                    stack.extend(next.iter().map(|s| s.as_str()));
                }
            }
        }
    }
    out
}

/// Names of the structs whose values are owner-counted boxes any holder may
/// share (non-`@copy`, `struct_is_shareable`): the struct elements a tuple
/// owns, and so an array of such tuples releases (LEDGER item A18). Lowering
/// fills it from its own struct table (`register_owned_structs`) before any
/// backend asks, so MIR and both backends agree on one predicate. Per thread:
/// a compile lowers and generates code on one thread, and a compile on
/// another thread (or a lowering-cache replay restoring its own snapshot)
/// must not change the predicate this one sees.
type OwnedSet = std::cell::RefCell<Option<std::collections::HashSet<String>>>;

thread_local! {
    static OWNED_STRUCTS: OwnedSet = const { std::cell::RefCell::new(None) };
    /// The enum analog of `OWNED_STRUCTS` (lowering's `is_owned_enum_ty`).
    static OWNED_ENUMS: OwnedSet = const { std::cell::RefCell::new(None) };
}

fn register_owned(reg: &'static std::thread::LocalKey<OwnedSet>, owned: &[String], not_owned: &[String]) {
    reg.with(|g| {
        let mut g = g.borrow_mut();
        let set = g.get_or_insert_with(std::collections::HashSet::new);
        for n in not_owned {
            set.remove(n);
        }
        for n in owned {
            set.insert(n.clone());
        }
    });
}

fn owned_registered(reg: &'static std::thread::LocalKey<OwnedSet>, name: &str) -> bool {
    reg.with(|g| g.borrow().as_ref().is_some_and(|s| s.contains(name)))
}

/// The kryos-rt drop thunk (`kryos_arc_drop_*`) a `shared` block registers when
/// its 8-byte payload slot holds a heap handle of type `ty`; None when the
/// payload is a scalar or is released another way (a struct / enum box has its
/// own `__kryos_arc_drop_<T>`). Both codegens call it at `RValue::ArcAlloc`.
/// A closure capture box (`__capbox_N` / `__capvar_N`) is an ArcAlloc too, but
/// it holds the captured variable's value without owning it: no payload drop.
pub fn arc_alloc_is_capture_box(dest_name: Option<&str>) -> bool {
    dest_name.is_some_and(|n| n.starts_with("__capbox_") || n.starts_with("__capvar_"))
}

/// Every name `arc_payload_drop_fn` can return (the LLVM module declares them).
pub const ARC_PAYLOAD_DROP_FNS: &[&str] = &[
    "kryos_arc_drop_str",
    "kryos_arc_drop_arc",
    "kryos_arc_drop_arr",
    "kryos_arc_drop_arr_str",
    "kryos_arc_drop_arr_arr",
    "kryos_arc_drop_arr_map",
    "kryos_arc_drop_arr_arc",
    "kryos_arc_drop_map_ii",
    "kryos_arc_drop_map_is",
    "kryos_arc_drop_map_ia",
    "kryos_arc_drop_map_im",
    "kryos_arc_drop_map_if",
    "kryos_arc_drop_map_si",
    "kryos_arc_drop_map_ss",
    "kryos_arc_drop_map_sa",
    "kryos_arc_drop_map_sm",
    "kryos_arc_drop_map_sf",
];

/// An element the flat `kryos_arc_drop_*` thunks release completely: a
/// scalar, a str, or an arc (closure / `shared` / `dyn`). Any other element
/// (a nested array or map, a tuple, a struct, an enum) owns memory those
/// thunks never reach.
fn arc_payload_flat_elem(t: &MirType) -> bool {
    matches!(
        t,
        MirType::I8
            | MirType::I16
            | MirType::I32
            | MirType::I64
            | MirType::U8
            | MirType::U16
            | MirType::U32
            | MirType::U64
            | MirType::F32
            | MirType::F64
            | MirType::Bool
            | MirType::Char
            | MirType::Str
            | MirType::Function { .. }
            | MirType::Shared(_)
            | MirType::DynTrait(_)
    )
}

/// The backend-emitted typed drop (`__kryos_arc_tdrop_<hash>`) of a `shared`
/// array / map payload whose elements own memory: it releases the payload
/// handle the way a local of that type is dropped (1.4.1 verifier round 2:
/// `shared([["a"]])`, `shared([(s, 1)])`, `shared([S {..}])`, `shared(m)` of a
/// map of tuples / structs / arrays leaked the elements). Named by an FNV-1a
/// hash of the type, like `mapval_tuple_drop_name`.
pub fn arc_payload_typed_drop(ty: &MirType) -> Option<String> {
    let typed = match ty {
        MirType::Array(e, _) => !arc_payload_flat_elem(e),
        MirType::Map { value, .. } => !arc_payload_flat_elem(value),
        _ => false,
    };
    typed.then(|| {
        let h = format!("{ty:?}")
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
        format!("__kryos_arc_tdrop_{h:016x}")
    })
}

pub fn arc_payload_drop_fn(ty: &MirType) -> Option<&'static str> {
    if arc_payload_typed_drop(ty).is_some() {
        return None;
    }
    let elem_kind = |t: &MirType| match t {
        MirType::Str => 's',
        MirType::Array(..) => 'a',
        MirType::Map { .. } => 'm',
        MirType::Function { .. } | MirType::Shared(_) | MirType::DynTrait(_) => 'f',
        _ => 'i',
    };
    Some(match ty {
        MirType::Str => "kryos_arc_drop_str",
        MirType::Function { .. } | MirType::Shared(_) | MirType::DynTrait(_) => "kryos_arc_drop_arc",
        MirType::Array(e, _) => match elem_kind(e) {
            's' => "kryos_arc_drop_arr_str",
            'a' => "kryos_arc_drop_arr_arr",
            'm' => "kryos_arc_drop_arr_map",
            'f' => "kryos_arc_drop_arr_arc",
            _ => "kryos_arc_drop_arr",
        },
        MirType::Map { key, value } => match (matches!(**key, MirType::Str), elem_kind(value)) {
            (false, 'i') => "kryos_arc_drop_map_ii",
            (false, 's') => "kryos_arc_drop_map_is",
            (false, 'a') => "kryos_arc_drop_map_ia",
            (false, 'm') => "kryos_arc_drop_map_im",
            (false, _) => "kryos_arc_drop_map_if",
            (true, 'i') => "kryos_arc_drop_map_si",
            (true, 's') => "kryos_arc_drop_map_ss",
            (true, 'a') => "kryos_arc_drop_map_sa",
            (true, 'm') => "kryos_arc_drop_map_sm",
            (true, _) => "kryos_arc_drop_map_sf",
        },
        _ => return None,
    })
}

pub fn register_owned_structs(owned: &[String], not_owned: &[String]) {
    register_owned(&OWNED_STRUCTS, owned, not_owned);
}

fn owned_struct_registered(name: &str) -> bool {
    owned_registered(&OWNED_STRUCTS, name)
}

/// Both owned-type registries, as lowering left them (the lowering cache
/// snapshots and restores them with the rest of the lowering state).
pub(crate) type OwnedRegistries = (
    Option<std::collections::HashSet<String>>,
    Option<std::collections::HashSet<String>>,
);

pub(crate) fn owned_registries() -> OwnedRegistries {
    (OWNED_STRUCTS.with(|g| g.borrow().clone()), OWNED_ENUMS.with(|g| g.borrow().clone()))
}

pub(crate) fn set_owned_registries(r: OwnedRegistries) {
    OWNED_STRUCTS.with(|g| *g.borrow_mut() = r.0);
    OWNED_ENUMS.with(|g| *g.borrow_mut() = r.1);
}

pub fn register_owned_enums(owned: &[String], not_owned: &[String]) {
    register_owned(&OWNED_ENUMS, owned, not_owned);
}

fn owned_enum_registered(name: &str) -> bool {
    owned_registered(&OWNED_ENUMS, name)
}

/// An array whose overwrite releases its elements through the backends'
/// type-directed array drop (`Instruction::DropIfNe` on the array local): an
/// array of releasable tuples, or of structs / enums, whose elements are
/// counted boxes the array owns once (`push` shares the stored value, a copy
/// of the array retains every element). The untyped `kryos_array_release_if_ne`
/// frees only the header and buffer, so `xs = []` over `[Struct]` leaked every
/// element box (LEDGER item A10).
///
/// 1.4.1 round 8: also an array of arrays of `str` / maps, and an array of
/// maps (`[[str]]`, `[map<str, str>]`): the kind-based release frees one
/// level, so the inner strings / map entries leaked on `m[k] = []`.
///
/// 1.4.1 round 13: also an array of closures (`GF = []` over `[fn() -> str]`
/// released no closure when nothing else held the array).
pub fn array_overwrite_elem_releasable(elem: &MirType) -> bool {
    match elem {
        MirType::Struct(_) | MirType::Enum(_) | MirType::Map { .. } | MirType::Function { .. } => true,
        MirType::Array(inner, _) => {
            matches!(inner.as_ref(), MirType::Str | MirType::Map { .. }) || array_overwrite_elem_releasable(inner)
        }
        _ => tuple_array_elem_releasable(elem),
    }
}

/// MIR-level type representation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MirType {
    I8,
    I16,
    I32,
    I64,
    I128,
    U8,
    U16,
    U32,
    U64,
    U128,
    F32,
    F64,
    Bool,
    Char,
    Str,
    Void,
    Ptr(Box<MirType>),
    Ref {
        inner: Box<MirType>,
        mutable: bool,
    },
    Shared(Box<MirType>),
    Array(Box<MirType>, Option<u64>),
    Tuple(Vec<MirType>),
    Struct(String),
    Enum(String),
    Function {
        params: Vec<MirType>,
        ret: Box<MirType>,
    },
    /// Dynamic trait object: fat pointer (data_ptr, vtable_ptr).
    DynTrait(String),
    /// Heap-allocated map: runtime handle stored as i64.
    Map {
        key: Box<MirType>,
        value: Box<MirType>,
    },
}

impl fmt::Display for MirType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MirType::I8 => write!(f, "i8"),
            MirType::I16 => write!(f, "i16"),
            MirType::I32 => write!(f, "i32"),
            MirType::I64 => write!(f, "i64"),
            MirType::I128 => write!(f, "i128"),
            MirType::U8 => write!(f, "u8"),
            MirType::U16 => write!(f, "u16"),
            MirType::U32 => write!(f, "u32"),
            MirType::U64 => write!(f, "u64"),
            MirType::U128 => write!(f, "u128"),
            MirType::F32 => write!(f, "f32"),
            MirType::F64 => write!(f, "f64"),
            MirType::Bool => write!(f, "bool"),
            MirType::Char => write!(f, "char"),
            MirType::Str => write!(f, "str"),
            MirType::Void => write!(f, "void"),
            MirType::Ptr(inner) => write!(f, "*{inner}"),
            MirType::Ref {
                inner,
                mutable: true,
            } => write!(f, "&mut {inner}"),
            MirType::Ref {
                inner,
                mutable: false,
            } => write!(f, "&{inner}"),
            MirType::Shared(inner) => write!(f, "shared {inner}"),
            MirType::Array(elem, Some(n)) => write!(f, "[{elem}; {n}]"),
            MirType::Array(elem, None) => write!(f, "[{elem}]"),
            MirType::Tuple(elems) => {
                write!(f, "(")?;
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{e}")?;
                }
                write!(f, ")")
            }
            MirType::Struct(name) => write!(f, "{name}"),
            MirType::Enum(name) => write!(f, "{name}"),
            MirType::Function { params, ret } => {
                write!(f, "fn(")?;
                for (i, p) in params.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{p}")?;
                }
                write!(f, ") -> {ret}")
            }
            MirType::DynTrait(name) => write!(f, "dyn {name}"),
            MirType::Map { key, value } => write!(f, "Map<{key}, {value}>"),
        }
    }
}

// ---------------------------------------------------------------------------
// Module / Function / Local
// ---------------------------------------------------------------------------

/// Module-level metadata needed by codegen before per-function emission.
/// Split from `MirModule` to support incremental per-function codegen.
#[derive(Debug, Clone, PartialEq)]
pub struct MirModuleHeader {
    pub struct_defs: HashMap<String, Vec<(String, MirType)>>,
    pub enum_defs: HashMap<String, Vec<EnumVariantDef>>,
    pub trait_vtables: HashMap<(String, String), Vec<String>>,
    pub copy_structs: HashSet<String>,
}

/// Top-level MIR module — a collection of functions.
#[derive(Debug, Clone, PartialEq)]
pub struct MirModule {
    pub functions: Vec<MirFunction>,
    /// Struct definitions: struct name -> ordered list of (field_name, field_type).
    /// Used by codegen to compute memory layouts for struct allocation and field access.
    pub struct_defs: HashMap<String, Vec<(String, MirType)>>,
    /// Enum definitions: enum name -> ordered list of variants with their field types.
    pub enum_defs: HashMap<String, Vec<EnumVariantDef>>,
    /// Trait vtable map: (concrete_type, trait_name) -> ordered list of mangled method names.
    /// Used by codegen to build vtables for dynamic dispatch.
    pub trait_vtables: HashMap<(String, String), Vec<String>>,
    /// Structs annotated with `@copy` — assignment copies the value instead of
    /// moving the pointer.  Used by codegen to emit deep copies.
    pub copy_structs: HashSet<String>,
}

impl MirModule {
    /// Split the module into header metadata and the function list.
    /// Allows codegen to prescan all functions for cross-function metadata, then
    /// drain and emit functions one at a time to reduce peak memory.
    pub fn into_header_and_functions(self) -> (MirModuleHeader, Vec<MirFunction>) {
        let header = MirModuleHeader {
            struct_defs: self.struct_defs,
            enum_defs: self.enum_defs,
            trait_vtables: self.trait_vtables,
            copy_structs: self.copy_structs,
        };
        (header, self.functions)
    }
}

/// Metadata attributes preserved from source annotations.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MirAttributes {
    /// Function is marked `@inline` — hint for the inliner pass.
    pub inline: bool,
    /// Function is marked `@pure` — no side effects.
    pub pure_fn: bool,
    /// Function is marked `@test` — discoverable by the test runner.
    pub test: bool,
    /// Function is marked `@bench` — discoverable by the benchmark runner.
    pub bench: bool,
    /// Function is marked `@deprecated`.
    pub deprecated: bool,
    /// Function is declared `async fn` — eligible for state-machine
    /// lowering by `kryos_mir::async_lower`.
    pub is_async: bool,
    /// NO LONGER SET by lower.rs (superseded, LEDGER item 7 / CLAUDE.md
    /// gotcha #11): used to hold the 0-based capture index for a lambda that
    /// mutated EXACTLY ONE captured scalar whose body's return value was
    /// that same local, so the env-thunk could smuggle the new value back by
    /// writing the call's return value into the env slot. That mechanism
    /// silently lost persistence for every OTHER shape (two+ mutated
    /// scalars, a mutated scalar alongside a mutated struct, or a solitary
    /// mutated scalar whose tail expression wasn't literally that
    /// identifier). Replaced by boxing every mutated scalar capture behind
    /// an addressable heap cell and passing it BY POINTER, the same
    /// treatment `mutated_capture_ptr_slots` already gives struct captures
    /// (see the mutated-scalar-capture block in lower.rs's Lambda arm). Kept
    /// as a field (always `None` now) and the matching codegen plumbing kept
    /// as dead-but-harmless rather than ripped out, to keep this fix's blast
    /// radius small.
    pub mutated_capture_slot: Option<u32>,
    /// Set on a synthesized lambda function that mutates EXACTLY ONE of its
    /// captured (by-move) parameters AND that capture is a Struct/Enum
    /// (heap-aggregate) type. The value is the 0-based index of that
    /// capture among the lambda's captures/params (same indexing as
    /// `mutated_capture_slot`). Unlike a scalar mutated capture -- whose new
    /// value must be explicitly written BACK into the env slot after the
    /// call returns, because the env slot holds the value directly -- an
    /// aggregate capture's env slot already holds a POINTER to an
    /// independent (deep-copied at closure-construction time) heap block;
    /// mutating a field of it just needs that SAME pointer to reach the
    /// lambda body without an intervening copy. Both codegen backends use
    /// this to pass the capture to the underlying function BY POINTER
    /// (skipping the normal byval/copy-by-value convention every other
    /// aggregate parameter gets) so a field write inside the closure body
    /// lands in the persistent env block instead of a private copy that's
    /// discarded when the call returns. Holds the env-slot index of EVERY
    /// mutated Struct-typed capture (each is passed by pointer independently),
    /// so a closure mutating two or more struct captures persists all of them
    /// -- with a single slot, a second co-occurring mutated capture reverted
    /// every struct capture to the byval copy-on-entry path and silently
    /// dropped their per-call persistence on AOT. Empty for ordinary
    /// functions. Scalar mutated captures no longer use a MirAttributes slot
    /// at all -- they get the equivalent pointer-box treatment directly in
    /// lower.rs (a per-capture `MirType::Shared` param + prologue Deref +
    /// pre-Return `StoreDeref`), so this vec only ever holds Struct-typed
    /// capture indices.
    pub mutated_capture_ptr_slots: Vec<u32>,
    /// G4 round 46: capture indices of a `str` / array / map capture the
    /// closure rebinds. The env thunk passes the ADDRESS of the env slot
    /// (`&env[i + 1]`) instead of its value; the body loads it at entry and
    /// stores the current handle back before every return (the scalar
    /// `StoreDeref` write-back), so the env keeps owning whatever value the
    /// closure last bound. Passed by value, the body released the env's
    /// handle on a rebind and the next call read the freed buffer.
    pub heap_capture_addr_slots: Vec<u32>,
    /// Set (in lower.rs's Lambda arm) whenever this lambda has ANY mutated
    /// capture (scalar or struct -- same condition that populates
    /// `mutating_closures`/`mutated_capture_ptr_slots`). LEDGER item 7b: a
    /// closure VALUE shared across `spawn`-ed threads is a single retained
    /// env allocation (`kryos_arc_retain`, not a snapshot -- see docs/09-
    /// concurrency.md), so two threads calling the SAME closure concurrently
    /// race on its persisted-capture load-mutate-store with no lock. Both
    /// codegen backends read this flag to (a) reserve one extra i64 "lock
    /// word" slot at the END of the closure's env allocation (offset
    /// `(1 + captures.len()) * 8`, seeded 0 -- same allocation, same ARC
    /// lifetime as the env itself, so this adds no new allocation and no new
    /// leak) and (b) wrap the ENTIRE underlying-function call inside the
    /// generated `{name}_env` thunk -- the ONE call path every invocation of
    /// a mutating closure value goes through, since `closure_locals`'s
    /// direct-call fast path is unconditionally disabled for exactly this
    /// closure set -- with `kryos_mutex_lock`/`kryos_mutex_unlock` on that
    /// word, serializing concurrent calls to the SAME closure value. A plain
    /// blocking lock (not a CAS retry) is deliberate: each caller executes
    /// the body exactly once, so no side effect in the closure body can be
    /// duplicated. False for ordinary (non-mutating) closures and all
    /// non-closure functions -- adds no overhead there.
    pub needs_capture_lock: bool,
    /// (ptr_local, value_local) pairs for mutated-SCALAR captures needing a
    /// `StoreDeref` write-back before EVERY exit from this function, not
    /// just the MIR `Terminator::Return` blocks lower.rs's epilogue loop
    /// inserts them into directly (LEDGER item 21). A `throw` mid-body never
    /// reaches one of those blocks -- Kryos exceptions are a thread-local
    /// flag, not native unwinding, so a throwing call is followed by an
    /// early-return path synthesized entirely in CODEGEN (both backends,
    /// right after the post-call `kryos_exception_check`), which the MIR
    /// lowering pass never sees and so cannot insert a `StoreDeref` into.
    /// Both codegen backends replay these exact pairs (re-emitting the same
    /// `StoreDeref` store the normal-return epilogue uses) at their own
    /// exception early-return synthesis site so a mutation made before the
    /// throw persists into the closure's box instead of silently reverting
    /// on the NEXT call. Empty for every function that isn't a closure with
    /// a mutated scalar capture.
    pub mutated_scalar_writeback_pairs: Vec<(u32, u32)>,
    /// v1.5: closure locals whose drops `keep_closures_passed_to_escaping_params`
    /// removed (passed to a parameter that escapes: a leak, never a dangling
    /// env). The ownership verifier does not track them: the leak is a known
    /// limit of the lowering (docs/mir-ownership-spec.md), not a lowering bug.
    pub kept_fn_locals: Vec<u32>,
    /// Local ids this function's OWN lowering (`ctx.borrowed_locals` in
    /// lower.rs) knows are NOT independently owned -- e.g. a `let` bound
    /// directly from an array/map index read (`let f = forms[i]`), a
    /// match-destructure of a borrowed scrutinee, or a loop variable -- and
    /// so must never be freed by this function. `emit_named_scope_drops`/
    /// `drop_loop_exit_locals` already exclude these (alongside
    /// `param_locals`) from every MIR-emitted `Instruction::Drop`. This field
    /// exists so codegen's OWN exception-triggered early-return cleanup
    /// (`emit_exception_cleanup_drops` in kryos-codegen-cranelift, LEDGER
    /// item 44's exception-path class) -- synthesized entirely in codegen,
    /// same reason `mutated_scalar_writeback_pairs` above exists -- can apply
    /// the identical exclusion instead of blanket-dropping every named
    /// non-parameter heap local. Without it, a shared/borrowed local still
    /// live at a throw point was freed a second time when its REAL owner
    /// (further up the call stack) later dropped it normally, one
    /// "kryos_free: double free ... ignored" per unwound stack frame.
    pub non_owned_locals: Vec<u32>,
    /// 1.4.1 round 63 (V63-2): the unnamed iterable holds of `for x in ..`
    /// loops (`loop_iter_drops`). They are owned and live until the loop
    /// exits, so codegen's exception early-return path releases them like a
    /// named local; every normal exit releases them with a `Drop`.
    pub exception_hold_locals: Vec<u32>,
    /// 1.4.1 round 64: per call outside a `try` that can leave an exception
    /// pending, keyed by the call's destination local: the statement
    /// temporaries owned at that call (`enclosing_stmt_temps`: unnamed, defined
    /// on every path to it, only borrowed so far). Codegen's exception early
    /// return after that call releases them; the normal path's statement-end
    /// drops do. A destination two calls share has no entry.
    pub exception_call_temps: Vec<(u32, Vec<u32>)>,
    /// Set only on a compiler-generated actor `__dispatch` loop. Its aggregate
    /// arguments arrive as the mailbox boxes `ActorSend` allocated for them
    /// (LLVM): the handler copies each by `byval`, so the dispatch call
    /// releases the box afterwards (1.4.1 round 11, finding 5).
    pub actor_dispatch: bool,
    /// Set on an actor message handler (`Actor__handler`): every heap
    /// argument is the message's own (its snapshot copy, or a reference
    /// `ActorSend` codegen took), so the handler releases it on return.
    pub actor_handler: bool,
    /// (callee, argument index) pairs of calls in this function whose callee
    /// only reads scalar / `str` fields of that `@copy` struct parameter
    /// (set by `copy_own::drop_overwritten_copies`): passing an owned `@copy`
    /// local there is a borrow, so the caller still frees it (1.4.1 leak
    /// copy_struct_call).
    pub copy_borrow_calls: Vec<(String, usize)>,
    /// The `@copy` struct locals whose `Drop` frees their value, computed once
    /// on the final MIR by `ownership::record_facts`. `None` (MIR that did not
    /// come through the driver) means the backend derives it itself.
    pub owned_copy_locals: Option<std::collections::HashSet<u32>>,
}

/// A single MIR function.
#[derive(Debug, Clone, PartialEq)]
pub struct MirFunction {
    pub name: String,
    pub params: Vec<MirParam>,
    pub ret_ty: MirType,
    pub blocks: Vec<BasicBlock>,
    pub locals: Vec<MirLocal>,
    /// Source-level attributes preserved for optimization and tooling passes.
    pub attributes: MirAttributes,
    /// Source file path (populated by the driver after lowering). Used for
    /// runtime trace frames and panic messages.
    pub source_file: Option<String>,
    /// 1-based line number where this function was declared (0 if unknown).
    pub source_line: u32,
}

/// A formal parameter - refers to a local slot.
#[derive(Debug, Clone, PartialEq)]
pub struct MirParam {
    pub local: LocalId,
    pub ty: MirType,
}

/// A local variable (includes parameters, temporaries, user bindings).
#[derive(Debug, Clone, PartialEq)]
pub struct MirLocal {
    pub id: LocalId,
    pub name: Option<String>,
    pub ty: MirType,
    pub mutable: bool,
}

// ---------------------------------------------------------------------------
// Basic Block
// ---------------------------------------------------------------------------

/// A basic block: straight-line instructions followed by exactly one terminator.
#[derive(Debug, Clone, PartialEq)]
pub struct BasicBlock {
    pub id: BlockId,
    pub instructions: Vec<Instruction>,
    pub terminator: Terminator,
}

// ---------------------------------------------------------------------------
// Instructions
// ---------------------------------------------------------------------------

/// A single MIR instruction (non-branching).
#[derive(Debug, Clone, PartialEq)]
pub enum Instruction {
    /// Assign an r-value to a local.
    Assign { dest: LocalId, value: RValue },

    /// Increment ARC reference count.
    ArcRetain { ptr: LocalId },

    /// Decrement ARC reference count (may deallocate).
    ArcRelease { ptr: LocalId },

    /// Drop a local (scope-exit cleanup).
    Drop { local: LocalId },

    /// Guarded drop of an OLD Struct/Enum handle, freed only if it differs
    /// (raw pointer identity) from `new`. Emitted when a container slot or
    /// struct field holding a Struct/Enum value is overwritten (`arr[i] =
    /// v`, `m[k] = v`, `s.field = v`) -- LEDGER item 49. Unlike `Drop`,
    /// which derives the value's type from the local's OWN declared
    /// MirType, `old`'s declared type here is always plain `I64` (the raw
    /// handle read back via `kryos_array_get`/`kryos_map_get`/
    /// `RValue::Field`) so it survives becoming a cross-block value without
    /// hitting the aggregate-vs-pointer LLVM representation split that a
    /// bare `MirType::Enum`/`MirType::Struct` local has -- `ty` carries the
    /// LOGICAL type explicitly instead. `new` is the value now occupying
    /// the slot; comparison is a raw pointer/i64 inequality, matching
    /// `kryos_array_release_if_ne` and friends for Str/Array/Map. Only
    /// `MirType::Struct`/`MirType::Enum` values of `ty` do anything; other
    /// types are a no-op (defensive, not expected to be emitted).
    DropIfNe {
        old: LocalId,
        new: Operand,
        ty: MirType,
        // v1.5: no store flag either. A container store takes its owner in
        // MIR (STRUCT_SHARE_FN for an owned value), never from a backend
        // retain inside kryos_array_set / kryos_map_insert, so the replaced
        // value has exactly one owner to drop on every backend.
        // v1.5: no container flag. A Struct/Enum/Tuple array element and map
        // value are one box on every backend (`kryos_calloc` + owner word),
        // so the drop does not depend on which container held it.
    },

    /// Store a value into a struct field.
    StoreField {
        object: Operand,
        field: String,
        value: Operand,
    },

    /// Store through a pointer/reference.
    StoreDeref { ptr: Operand, value: Operand },

    /// No-op placeholder.
    Nop,

    /// Source-line marker for the source-level debugger. Emitted only when
    /// debug-line instrumentation is active (the `kryos dap` path); normal
    /// builds never produce this. The Cranelift backend lowers it to a call to
    /// the `kryos_dbg_line(line)` runtime hook; all other consumers treat it as
    /// a no-op. `line` is a 1-based source line number.
    DebugLine(u32),

    /// Spawn a function on a new OS thread.
    ///
    /// `func` is the name of the function to call (may be a generated
    /// `__spawn_N` wrapper for block-style spawns).
    /// `args` are the operands to pass as i64 arguments.
    Spawn { func: String, args: Vec<Operand> },

    /// Send a value on a channel.
    Send { channel: LocalId, value: LocalId },

    /// Receive a value from a channel.
    Receive { dest: LocalId, channel: LocalId },

    /// Spawn an actor: dest = kryos_actor_spawn_i64(dispatch_fn_ptr, state).
    /// `dispatch_fn` is the name of the generated dispatch function.
    ActorSpawn {
        dest: LocalId,
        dispatch_fn: String,
        state: Operand,
    },

    /// Send a tagged message to an actor.
    /// Generates: lock(actor) → send(actor, tag) → send(actor, arg[0]) → ... → unlock(actor).
    ActorSend {
        actor: LocalId,
        handler_tag: u32,
        args: Vec<Operand>,
    },

    /// Load a field from actor state: dest = *(state_ptr + field_offset * 8).
    ActorStateLoad {
        dest: LocalId,
        state_ptr: LocalId,
        field_offset: u32,
    },

    /// Store a value to an actor state field: *(state_ptr + field_offset * 8) = value.
    ActorStateStore {
        state_ptr: LocalId,
        field_offset: u32,
        value: Operand,
    },
}

/// Right-hand side of an assignment.
#[derive(Debug, Clone, PartialEq)]
pub enum RValue {
    /// Copy/move a single operand.
    Use(Operand),

    /// Binary arithmetic / comparison / logical.
    BinOp {
        op: MirBinOp,
        left: Operand,
        right: Operand,
    },

    /// Unary operation.
    UnOp {
        op: MirUnOp,
        operand: Operand,
    },

    /// Direct function call (callee known at compile time).
    Call {
        func: String,
        args: Vec<Operand>,
    },

    /// Indirect function call (callee is a runtime value - function pointer).
    CallIndirect {
        callee: Operand,
        args: Vec<Operand>,
    },

    // ---- Constants ----
    ConstInt(i64),
    ConstFloat(f64),
    ConstBool(bool),
    ConstString(String),
    ConstNone,

    // ---- Aggregates ----
    Array(Vec<Operand>),
    Tuple(Vec<Operand>),
    Struct {
        name: String,
        fields: Vec<(String, Operand)>,
    },

    // ---- Access ----
    Field {
        object: Operand,
        field: String,
    },
    Index {
        object: Operand,
        index: Operand,
    },

    /// Allocate an ARC-wrapped value.
    ArcAlloc {
        inner: Operand,
    },

    /// Type cast.
    Cast {
        operand: Operand,
        ty: MirType,
    },

    // ---- Enums ----
    /// Construct an enum value with a tag and payload fields.
    EnumVariant {
        enum_name: String,
        variant_idx: u32,
        fields: Vec<Operand>,
    },

    /// Extract the tag (variant index) from an enum value.
    EnumTag {
        operand: Operand,
    },

    /// Extract a payload field from an enum value.
    EnumPayload {
        operand: Operand,
        enum_name: String,
        variant_idx: u32,
        field_idx: u32,
    },

    // ---- Closures ----
    /// A closure: function pointer + captured environment variables.
    Closure {
        func_name: String,
        captures: Vec<Operand>,
    },

    /// Map literal: ordered list of key-value pairs.
    Map(Vec<(Operand, Operand)>),

    /// String concatenation (from interpolated strings).
    StringConcat(Vec<Operand>),

    /// Range expression: start..end or start..=end.
    Range {
        start: Option<Operand>,
        end: Option<Operand>,
        inclusive: bool,
    },

    /// Take the address of a local (borrow: &x or &mut x).
    AddrOf {
        local: LocalId,
        mutable: bool,
    },

    /// Load from a reference/pointer (dereference: *x).
    Deref {
        operand: Operand,
    },

    /// Comptime-evaluated expression (result is constant after eval).
    Comptime(Box<RValue>),

    /// Create a trait object (fat pointer): packs data + vtable pointer.
    /// `concrete_type` is the struct name, `trait_name` identifies which vtable.
    ///
    /// The fat box is an ARC object laid out `[data, drop_fn, method_0, ..]`
    /// (`VtableCall` reads slot `2 + method_index`). `owns_data` is true when
    /// the trait object takes its OWN owner of the struct (a box retain on
    /// Cranelift, a retain of every heap leaf of a heap copy on LLVM): its
    /// drop slot then names the struct's `__kryos_drop_<T>` helper, which the
    /// fat box's ARC drop hook (`kryos_dyn_drop`) runs when the last
    /// reference to the fat box goes. False (an `@copy` struct, or one that is
    /// not shareable) keeps the older leak-the-data behavior: the source value
    /// is not borrowed, so MIR never drops it either.
    MakeTraitObject {
        value: Operand,
        concrete_type: String,
        trait_name: String,
        owns_data: bool,
    },

    /// Call a method through a vtable (dynamic dispatch).
    /// `object` is the fat pointer (dyn Trait), `method_index` is the slot in the vtable.
    VtableCall {
        object: Operand,
        method_index: u32,
        args: Vec<Operand>,
        return_ty: MirType,
    },
}

/// An operand - either a local reference or an inline constant.
#[derive(Debug, Clone, PartialEq)]
pub enum Operand {
    Local(LocalId),
    Constant(Constant),
}

/// Inline constant values.
#[derive(Debug, Clone, PartialEq)]
pub enum Constant {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
    None,
}

// ---------------------------------------------------------------------------
// Binary / Unary operators
// ---------------------------------------------------------------------------

/// MIR binary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirBinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Eq,
    Neq,
    Lt,
    Gt,
    LtEq,
    GtEq,
    And,
    Or,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
}

/// MIR unary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirUnOp {
    Neg,
    Not,
    BitNot,
}

// ---------------------------------------------------------------------------
// Terminators
// ---------------------------------------------------------------------------

/// Block terminator - always the last "instruction" of a basic block.
#[derive(Debug, Clone, PartialEq)]
pub enum Terminator {
    /// Return from the function.
    Return(Option<Operand>),

    /// Unconditional jump.
    Goto(BlockId),

    /// Conditional branch (if/else).
    Branch {
        cond: Operand,
        then_block: BlockId,
        else_block: BlockId,
    },

    /// Multi-way branch (match/switch).
    Switch {
        value: Operand,
        targets: Vec<(i64, BlockId)>,
        default: BlockId,
    },

    /// This block should never be reached.
    Unreachable,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

impl MirFunction {
    /// Returns the entry block (always block 0).
    pub fn entry_block(&self) -> &BasicBlock {
        &self.blocks[0]
    }

    /// Returns the number of basic blocks.
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Finds a block by its `BlockId`.
    pub fn block(&self, id: BlockId) -> &BasicBlock {
        &self.blocks[id.0 as usize]
    }
}

impl BasicBlock {
    /// Returns true if this block's terminator is `Unreachable`.
    pub fn is_unreachable(&self) -> bool {
        matches!(self.terminator, Terminator::Unreachable)
    }

    /// Returns the successor block IDs for this block.
    pub fn successors(&self) -> Vec<BlockId> {
        match &self.terminator {
            Terminator::Return(_) | Terminator::Unreachable => vec![],
            Terminator::Goto(target) => vec![*target],
            Terminator::Branch {
                then_block,
                else_block,
                ..
            } => vec![*then_block, *else_block],
            Terminator::Switch {
                targets, default, ..
            } => {
                let mut succs: Vec<BlockId> = targets.iter().map(|(_, b)| *b).collect();
                succs.push(*default);
                succs
            }
        }
    }
}

#[cfg(test)]
mod reserved_symbol_tests {
    #[test]
    fn struct_share_is_a_compiler_only_symbol() {
        assert!(kryos_types::check::COMPILER_ONLY_SYMBOLS.contains(&super::STRUCT_SHARE_FN));
    }
}

#[cfg(test)]
mod owned_registry_tests {
    use super::*;

    /// A compile on another thread (a lowering-cache replay restoring its own
    /// snapshot) must not change what this thread's compile sees.
    #[test]
    fn owned_registries_are_per_thread() {
        register_owned_structs(&["RegQ".to_string()], &[]);
        register_owned_enums(&["RegE".to_string()], &[]);
        std::thread::spawn(|| {
            let empty = std::collections::HashSet::new();
            set_owned_registries((Some(empty.clone()), Some(empty)));
            register_owned_structs(&[], &["RegQ".to_string()]);
        })
        .join()
        .unwrap();
        assert!(owned_struct_registered("RegQ"));
        assert!(owned_enum_registered("RegE"));
    }
}
