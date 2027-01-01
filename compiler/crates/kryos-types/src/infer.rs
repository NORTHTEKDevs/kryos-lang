//! Type inference engine - Hindley-Milner style unification.
//!
//! Manages type variables, substitution maps, and the core unification
//! algorithm. Supports numeric literal defaulting (int → i32, float → f64).

use std::collections::HashMap;

use kryos_errors::{Diagnostic, Span};

use crate::ty::{CapRow, CapVarId, Type};

/// Maximum type-tree node count `InferenceEngine::resolve` will build for a
/// single call before aborting (LEDGER item 19 -- see `resolve`'s doc
/// comment for the full rationale). Set far above any legitimate concrete
/// type's structural size (a handful to a few dozen nodes for realistic
/// generic instantiations, even nested ones like `Option<Result<[Box<T>],
/// str>>`) and far below the point where building/walking the tree itself
/// becomes the bottleneck.
const MAX_RESOLVE_NODES: usize = 4096;

/// Check if `from` can be widened to `to` (safe integer promotion).
///
/// Rules: signed integers widen to larger signed integers,
/// unsigned integers widen to larger unsigned integers.
/// This allows `42` (i32) to be used where `i64` is expected.
fn is_int_widening(from: &Type, to: &Type) -> bool {
    let signed_rank = |t: &Type| -> Option<u8> {
        match t {
            Type::I8 => Some(0),
            Type::I16 => Some(1),
            Type::I32 => Some(2),
            Type::I64 | Type::ISize => Some(3),
            Type::I128 => Some(4),
            _ => None,
        }
    };
    let unsigned_rank = |t: &Type| -> Option<u8> {
        match t {
            Type::U8 => Some(0),
            Type::U16 => Some(1),
            Type::U32 | Type::USize => Some(2),
            Type::U64 => Some(3),
            Type::U128 => Some(4),
            _ => None,
        }
    };

    // Unsigned ↔ i64: i64 is the default type produced by int literals, so
    // without this arm `let x: u8 = 200` can never unify (neither rank table
    // spans the signed/unsigned divide). unify() tests both directions, so
    // this also lets unsigned values flow into i64 contexts - mirroring the
    // existing loose signed behavior (i8 ↔ i64 already unifies both ways).
    if matches!(to, Type::I64)
        && matches!(
            from,
            Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::USize
        )
    {
        return true;
    }
    // Signed → signed widening.
    if let (Some(from_r), Some(to_r)) = (signed_rank(from), signed_rank(to)) {
        return from_r < to_r;
    }
    // Unsigned → unsigned widening.
    if let (Some(from_r), Some(to_r)) = (unsigned_rank(from), unsigned_rank(to)) {
        return from_r < to_r;
    }
    false
}


/// How many added edges `CycleState` keeps before it gives up and lets the next
/// reader recompute the strongly connected components from scratch.
const CYCLE_PENDING_LIMIT: usize = 512;

/// The vars on a cycle of the capability substitution graph, see
/// `InferenceEngine::cycle_members`.
#[derive(Debug, Default)]
struct CycleState {
    /// Every var on a cycle as of the last refresh.
    members: std::collections::HashSet<CapVarId>,
    /// Edges `bind_cap_var` added since then, as (bound var, var its row names).
    pending: Vec<(CapVarId, CapVarId)>,
    /// Too many edges were added to track one by one.
    stale: bool,
}

impl CycleState {
    fn note_edges(&mut self, from: CapVarId, targets: Vec<CapVarId>) {
        if self.stale {
            return;
        }
        if self.pending.len() + targets.len() > CYCLE_PENDING_LIMIT {
            self.pending.clear();
            self.stale = true;
            return;
        }
        self.pending.extend(targets.into_iter().map(|w| (from, w)));
    }
}

/// The inference engine: tracks type variables and their resolved types.
#[derive(Debug)]
pub struct InferenceEngine {
    /// Next fresh type variable ID.
    next_var: u32,
    /// Substitution map: Var(id) → resolved Type.
    substitutions: HashMap<u32, Type>,
    /// Every `impl Trait for Type` seen by the checker, as
    /// (type_name, trait_name). Used to verify concrete → `dyn Trait`
    /// coercion: accepting a struct with NO impl of the trait type-checked
    /// clean and then segfaulted on the first vtable call (backlog #18/#34).
    trait_impls: std::collections::HashSet<(String, String)>,
    /// Trait bounds carried by call-site-instantiated generic vars
    /// (`fn f<T: Trait>(x: T)` → the fresh var for T at each call site).
    /// Enforced when the var binds to a concrete type: an unsatisfied bound
    /// used to type-check clean and die at link time (unresolved trait
    /// method symbol) or at runtime (backlog #89).
    var_bounds: HashMap<u32, Vec<String>>,
    /// Next fresh capability-row variable id. A SEPARATE numbering space
    /// from `next_var` (ordinary type vars) - a `CapVarId` is never an
    /// index into `substitutions`, only into `cap_substitutions`, so the
    /// two spaces are allowed to collide numerically without ambiguity
    /// (each is only ever looked up in its own map). Kept separate (rather
    /// than sharing `next_var`) so capability-row inference can be disabled
    /// without perturbing ordinary type-variable numbering anywhere a test
    /// or diagnostic hardcodes a `?T<n>` id.
    next_cap_var: CapVarId,
    /// Substitution map for capability-row variables: `CapVarId` → resolved
    /// `CapRow` (which may itself still contain other, still-open vars - 
    /// chased transitively by `resolve_cap_row`, mirroring `resolve`'s
    /// handling of `substitutions`). See
    /// `docs/capability-effects-spec.md` §2.3.
    cap_substitutions: HashMap<CapVarId, CapRow>,
    /// Memo for `resolve_cap_row_inner`, keyed by the var being chased.
    ///
    /// WHY THIS EXISTS (LEDGER item 39): the chase is a walk of a DAG, and
    /// the cycle guard is PATH-scoped (`seen` is un-inserted on the way back
    /// out, which it must be, or a var legitimately reachable twice by two
    /// different paths would be truncated the second time). Without a memo,
    /// a var reachable by `k` distinct paths is re-expanded `k` times and a
    /// shared sub-DAG is re-walked exponentially. On the self-host compiler
    /// this took whole-program `kryos check` from 47s to non-terminating.
    ///
    /// SOUNDNESS: an entry is only stored when resolving that var completed
    /// WITHOUT the cycle guard firing anywhere beneath it. A truncated
    /// result is context-dependent (it depends on which vars were already
    /// on the path above it), so caching one would let an unrelated later
    /// path read a row that was cut short for a reason that does not apply
    /// to it. Truncation-free results depend only on `cap_substitutions`,
    /// which is exactly what the cache is invalidated on.
    cap_resolve_cache: std::cell::RefCell<HashMap<CapVarId, CapRow>>,
    /// The vars that lie on a cycle of the substitution graph, kept up to date
    /// as binds add edges; see `CycleState` and `cycle_members`.
    cap_cycles: std::cell::RefCell<CycleState>,
    /// Capability-row variables that stand for a STORAGE LOCATION (a "slot"):
    /// a struct field, an enum payload field, a `let`-annotated binding, the
    /// element row of an array / map literal, a generic type variable's
    /// binding. LEDGER root R2.
    ///
    /// A slot's row is the UNION of every closure ever stored into it, so a
    /// store into a slot that is already bound must WIDEN it. Before R2 the
    /// first store bound the var, every later store met a resolved (closed)
    /// row, hit the closed/closed no-op in `unify`, and was dropped: a
    /// privileged closure stored second never reached the row that `deny!`
    /// judges.
    ///
    /// Only these vars are widened once bound. A function's own total-row var
    /// and its parameter / return vars are NOT slots: their binding is the
    /// declaration's fact (or is freshened per call site), and widening one
    /// from inside a body would silently change what every caller is charged.
    slot_cap_vars: std::collections::HashSet<CapVarId>,
    /// The subset of `slot_cap_vars` that is storage the WHOLE PROGRAM shares:
    /// a struct field, an enum payload field, a global binding. Everything
    /// else (a local's annotation, a literal's element row, a generalized
    /// binding) is local to the function being checked.
    ///
    /// The difference matters when a row is copied into a call site's type
    /// (`instantiate_row`). A local slot's binding can mention the callee's
    /// own row-polymorphic parameter vars, and those must be remapped to the
    /// call site's fresh copies, so a local slot is flattened there like any
    /// other var. A global slot is shared by every function in the program,
    /// so a call site that flattened it would freeze it at the first value
    /// stored into it: it stays a reference.
    global_slot_cap_vars: std::collections::HashSet<CapVarId>,
    /// The declaration body being checked right now, if any: its polymorphic
    /// cap vars (the row vars of its parameters, which every call site
    /// freshens) and the global slots its body widened. See
    /// `begin_store_effects`.
    effect_scope: Option<EffectScope>,
    /// What a declaration's body stores into GLOBAL slots through its own
    /// parameters, keyed by the declaration's own-row var:
    /// `(slot, the declaration's polymorphic vars that slot now holds)`.
    /// Replayed at every call site with that call's fresh copy of the vars.
    store_effects: HashMap<CapVarId, Vec<(CapVarId, CapRow)>>,
    /// Row vars of the SIGNATURE of a lambda whose body is being checked right
    /// now (a count, because lambdas nest). A declaration's own signature vars
    /// are `effect_scope.poly`. See `is_frozen`.
    frozen_cap_vars: HashMap<CapVarId, u32>,
    /// The row vars of a lambda's own ANNOTATED parameters. A lambda is one
    /// monomorphic value, so every call site and every higher-order use of it
    /// feeds the SAME parameter row: it is a slot that is widened from either
    /// side of a flow (`unify_rows` rule 2 widens it instead of skipping it
    /// once it is bound).
    lambda_param_cap_vars: std::collections::HashSet<CapVarId>,
    /// True while `unify` is inside the PARAMETER types of a function type (an
    /// odd number of levels deep). A parameter position is contravariant: the
    /// value the EXPECTED function receives flows into the FOUND function's
    /// parameter, the opposite way to the function value itself. `unify_rows`
    /// is told which way a flow goes by swapping its arguments.
    contravariant: bool,
    /// G4 round 22: true where lowering never boxes a struct into a `dyn`
    /// (inside a function type, an `if` / `match` join, a closure's tail, a
    /// struct pattern): a struct there is not coerced, so `dyn` and struct do
    /// not unify. Set by the checker around those `unify` calls.
    pub no_dyn_coerce: bool,
    /// Ownership round L (MS-1): how deep inside another type the current `unify` runs. The
    /// never type stands for "this expression does not produce a value", which only makes sense
    /// for a whole value: inside a function type, container or payload an expected `!` must be
    /// met by a `!` (a function that returns cannot become one declared never to return).
    pub unify_depth: u32,
    /// V59-1: every type variable `unify` met with `any` (Type::Error), which
    /// binds nothing. One still unbound at the end of the check stands for that
    /// `any` -- whatever route it came by (an argument, a callback's return, a
    /// generic struct or enum constructor). Off inside stdlib bodies.
    pub any_met: Vec<u32>,
    pub any_met_off: bool,
    /// The payload vars a bare `Option` / `Result` met (see `note_erased`).
    pub erased_met: Vec<(u32, &'static str)>,
    /// V61-2: where a bare `Option` / `Result` met a payload-bearing one whose
    /// payloads are fully concrete (`Option<i64>`): no type var is left for
    /// `erased_met`, so the meeting itself is recorded with those payloads
    /// (`[inner]` / `[ok, err]`), which the checker compares with the
    /// program's own declaration.
    pub erased_typed: Vec<(&'static str, Vec<Type>, Span)>,
    /// The row vars that stand for the STORAGE of a container the declaration
    /// being checked was HANDED: the element row of an array / map / set
    /// parameter, a generic argument of a struct parameter, the target of a
    /// `&mut` parameter. They are a subset of `slot_cap_vars`.
    ///
    /// Such a row is the CALLER's storage: an index assignment, a `push` or a
    /// field store in the body writes into the caller's container. The body
    /// must not bind it (that would tell every caller its container holds
    /// exactly what the body stored, and the body's own reads of the
    /// container would be charged only that), so the store is recorded in
    /// `EffectScope::param_stores` and replayed at every call into the slot
    /// the argument came from. See `record_param_store` / `store_into_input`.
    input_storage_cap_vars: std::collections::HashSet<CapVarId>,
    /// Stores a call replayed into a container whose call-site storage var is
    /// not bound yet (the arguments are unified after the callee's reference is
    /// typed, and a function value is called later still): `copy var -> rows`.
    /// Flushed by `bind_cap_var` the moment the copy is bound to the slot the
    /// argument came from.
    deferred_input_stores: HashMap<CapVarId, Vec<CapRow>>,
    /// The input-storage vars (`input_storage_cap_vars`) that belong to a LAMBDA's
    /// annotated container parameters, and what the lambda body stored into them.
    /// A lambda is one monomorphic value, so there is no per-call copy of the var
    /// and no replay: the stores are re-applied to the slot of every argument the
    /// var is bound to (`bind_cap_var`), the moment it is bound to it.
    lambda_input_cap_vars: std::collections::HashSet<CapVarId>,
    lambda_input_stores: HashMap<CapVarId, Vec<CapRow>>,
    /// Every `deny!` block of the module with a row that can still change
    /// after the block was checked, and every flow into a SEALED row. Settled
    /// by `settle_denies`.
    deny_obligations: Vec<DenyObligation>,
    /// The row vars a written capability row (`fn() @ {fs:read}`) resolved to:
    /// the allowed bits and the row's own span. A sealed var is bound once, to
    /// its bits, and never widened: every later binding is a flow INTO the
    /// written bound, filed as an obligation (`bind_cap_var`). Spec Section 3.
    sealed_cap_vars: HashMap<CapVarId, (crate::ty::CapBits, Span)>,
    /// The span of the function-type flow being unified, for an obligation a
    /// sealed var files while it is.
    row_flow_span: Option<Span>,
    /// Every reference to a declaration that has polymorphic row vars.
    instantiations: Vec<Instantiation>,
    /// The polymorphic row vars of each declaration body that holds a `deny!`
    /// obligation or a reference, keyed by its own-row var.
    owner_poly: HashMap<CapVarId, Vec<CapVarId>>,
    /// The own-row vars of the methods of a TRAIT impl. They are reached through
    /// a generic bound or a `dyn` vtable too, and that dispatch references the
    /// trait's signature, not the impl's, so no `Instantiation` carries the
    /// caller's argument to them.
    dispatch_owners: std::collections::HashSet<CapVarId>,
    /// Bumped every time `bind_cap_var` changes the substitution: `settle_denies`
    /// runs the completion of the references to a fixed point with it.
    cap_epoch: u64,
    /// Every reference one declaration body made to another declaration, as
    /// (the owner's own-row var, the callee's own-row var), recorded whether or
    /// not the callee has polymorphic vars. See `callee_first_order`.
    ref_edges: Vec<(CapVarId, CapVarId)>,
    /// The index (in the module's declaration list) of the declaration being
    /// checked, and the declaration each own-row var belongs to.
    current_decl: Option<usize>,
    owner_decl: HashMap<CapVarId, usize>,
    /// True while `unify` is inside a CONTAINER position: an array / set / map
    /// element, a generic argument of a struct or enum, the target of a `&mut`.
    /// A function row met there is the STORAGE of that container (the element row
    /// of the array), not the authority of a closure, and a flow between two such
    /// rows is two names for one container, see `alias_src`. Parameters and the
    /// return type of a function type start a new, non-container context.
    in_container: bool,
    /// Container aliasing: `v -> sources`, the storage vars of the containers
    /// that flowed into the container whose storage var is `v` (an argument into a
    /// parameter, a local array into a struct field, a call's result into a
    /// local). The containers are one value, so a closure STORED into `v` is stored
    /// into every one of them: `store_row` carries a store along these edges. A
    /// flow of a closure value into a slot is not an edge, so a closure copied out
    /// of one array and stored into another does not tie the two.
    alias_src: HashMap<CapVarId, Vec<CapVarId>>,
    /// Every row stored into a storage var that carries (or may later carry)
    /// aliasing edges, `(var, row)`, kept so that an edge added AFTER the store
    /// (the store is replayed when the callee's reference is typed, before its
    /// arguments are unified) still carries it. `store_seen` is the same set for
    /// lookup, and what ends the walk of a cycle of aliases.
    store_log: HashMap<CapVarId, Vec<CapRow>>,
    store_seen: std::collections::HashSet<(CapVarId, CapRow)>,
    /// The call-site copies of the row vars that stand for the storage of a
    /// container in a signature (the element row of a container parameter, of a
    /// container the function returns, of a container parameter of a function
    /// it returns). Binding such a copy to the callee's row ties it to the
    /// container the callee read it from.
    storage_copy_vars: std::collections::HashSet<CapVarId>,
    /// The polymorphic row vars of every declaration whose body was checked (its
    /// signature vars, `EffectScope::poly`). A call freshens them, so they are
    /// never bound: binding one from another declaration's body would hand every
    /// caller of the declaration a row that is not its own. See `is_foreign_sig_var`.
    sig_poly_vars: std::collections::HashSet<CapVarId>,
}

/// One strongly connected component of the declaration reference graph, see
/// `InferenceEngine::callee_first_order`.
#[derive(Debug)]
pub struct CalleeGroup {
    pub members: Vec<usize>,
    pub owners: Vec<CapVarId>,
    pub cyclic: bool,
}

/// See `InferenceEngine::effect_scope`.
#[derive(Debug, Default, Clone)]
struct EffectScope {
    poly: std::collections::HashSet<CapVarId>,
    touched: Vec<CapVarId>,
    /// Stores into the storage of a container the body was handed:
    /// `(the parameter's storage var, the row stored)`.
    param_stores: Vec<(CapVarId, CapRow)>,
    /// The own-row var of the declaration whose body this is (`None` for a
    /// body that has no signature). The key `deny!` obligations and references
    /// are filed under. See `DenyObligation`.
    owner: Option<CapVarId>,
}

/// A `deny!` block whose verdict is taken when the WHOLE MODULE has been checked
/// (LEDGER root R3), not when the block is.
///
/// The block is judged on the row its body was charged. That row mentions vars
/// that have no binding yet at the moment the block is checked, and the binding
/// arrives later in the file: a callee declared below (its own row), a struct
/// field or a global that `main` fills after the method that reads it was
/// checked, a local array the loop fills after the block in the loop body.
/// Reading an unbound var as "no authority" let a privileged closure reach the
/// block (items 64, 72, 115, 116 and the deny-timing family). The raw row is
/// kept here and resolved once nothing can bind any more.
///
/// A var that is the OWN signature var of the declaration holding the block
/// (the row of a parameter the caller supplies) is never bound inside the
/// declaration: each reference to the declaration freshens a copy and binds the
/// copy to its argument. The obligation is therefore also re-instantiated at
/// every reference (`Instantiation`), and a helper that hands its own parameter
/// on makes the instantiated obligation an obligation of the helper.
#[derive(Debug, Clone)]
pub struct DenyObligation {
    /// The capability names the block denies, as written (`fs:read`).
    pub denied: Vec<String>,
    /// The row the block's body was charged: raw, so every var in it resolves
    /// through the substitution as it stands when the verdict is taken.
    pub row: CapRow,
    /// The `deny!` statement.
    pub span: Span,
    /// The own-row var of the declaration whose body holds the block.
    pub owner: Option<CapVarId>,
    /// For a copy made at a reference to the owner: that reference.
    pub via: Option<Span>,
    /// `Some(bits)` for a flow into a sealed row: the row must stay within
    /// `bits` (and `denied` is empty). `None` for a `deny!` block.
    pub allowed: Option<crate::ty::CapBits>,
}

/// One reference to a declaration (a call, a function value, a method call):
/// the callee's own-row var and this reference's freshening of the callee's
/// polymorphic row vars. See `DenyObligation`.
#[derive(Debug, Clone)]
struct Instantiation {
    /// The own-row var of the declaration whose body holds the reference.
    owner: Option<CapVarId>,
    callee: CapVarId,
    map: Vec<(CapVarId, CapVarId)>,
    span: Span,
    /// For a reference typed BEFORE the callee's body was checked: the var the
    /// reference charged its caller instead of the callee's own, still unbound,
    /// row var. `complete_references` binds it to the callee's row, instantiated.
    own_copy: Option<CapVarId>,
}

/// A capability a `deny!` block denies and the block's authority includes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DenyViolation {
    pub span: Span,
    pub denied: String,
    /// The reference through which the authority reached the block, when the
    /// verdict was taken on a copy of the obligation made at a reference.
    pub via: Option<Span>,
    /// For a flow into a sealed row: the bits the row allows (`denied` then
    /// names a capability the value needs beyond them).
    pub allowed: Option<crate::ty::CapBits>,
}

impl Default for InferenceEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl InferenceEngine {
    pub fn new() -> Self {
        Self {
            next_var: 0,
            substitutions: HashMap::new(),
            trait_impls: std::collections::HashSet::new(),
            var_bounds: HashMap::new(),
            next_cap_var: 0,
            cap_substitutions: HashMap::new(),
            cap_resolve_cache: std::cell::RefCell::new(HashMap::new()),
            cap_cycles: std::cell::RefCell::new(CycleState::default()),
            slot_cap_vars: std::collections::HashSet::new(),
            global_slot_cap_vars: std::collections::HashSet::new(),
            effect_scope: None,
            store_effects: HashMap::new(),
            frozen_cap_vars: HashMap::new(),
            lambda_param_cap_vars: std::collections::HashSet::new(),
            contravariant: false,
            no_dyn_coerce: false,
            unify_depth: 0,
            any_met: Vec::new(),
            any_met_off: false,
            erased_met: Vec::new(),
            erased_typed: Vec::new(),
            input_storage_cap_vars: std::collections::HashSet::new(),
            deferred_input_stores: HashMap::new(),
            lambda_input_cap_vars: std::collections::HashSet::new(),
            lambda_input_stores: HashMap::new(),
            deny_obligations: Vec::new(),
            sealed_cap_vars: HashMap::new(),
            row_flow_span: None,
            instantiations: Vec::new(),
            owner_poly: HashMap::new(),
            dispatch_owners: std::collections::HashSet::new(),
            ref_edges: Vec::new(),
            current_decl: None,
            owner_decl: HashMap::new(),
            cap_epoch: 0,
            in_container: false,
            alias_src: HashMap::new(),
            store_log: HashMap::new(),
            store_seen: std::collections::HashSet::new(),
            storage_copy_vars: std::collections::HashSet::new(),
            sig_poly_vars: std::collections::HashSet::new(),
        }
    }

    /// Generate a fresh, unresolved capability-row variable id.
    pub fn fresh_cap_var(&mut self) -> CapVarId {
        let id = self.next_cap_var;
        self.next_cap_var += 1;
        id
    }

    /// The row var of a written capability row: bound to `bits`, then sealed
    /// (see `sealed_cap_vars`). `span` is the row as written.
    pub fn seal_row(&mut self, bits: crate::ty::CapBits, span: Span) -> CapVarId {
        let v = self.fresh_cap_var();
        self.bind_cap_var(v, CapRow::closed(bits));
        self.sealed_cap_vars.insert(v, (bits, span));
        v
    }

    /// The bits of a written (sealed) row: `row` is exactly one sealed var.
    pub fn sealed_bits(&self, row: &CapRow) -> Option<crate::ty::CapBits> {
        match row {
            CapRow::Resolved { vars, .. } if vars.len() == 1 => {
                self.sealed_cap_vars.get(&vars[0]).map(|(bits, _)| *bits)
            }
            _ => None,
        }
    }

    /// Bind a capability-row variable to a row (used both by ordinary
    /// unification, invariant to it, and by whatever populates a function's
    /// OWN inferred row once its body has been walked).
    pub fn bind_cap_var(&mut self, id: CapVarId, row: CapRow) {
        if let Some(scope) = self.effect_scope.as_mut() {
            if self.global_slot_cap_vars.contains(&id) {
                scope.touched.push(id);
            }
        }
        // A var already bound is UNIONED with the new row rather than
        // overwritten -- mirrors CapRow::union's "more information can only
        // widen, never shrink" direction, and avoids a last-write-wins bug
        // if the same var is bound from two different call sites (e.g. a
        // recursive function whose own row-var is touched more than once
        // while its body is walked).
        //
        // A row never needs to mention the var it is bound to: `id = row | id`
        // says nothing `id >= row` does not, and keeping the self edge would
        // turn a slot that meets itself into a one-node cycle that
        // `resolve_cap_var` reports as an OPEN var. A row that was ONLY that
        // self reference adds no information at all, so it must not turn an
        // unbound var into a bound-empty one.
        let row = match row {
            CapRow::Resolved { concrete, vars } if vars.contains(&id) => {
                let vars: Vec<CapVarId> = vars.into_iter().filter(|v| *v != id).collect();
                if concrete == crate::ty::CapBits::EMPTY && vars.is_empty() {
                    return;
                }
                CapRow::Resolved { concrete, vars }
            }
            other => other,
        };
        if let Some(&(allowed, written)) = self.sealed_cap_vars.get(&id) {
            // A flow into a written row: never widen it (the value may be
            // anything WITHIN it), judge the flow once the module is checked.
            if row != CapRow::empty() {
                let owner = self.effect_scope.as_ref().and_then(|s| s.owner);
                self.deny_obligations.push(DenyObligation {
                    denied: Vec::new(),
                    row,
                    span: self.row_flow_span.unwrap_or(written),
                    owner,
                    via: None,
                    allowed: Some(allowed),
                });
            }
            return;
        }
        let (merged, new_targets) = match self.cap_substitutions.get(&id) {
            Some(existing) => {
                let merged = existing.union(&row);
                if merged == *existing {
                    // Widening by a row the var already covers changes
                    // nothing, so the memo stays valid. R2 makes this the
                    // common case: every store into a slot calls here.
                    return;
                }
                let old: std::collections::HashSet<CapVarId> =
                    existing.var_ids().iter().copied().collect();
                let fresh: Vec<CapVarId> = merged
                    .var_ids()
                    .iter()
                    .copied()
                    .filter(|v| !old.contains(v))
                    .collect();
                (merged, fresh)
            }
            None => {
                let fresh = row.var_ids().to_vec();
                (row, fresh)
            }
        };
        self.cap_substitutions.insert(id, merged);
        self.cap_epoch += 1;
        self.cap_cycles.borrow_mut().note_edges(id, new_targets);
        // The memo is a pure function of `cap_substitutions`; this is the
        // ONLY site that mutates that map, so clearing here is the whole of
        // cache invalidation. Binds are rare relative to resolutions (a bind
        // happens once per inferred row, a resolution happens at every use
        // of every fn-typed value), so the memo still pays for itself many
        // times over between binds.
        self.cap_resolve_cache.borrow_mut().clear();
        if !self.deferred_input_stores.is_empty() {
            if let Some(rows) = self.deferred_input_stores.remove(&id) {
                for row in rows {
                    self.store_into_input(id, row);
                }
            }
        }
        if !self.lambda_input_stores.is_empty() {
            if let Some(rows) = self.lambda_input_stores.get(&id).cloned() {
                for row in rows {
                    self.store_into_input(id, row);
                }
            }
        }
    }

    /// Resolve a `CapRow`, recursively chasing every var in it through
    /// `cap_substitutions` to a fixed point (bounded by the number of
    /// distinct vars seen, so a genuine cycle -- e.g. an unresolved
    /// self-recursive row-polymorphic HOF, spec §10 -- terminates instead
    /// of looping forever; the unresolved var is left in the result rather
    /// than guessed at, matching this codebase's fail-closed-by-leaving-
    /// unresolved discipline elsewhere).
    pub fn resolve_cap_row(&self, row: &CapRow) -> CapRow {
        let (concrete, vars) = match row {
            CapRow::Unknown => return CapRow::unknown(),
            CapRow::Resolved { concrete, vars } => (*concrete, vars),
        };
        if vars.is_empty() {
            return row.clone();
        }
        let mut out = CapRow::closed(concrete);
        for &v in vars {
            out = out.union(&self.resolve_cap_var(v));
        }
        out
    }

    /// Fully resolve ONE capability-row variable, as if it were the root of
    /// its own chase. Memoized; see `cap_resolve_cache`.
    ///
    /// This is a linear reachability walk, NOT the recursive expansion it
    /// replaces (LEDGER item 39). The two agree exactly, and the equivalence
    /// is worth stating because it is the whole correctness argument:
    ///
    /// - BITS. The recursive form unioned the concrete bits of every node it
    ///   expanded. A node cut short by the cycle guard had already
    ///   contributed its bits at the ancestor occurrence that cut it. So the
    ///   total is the union over every node REACHABLE from `v` - which is
    ///   what the worklist below computes directly.
    /// - OPEN VARS. The recursive form left a var open in exactly two cases:
    ///   it was unbound (nothing to chase), or it was already on the ancestor
    ///   path (the cycle guard). The second case is precisely "this var lies
    ///   on a cycle", because the recursion explored every path, so any node
    ///   on a reachable cycle was eventually re-entered as its own ancestor.
    ///   So open = (unbound reachable) ∪ (cycle-participating reachable),
    ///   which is what `cycle_members` supplies.
    /// - UNKNOWN. `CapRow::union` makes `Unknown` poison its whole row, and
    ///   `with_vars_replaced` returns `Unknown` for an `Unknown` input, so a
    ///   single reachable `Unknown` made the entire recursive result
    ///   `Unknown`. The early return below is the same rule.
    ///
    /// Sibling vars of one row never truncated each other (the guard was
    /// un-inserted on the way back out), so resolving each independently and
    /// unioning - what `resolve_cap_row` does - is also unchanged behavior.
    fn resolve_cap_var(&self, v: CapVarId) -> CapRow {
        if let Some(hit) = self.cap_resolve_cache.borrow().get(&v) {
            return hit.clone();
        }
        let mut bits = crate::ty::CapBits::EMPTY;
        let mut open: Vec<CapVarId> = Vec::new();
        let mut visited: std::collections::HashSet<CapVarId> = std::collections::HashSet::new();
        let mut stack: Vec<CapVarId> = vec![v];
        let mut unknown = false;
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            match self.cap_substitutions.get(&cur) {
                None => open.push(cur),
                Some(CapRow::Unknown) => {
                    unknown = true;
                    break;
                }
                Some(CapRow::Resolved { concrete, vars }) => {
                    bits = bits.union(*concrete);
                    for &w in vars {
                        stack.push(w);
                    }
                }
            }
        }
        let result = if unknown {
            CapRow::unknown()
        } else {
            open.extend(self.cycle_members(&visited));
            open.sort_unstable();
            open.dedup();
            CapRow::Resolved {
                concrete: bits,
                vars: open,
            }
        };
        self.cap_resolve_cache
            .borrow_mut()
            .insert(v, result.clone());
        result
    }

    /// Every capability-row var that lies on a cycle in the substitution
    /// graph (an SCC of size > 1, or a self-edge), computed from scratch. The
    /// incremental maintenance in `CycleState` falls back to this.
    ///
    /// Iterative Tarjan - the graph is built from inferred rows and can be
    /// deep, so a recursive formulation would risk the stack on exactly the
    /// large inputs this whole change exists to make tractable.
    fn cycle_nodes_full(&self) -> std::collections::HashSet<CapVarId> {
        let mut index: HashMap<CapVarId, u32> = HashMap::new();
        let mut low: HashMap<CapVarId, u32> = HashMap::new();
        let mut on_stack: std::collections::HashSet<CapVarId> = Default::default();
        let mut scc_stack: Vec<CapVarId> = Vec::new();
        let mut next_index: u32 = 0;
        let mut out: std::collections::HashSet<CapVarId> = Default::default();

        let succs = |n: CapVarId| -> &[CapVarId] {
            match self.cap_substitutions.get(&n) {
                Some(CapRow::Resolved { vars, .. }) => vars,
                _ => &[],
            }
        };

        for &root in self.cap_substitutions.keys() {
            if index.contains_key(&root) {
                continue;
            }
            index.insert(root, next_index);
            low.insert(root, next_index);
            next_index += 1;
            scc_stack.push(root);
            on_stack.insert(root);
            let mut frames: Vec<(CapVarId, usize)> = vec![(root, 0)];
            while let Some((n, ci)) = frames.pop() {
                let ns = succs(n);
                if ci < ns.len() {
                    let w = ns[ci];
                    frames.push((n, ci + 1));
                    #[allow(clippy::map_entry)] // the else branch reads `index`
                    if !index.contains_key(&w) {
                        index.insert(w, next_index);
                        low.insert(w, next_index);
                        next_index += 1;
                        scc_stack.push(w);
                        on_stack.insert(w);
                        frames.push((w, 0));
                    } else if on_stack.contains(&w) {
                        let cand = index[&w];
                        let cur = low[&n];
                        low.insert(n, cur.min(cand));
                    }
                } else {
                    if low[&n] == index[&n] {
                        let mut comp: Vec<CapVarId> = Vec::new();
                        while let Some(w) = scc_stack.pop() {
                            on_stack.remove(&w);
                            comp.push(w);
                            if w == n {
                                break;
                            }
                        }
                        if comp.len() > 1 {
                            for w in comp {
                                out.insert(w);
                            }
                        } else if succs(n).contains(&n) {
                            out.insert(n);
                        }
                    }
                    if let Some(&(parent, _)) = frames.last() {
                        let cand = low[&n];
                        let cur = low[&parent];
                        low.insert(parent, cur.min(cand));
                    }
                }
            }
        }
        out
    }

    /// The members of `visited` that lie on a cycle of the substitution graph.
    ///
    /// The set of cycle vars is maintained as binds add edges (`CycleState`).
    /// The substitution only ever gains edges, so a var that is on a cycle stays
    /// on one, and a cycle that appears must use an edge that was added since
    /// the last refresh: `refresh_cycles` finds the vars on a cycle through each
    /// such edge from that edge's target alone. Recomputing the whole graph's
    /// strongly connected components after every bind cost time proportional to
    /// the number of bound vars each time, which made a long recursion that
    /// rotates many function-typed parameters take minutes.
    fn cycle_members(&self, visited: &std::collections::HashSet<CapVarId>) -> Vec<CapVarId> {
        self.refresh_cycles();
        let st = self.cap_cycles.borrow();
        visited.iter().copied().filter(|v| st.members.contains(v)).collect()
    }

    fn refresh_cycles(&self) {
        let mut st = self.cap_cycles.borrow_mut();
        if st.pending.is_empty() && !st.stale {
            return;
        }
        if st.stale {
            st.members = self.cycle_nodes_full();
            st.pending.clear();
            st.stale = false;
            return;
        }
        let pending = std::mem::take(&mut st.pending);
        // Never more work than the from-scratch computation would do.
        let mut budget = self.cap_substitutions.len() + 64;
        for (u, w) in pending {
            let mut reach: std::collections::HashSet<CapVarId> = Default::default();
            let mut stack = vec![w];
            while let Some(x) = stack.pop() {
                if !reach.insert(x) {
                    continue;
                }
                if budget == 0 {
                    st.members = self.cycle_nodes_full();
                    return;
                }
                budget -= 1;
                if let Some(CapRow::Resolved { vars, .. }) = self.cap_substitutions.get(&x) {
                    for &y in vars {
                        if !reach.contains(&y) {
                            stack.push(y);
                        }
                    }
                }
            }
            if !reach.contains(&u) {
                continue;
            }
            // `u -> w` closes a cycle: every var reachable from `w` that reaches
            // `u` again is on one (and so is `u`).
            let mut rev: HashMap<CapVarId, Vec<CapVarId>> = HashMap::new();
            for &x in &reach {
                if let Some(CapRow::Resolved { vars, .. }) = self.cap_substitutions.get(&x) {
                    for &y in vars {
                        if reach.contains(&y) {
                            rev.entry(y).or_default().push(x);
                        }
                    }
                }
            }
            let mut back = vec![u];
            let mut on_cycle: std::collections::HashSet<CapVarId> = Default::default();
            while let Some(x) = back.pop() {
                if !on_cycle.insert(x) {
                    continue;
                }
                if let Some(srcs) = rev.get(&x) {
                    back.extend(srcs.iter().copied());
                }
            }
            st.members.extend(on_cycle);
        }
    }

    /// Remap `row` through `cap_var_map`, then freshen ONLY whatever is
    /// still an unresolved var after that.
    ///
    /// Critical ordering, worth stating precisely: this RESOLVES `row`
    /// first (chases `cap_substitutions` to current knowledge), and only
    /// then remaps any var STILL open. A capability-row var populated by
    /// `resolve_type_expr` on an unannotated fn-typed position is
    /// ambiguous at creation time between two different roles that only
    /// resolve once the declaration's OWN body has been walked:
    ///
    /// - a position whose value is a FIXED FACT the body determines on its
    ///   own (e.g. a return position built from a closure the body
    ///   constructs internally, independent of any argument) -- this
    ///   var gets bound to a CLOSED row during the declaration's own
    ///   `check_decl` pass, and every reference must see that SAME closed
    ///   value, never a fresh unbound copy (freshening it would silently
    ///   detach the reference from the binding and leave it permanently
    ///   unresolved -- the bug this ordering exists to prevent);
    /// - a position that genuinely VARIES per call site because its value
    ///   is DERIVED FROM one of the declaration's OWN fn-typed parameters
    ///   (a real HOF, spec §4) -- this var is NEVER bound to anything
    ///   closed during the declaration's own body-check (its charge stays
    ///   expressed in terms of the parameter's own row var), so resolving
    ///   it here is a no-op and freshening is correct.
    ///
    /// A GLOBAL slot var (a struct field's or enum payload's row) is the one
    /// exception to "resolve first": it is shared by every function in the
    /// program, so it is carried into the call site as a reference rather than
    /// as the closed copy of what it holds today (`resolve_cap_row_keeping_slots`).
    ///
    /// Resolving first is what tells the two apart: nothing else about a
    /// `TypeExpr::Function` occurrence at creation time distinguishes them.
    /// Known ordering residual (disclosed, not silently assumed away): this
    /// depends on the referenced declaration's OWN body having already been
    /// walked by the time this call site is checked. `check_decl` processes
    /// declarations in file order, so a genuine FORWARD reference (a
    /// function calling another one declared LATER in the same file) can
    /// still observe an unresolved var here and freshen it before the
    /// later declaration's own binding lands -- the same open-item class as
    /// spec §10's self-recursive-HOF residual, not a new soundness claim
    /// this stage makes and fails to keep.
    pub fn instantiate_row(&self, row: &CapRow, cap_var_map: &HashMap<CapVarId, CapVarId>) -> CapRow {
        // A written row is a property of the declaration, not of one call:
        // it stays the sealed var, so a flow into the instantiated slot is
        // still judged against it. Resolving it here flattened it to a closed
        // row, and a closed destination files no obligation.
        if self.sealed_bits(row).is_some() {
            return row.clone();
        }
        let resolved = self.resolve_cap_row_keeping_slots(row);
        let mut out = CapRow::closed(resolved.concrete_bits());
        for &v in resolved.var_ids() {
            let mapped = cap_var_map.get(&v).copied().unwrap_or(v);
            out = out.union(&CapRow::var(mapped));
        }
        out
    }

    /// Like `resolve_cap_row`, but a GLOBAL slot var (see
    /// `global_slot_cap_vars`) is not chased: it stays in the result as an
    /// open var so the reader keeps a reference to the storage location
    /// instead of a closed copy of what it holds today.
    ///
    /// Every row that is about to be copied into a call site's type
    /// (`instantiate_row`) goes through here. Flattening a struct field's slot
    /// at that point froze its row at the moment of the reference: a closure
    /// stored into the field afterwards never reached the call that read it.
    pub fn resolve_cap_row_keeping_slots(&self, row: &CapRow) -> CapRow {
        let (concrete, vars) = match row {
            CapRow::Unknown => return CapRow::unknown(),
            CapRow::Resolved { concrete, vars } => (*concrete, vars),
        };
        if vars.is_empty() {
            return row.clone();
        }
        let mut bits = concrete;
        let mut open: Vec<CapVarId> = Vec::new();
        let mut visited: std::collections::HashSet<CapVarId> = std::collections::HashSet::new();
        let mut stack: Vec<CapVarId> = vars.clone();
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            if self.global_slot_cap_vars.contains(&cur) {
                open.push(cur);
                continue;
            }
            match self.cap_substitutions.get(&cur) {
                None => open.push(cur),
                Some(CapRow::Unknown) => return CapRow::unknown(),
                Some(CapRow::Resolved { concrete, vars }) => {
                    bits = bits.union(*concrete);
                    for &w in vars {
                        stack.push(w);
                    }
                }
            }
        }
        for c in self.cycle_members(&visited) {
            if !self.global_slot_cap_vars.contains(&c) {
                open.push(c);
            }
        }
        open.sort_unstable();
        open.dedup();
        CapRow::Resolved {
            concrete: bits,
            vars: open,
        }
    }

    /// Start recording the store effects of ONE declaration body.
    ///
    /// A body that hands one of its parameters to a global slot
    /// (`Plugin { run: f }`, `p.run = g`, `self.items = push(self.items, ..)`)
    /// binds the slot to the declaration's OWN parameter var. No call site ever
    /// binds that var: each one freshens a copy of it, so the closure the
    /// caller passed never reached the slot, and a registration helper
    /// (`register(reg, name, handler)`) stored nothing the checker could see.
    /// `end_store_effects` keeps what the body stored; `replay_store_effects`
    /// re-applies it at each call with that call's copy of the vars.
    pub fn begin_store_effects(&mut self, poly: &[CapVarId]) {
        self.sig_poly_vars.extend(poly.iter().copied());
        self.effect_scope = Some(EffectScope {
            poly: poly.iter().copied().collect(),
            touched: Vec::new(),
            param_stores: Vec::new(),
            owner: None,
        });
    }

    /// Name the declaration whose body `begin_store_effects` just opened (its
    /// own-row var), so the `deny!` blocks and references inside it are filed
    /// under it. See `DenyObligation`.
    pub fn set_effect_owner(&mut self, own: CapVarId) {
        if let Some(scope) = self.effect_scope.as_mut() {
            scope.owner = Some(own);
            if let Some(d) = self.current_decl {
                self.owner_decl.insert(own, d);
            }
            let mut poly: Vec<CapVarId> = scope.poly.iter().copied().collect();
            poly.sort_unstable();
            self.owner_poly.insert(own, poly);
        }
    }

    /// Name the declaration (its index in the module's list) the checker is
    /// about to check, so `callee_first_order` can group own-row vars by it.
    pub fn set_current_decl(&mut self, d: Option<usize>) {
        self.current_decl = d;
    }

    /// The order in which the declarations of a module must be checked so that
    /// every reference follows the declaration it names (callee before caller),
    /// computed from the references the last textual pass recorded. `None` when
    /// no declaration references one declared at or after itself, i.e. the
    /// textual order already is that order. A reference that precedes its
    /// declaration reads the callee's row before the body is checked, and the
    /// row it reads cannot be instantiated for the caller's own parameters
    /// (LEDGER items 124 and 125): the verdict then depended on declaration order.
    ///
    /// Strongly connected components (mutual recursion, a recursion, or methods
    /// of one impl that call each other) come out as one `CalleeGroup` each,
    /// members in callee-first order and flagged cyclic. The caller re-checks a
    /// cyclic group until `convergence_stamp` stops changing (no fixed repeat
    /// count), so a forward chain of any length inside one component settles too.
    pub fn callee_first_order(&mut self, n: usize) -> Option<Vec<CalleeGroup>> {
        let edges = std::mem::take(&mut self.ref_edges);
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut forward = false;
        for (o, c) in edges {
            let (Some(&a), Some(&b)) = (self.owner_decl.get(&o), self.owner_decl.get(&c)) else {
                continue;
            };
            if a >= n || b >= n {
                continue;
            }
            if a == b {
                // Two methods of one declaration: forward when the caller's
                // own-row var is lower than the callee's (allocated in order).
                // A declaration that references ITSELF (a recursion) reads its
                // own stores before its body is finished, so it is forward too:
                // the first pass replayed nothing for it (a recursion that swaps
                // two parameters then hid the stored closure from the caller).
                if o <= c {
                    forward = true;
                    adj[a].push(b);
                }
                continue;
            }
            if b > a {
                forward = true;
            }
            adj[a].push(b);
        }
        if !forward {
            return None;
        }
        for list in adj.iter_mut() {
            list.sort_unstable();
            list.dedup();
        }
        // Tarjan, iterative, over successors in index order: components come out
        // callee first.
        let mut index = vec![usize::MAX; n];
        let mut low = vec![0usize; n];
        let mut on = vec![false; n];
        let mut stack: Vec<usize> = Vec::new();
        let mut next = 0usize;
        let mut comps: Vec<Vec<usize>> = Vec::new();
        for root in 0..n {
            if index[root] != usize::MAX {
                continue;
            }
            let mut work: Vec<(usize, usize)> = vec![(root, 0)];
            while let Some(&(v, i)) = work.last() {
                if i == 0 && index[v] == usize::MAX {
                    index[v] = next;
                    low[v] = next;
                    next += 1;
                    stack.push(v);
                    on[v] = true;
                }
                if i < adj[v].len() {
                    work.last_mut().unwrap().1 += 1;
                    let w = adj[v][i];
                    if index[w] == usize::MAX {
                        work.push((w, 0));
                    } else if on[w] {
                        low[v] = low[v].min(index[w]);
                    }
                } else {
                    work.pop();
                    if let Some(&(p, _)) = work.last() {
                        low[p] = low[p].min(low[v]);
                    }
                    if low[v] == index[v] {
                        let mut comp = Vec::new();
                        while let Some(w) = stack.pop() {
                            on[w] = false;
                            comp.push(w);
                            if w == v {
                                break;
                            }
                        }
                        comps.push(comp);
                    }
                }
            }
        }
        let mut owners_of: Vec<Vec<CapVarId>> = vec![Vec::new(); n];
        for (o, d) in &self.owner_decl {
            if *d < n {
                owners_of[*d].push(*o);
            }
        }
        let mut groups = Vec::new();
        for comp in comps {
            let cyclic = comp.len() > 1 || adj[comp[0]].contains(&comp[0]);
            let mut owners: Vec<CapVarId> = Vec::new();
            for &d in &comp {
                owners.extend(owners_of[d].iter().copied());
            }
            owners.sort_unstable();
            groups.push(CalleeGroup { members: comp, owners, cyclic });
        }
        Some(groups)
    }

    /// The next cap var id to be allocated: every var below it exists now. The
    /// extra checking pass allocates fresh copies at each reference; those are
    /// excluded from `convergence_stamp` so a re-check can reach a fixed point.
    pub fn cap_var_watermark(&self) -> CapVarId {
        self.next_cap_var
    }

    /// What a re-check of a cyclic group can still change: the resolved row of
    /// each own-row var of the group and of every row var of its signatures, what
    /// each stored, and the resolved row of every global slot, with vars
    /// allocated at or after `watermark` (copies made by the extra pass itself)
    /// left out. Equal before and after a round means the round settled nothing
    /// new. Rows only widen over a finite set of vars, so it converges.
    pub fn convergence_stamp(
        &self,
        owners: &[CapVarId],
        watermark: CapVarId,
    ) -> Vec<(CapVarId, crate::ty::CapBits, Vec<CapVarId>)> {
        let mut ids: Vec<CapVarId> = owners.to_vec();
        for o in owners {
            if let Some(poly) = self.owner_poly.get(o) {
                ids.extend(poly.iter().copied());
            }
        }
        ids.extend(self.global_slot_cap_vars.iter().copied());
        ids.sort_unstable();
        ids.dedup();
        let mut out = Vec::new();
        for id in ids {
            if let Some(b) = self.cap_substitutions.get(&id) {
                let flat = self.resolve_cap_row_keeping_slots(b);
                let mut vars: Vec<CapVarId> =
                    flat.var_ids().iter().copied().filter(|v| *v < watermark).collect();
                vars.sort_unstable();
                out.push((id, flat.concrete_bits(), vars));
            }
        }
        for o in owners {
            if let Some(list) = self.store_effects.get(o) {
                for (slot, row) in list {
                    let mut vars: Vec<CapVarId> =
                        row.var_ids().iter().copied().filter(|v| *v < watermark).collect();
                    vars.sort_unstable();
                    out.push((*slot, row.concrete_bits(), vars));
                }
            }
        }
        // C03: stores still waiting for their storage var to bind, and the
        // stores a lambda body made into its container parameters, are also
        // state a round can change. Leaving them out let a round that only
        // changed them read as settled. Adding them can only add rounds.
        for (tag, map) in [(CapVarId::MAX, &self.deferred_input_stores), (CapVarId::MAX - 1, &self.lambda_input_stores)] {
            let mut part = Vec::new();
            for (key, rows) in map {
                for row in rows {
                    let mut vars: Vec<CapVarId> =
                        row.var_ids().iter().copied().filter(|v| *v < watermark).collect();
                    vars.sort_unstable();
                    part.push((*key, row.concrete_bits(), vars));
                }
            }
            part.sort_unstable();
            out.push((tag, Default::default(), Vec::new()));
            out.extend(part);
        }
        out
    }

    /// Mark the declaration `own` as a method of a trait impl: it can be reached
    /// through the trait's signature (a generic bound, a `dyn`), where no
    /// reference to it exists to bind its parameter rows. See `dispatch_owners`.
    pub fn mark_dispatch_owner(&mut self, own: CapVarId) {
        self.dispatch_owners.insert(own);
    }

    /// Finish the scope opened by `begin_store_effects` and file what the body
    /// stored under the declaration's own-row var `own`.
    pub fn end_store_effects(&mut self, own: Option<CapVarId>) {
        let Some(scope) = self.effect_scope.take() else {
            return;
        };
        let Some(own) = own else {
            return;
        };
        if scope.poly.is_empty() || (scope.touched.is_empty() && scope.param_stores.is_empty()) {
            return;
        }
        let mut seen: std::collections::HashSet<CapVarId> = std::collections::HashSet::new();
        let mut found: Vec<(CapVarId, CapRow)> = Vec::new();
        // What the body wrote into the storage of a container it was handed.
        // The row stored may be closed bits (a privileged function the body
        // names), the body's own polymorphic vars (a parameter it stores) or a
        // global slot (a field it copies in), so all three are kept.
        for (storage, row) in &scope.param_stores {
            let flat = self.resolve_cap_row_keeping_slots(row);
            let bits = flat.concrete_bits();
            let vars: Vec<CapVarId> = flat
                .var_ids()
                .iter()
                .copied()
                .filter(|v| {
                    v != storage
                        && (scope.poly.contains(v) || self.global_slot_cap_vars.contains(v))
                })
                .collect();
            if bits == crate::ty::CapBits::EMPTY && vars.is_empty() {
                continue;
            }
            let entry = (*storage, CapRow::Resolved { concrete: bits, vars });
            if !found.contains(&entry) {
                found.push(entry);
            }
        }
        for slot in scope.touched {
            if !seen.insert(slot) {
                continue;
            }
            let Some(binding) = self.cap_substitutions.get(&slot).cloned() else {
                continue;
            };
            // Chase through the body's local slots, stop at global ones: the
            // polymorphic var may be reached through a local the body used.
            let flat = self.resolve_cap_row_keeping_slots(&binding);
            let vars: Vec<CapVarId> = flat
                .var_ids()
                .iter()
                .copied()
                .filter(|v| scope.poly.contains(v))
                .collect();
            if !vars.is_empty() {
                found.push((
                    slot,
                    CapRow::Resolved {
                        concrete: crate::ty::CapBits::EMPTY,
                        vars,
                    },
                ));
            }
        }
        if found.is_empty() {
            return;
        }
        let entry = self.store_effects.entry(own).or_default();
        for e in found {
            if !entry.contains(&e) {
                entry.push(e);
            }
        }
    }

    /// Re-apply the stores a declaration's body made into global slots at one
    /// reference to it. `cap_var_map` is that reference's freshening of the
    /// declaration's polymorphic vars, so the slot ends up holding the row of
    /// the closure THIS call passed.
    pub fn replay_store_effects(
        &mut self,
        own: CapVarId,
        cap_var_map: &HashMap<CapVarId, CapVarId>,
    ) {
        let Some(effects) = self.store_effects.get(&own).cloned() else {
            return;
        };
        for (slot, row) in effects {
            let inst = self.instantiate_row(&row, cap_var_map);
            if self.input_storage_cap_vars.contains(&slot) {
                // The body stored into a container it was handed: widen the
                // slot THIS call's argument came from (`store_into_input`).
                if let Some(&target) = cap_var_map.get(&slot) {
                    if self.cap_substitutions.contains_key(&target) {
                        self.store_into_input(target, inst);
                    } else {
                        self.deferred_input_stores.entry(target).or_default().push(inst);
                    }
                }
            } else {
                // The body bound the slot to rows of its own container parameters
                // (a struct field filled from a parameter): that is the callers'
                // container flowing into the slot, so the slot is one name for this
                // reference's copy of it (`add_alias`), whatever is stored through
                // the slot later reaches that container. What else the row holds is
                // a closure stored into the slot.
                let mut stored = CapRow::closed(inst.concrete_bits());
                let mut flowed: Vec<CapVarId> = Vec::new();
                for &w in inst.var_ids() {
                    if self.storage_copy_vars.contains(&w) {
                        flowed.push(w);
                    } else {
                        stored = stored.union(&CapRow::var(w));
                    }
                }
                if flowed.is_empty() {
                    self.store_row(slot, &inst);
                } else {
                    for w in flowed {
                        self.bind_cap_var(slot, CapRow::var(w));
                        self.add_alias(slot, w);
                    }
                    if !(stored.is_closed() && stored.concrete_bits().is_empty()) {
                        self.store_row(slot, &stored);
                    }
                }
            }
        }
    }

    /// A reference to a declaration (a call, a function value, a method call):
    /// replay the stores its body made into global slots and into the containers
    /// it was handed, remember the reference for the `deny!` verdict
    /// (`DenyObligation`), and return `(the declaration's row as far as it is
    /// known, the row this reference charges its caller)`.
    ///
    /// `own` is the declaration's own-row var and `cap_var_map` this reference's
    /// freshening of its polymorphic row vars. A reference that precedes the
    /// declaration (a call in `main` to a helper declared below it) finds `own`
    /// unbound, and the bare var it would charge is not one any reference
    /// instantiates, so the callee's parameter rows never reached the caller. Such
    /// a reference charges a var of its own instead, bound to the callee's row
    /// once the body is checked and instantiated for this reference
    /// (`complete_references`); until then it resolves to the callee's row as it
    /// always did.
    pub fn reference_row(
        &mut self,
        own: CapVarId,
        cap_var_map: &HashMap<CapVarId, CapVarId>,
        span: Span,
    ) -> (CapRow, CapRow) {
        self.replay_store_effects(own, cap_var_map);
        if let Some(o) = self.effect_scope.as_ref().and_then(|s| s.owner) {
            self.ref_edges.push((o, own));
        }
        let own_row = self.resolve_own_cap_row(own);
        let mut ref_caps = self.instantiate_row(&own_row, cap_var_map);
        let owner = self.effect_scope.as_ref().and_then(|s| s.owner);
        let mut own_copy = None;
        // A reference inside the declaration's own body (a recursion) keeps the
        // bare var: `own := row | copy` and `copy := own` would be a cycle, and a
        // recursion hands its own parameter on, which needs no instantiation.
        if !cap_var_map.is_empty() && !self.cap_substitutions.contains_key(&own) && owner != Some(own) {
            let copy = self.fresh_cap_var();
            self.bind_cap_var(copy, CapRow::var(own));
            ref_caps = CapRow::var(copy);
            own_copy = Some(copy);
        }
        if !cap_var_map.is_empty() {
            let mut map: Vec<(CapVarId, CapVarId)> =
                cap_var_map.iter().map(|(k, v)| (*k, *v)).collect();
            map.sort_unstable();
            self.instantiations.push(Instantiation {
                owner,
                callee: own,
                map,
                span,
                own_copy,
            });
        }
        (own_row, ref_caps)
    }

    /// A call through a trait's signature (a generic bound, a `dyn`, `self` inside
    /// a default body) reaches ONE of the methods named `imp` and names none of
    /// them. Reference `imp` for this call as every other call does, with the cap
    /// vars of its parameter and return types paired position by position with the
    /// call's instantiated trait signature (`call_params` has `self` at index 0
    /// when the trait method takes one): the method's stores are replayed with
    /// the call's arguments, its `deny!` obligations are judged on them, and what
    /// it returns carries the rows of what it returns. Returns the row this
    /// reference charges the caller.
    ///
    /// A poly var of the method no position pairs (the shapes differ) is bound to
    /// `Unknown`: a copy nobody binds would read as "no authority".
    pub fn reference_candidate(
        &mut self,
        imp: &crate::env::FunctionSig,
        call_params: &[Type],
        call_ret: &Type,
        span: Span,
    ) -> CapRow {
        let mut map: HashMap<CapVarId, CapVarId> = HashMap::new();
        let skip = usize::from(imp.params.first().map(|(n, _)| n.as_str()) == Some("self"));
        for (i, (_, it)) in imp.params.iter().enumerate().skip(skip) {
            if let Some(ct) = call_params.get(i) {
                let it = self.resolve(it);
                let ct = self.resolve(ct);
                Self::pair_cap_vars(&it, &ct, &mut map);
            }
        }
        let it = self.resolve(&imp.ret);
        let ct = self.resolve(call_ret);
        Self::pair_cap_vars(&it, &ct, &mut map);
        let mut unpaired: Vec<CapVarId> = imp.generic_cap_var_ids.clone();
        unpaired.sort_unstable();
        for v in unpaired {
            if let std::collections::hash_map::Entry::Vacant(e) = map.entry(v) {
                let u = self.fresh_cap_var();
                self.bind_cap_var(u, CapRow::unknown());
                e.insert(u);
            }
        }
        let (_own_row, ref_caps) = self.reference_row(imp.own_cap_var, &map, span);
        // Bind the copy of each var of the method that is already bound NOW (the
        // method's body was checked first), as `complete_references` does at the end
        // for a method checked later. A row read out of this call's result and
        // instantiated by an outer reference (a helper that returns what the method
        // returns) is expressed in the helper's own vars only if the copy is bound
        // before that reference instantiates it.
        let mut pairs: Vec<(CapVarId, CapVarId)> = map.iter().map(|(k, v)| (*k, *v)).collect();
        pairs.sort_unstable();
        for (var, copy) in pairs {
            if self.cap_substitutions.contains_key(&var) {
                let row = self.instantiate_row(&CapRow::var(var), &map);
                self.alias_storage_copy(copy, &row);
                self.bind_cap_var(copy, row);
            }
        }
        ref_caps
    }

    /// Pair the cap vars of two types of the same shape, position by position
    /// (`imp` is the method's, `call` the call's instantiated trait signature).
    fn pair_cap_vars(imp: &Type, call: &Type, map: &mut HashMap<CapVarId, CapVarId>) {
        match (imp, call) {
            (
                Type::Function { params: p1, ret: r1, caps: a },
                Type::Function { params: p2, ret: r2, caps: b },
            ) => {
                if let Some(&bv) = b.var_ids().first() {
                    for &av in a.var_ids() {
                        map.entry(av).or_insert(bv);
                    }
                }
                for (x, y) in p1.iter().zip(p2.iter()) {
                    Self::pair_cap_vars(x, y, map);
                }
                Self::pair_cap_vars(r1, r2, map);
            }
            (Type::Array { element: a, .. }, Type::Array { element: b, .. })
            | (Type::Set { element: a }, Type::Set { element: b }) => Self::pair_cap_vars(a, b, map),
            (Type::Map { key: k1, value: v1 }, Type::Map { key: k2, value: v2 }) => {
                Self::pair_cap_vars(k1, k2, map);
                Self::pair_cap_vars(v1, v2, map);
            }
            (Type::Struct { generics: a, .. }, Type::Struct { generics: b, .. })
            | (Type::Enum { generics: a, .. }, Type::Enum { generics: b, .. }) => {
                for (x, y) in a.iter().zip(b.iter()) {
                    Self::pair_cap_vars(x, y, map);
                }
            }
            (Type::Tuple { elements: a }, Type::Tuple { elements: b }) => {
                for (x, y) in a.iter().zip(b.iter()) {
                    Self::pair_cap_vars(x, y, map);
                }
            }
            (Type::Result { ok: o1, err: e1 }, Type::Result { ok: o2, err: e2 }) => {
                Self::pair_cap_vars(o1, o2, map);
                Self::pair_cap_vars(e1, e2, map);
            }
            (Type::Option { inner: a }, Type::Option { inner: b })
            | (Type::Shared { inner: a }, Type::Shared { inner: b })
            | (Type::Weak { inner: a }, Type::Weak { inner: b })
            | (Type::Reference { inner: a, .. }, Type::Reference { inner: b, .. })
            | (Type::Pointer { inner: a, .. }, Type::Pointer { inner: b, .. }) => {
                Self::pair_cap_vars(a, b, map)
            }
            _ => {}
        }
    }

    /// File a `deny!` block whose row can still change after the block was
    /// checked. `row` is the block body's RAW row. See `DenyObligation`.
    pub fn record_deny_obligation(&mut self, denied: &[String], row: &CapRow, span: Span) {
        if row.is_closed() {
            // Nothing in it can bind later: the immediate verdict was final.
            return;
        }
        let owner = self.effect_scope.as_ref().and_then(|s| s.owner);
        self.deny_obligations.push(DenyObligation {
            denied: denied.to_vec(),
            row: row.clone(),
            span,
            owner,
            via: None,
            allowed: None,
        });
    }

    /// How many obligations and references are filed right now, to discard
    /// what a pass whose diagnostics are thrown away (the actor pre-pass)
    /// recorded.
    pub fn deny_marks(&self) -> (usize, usize) {
        (self.deny_obligations.len(), self.instantiations.len())
    }

    pub fn truncate_denies(&mut self, marks: (usize, usize)) {
        self.deny_obligations.truncate(marks.0);
        self.instantiations.truncate(marks.1);
    }

    /// Finish the references that were typed before the declaration they
    /// reference (a call in `main` to a helper declared below it). Such a
    /// reference found nothing to replay and read the declaration's rows while
    /// they were still unbound, so the stores the helper makes and the rows it
    /// returns never reached the caller's copy of its vars. Now that every body is
    /// checked, replay the stores and bind the copy of each var the declaration
    /// bound. Both are idempotent for a reference that followed the declaration
    /// (a row only ever widens), and a binding can enable another reference's, so
    /// the pass runs to a fixed point. It runs only when the module has a `deny!`
    /// block: nothing else reads the result.
    /// Bind every reference's row copy, as `settle_denies` does, for a module
    /// with no `deny!` block (which skipped it): the rows a report prints are
    /// then the ones a verdict would read.
    pub fn complete_rows_for_report(&mut self) {
        let refs = std::mem::take(&mut self.instantiations);
        self.complete_references(&refs);
    }

    fn complete_references(&mut self, refs: &[Instantiation]) {
        // To a fixed point, not a fixed number of rounds: a chain of references
        // longer than the round count used to leave the far end unbound, and an
        // unbound row is read as "no authority". Every round that goes on has
        // widened some binding, bindings only widen over the finite set of vars
        // that exist (nothing in here mints one), so the loop ends by itself.
        loop {
            let before = self.cap_epoch;
            for r in refs {
                let map: HashMap<CapVarId, CapVarId> = r.map.iter().copied().collect();
                self.replay_store_effects(r.callee, &map);
                for &(var, copy) in &r.map {
                    if self.cap_substitutions.contains_key(&var) {
                        let row = self.instantiate_row(&CapRow::var(var), &map);
                        self.alias_storage_copy(copy, &row);
                        self.bind_cap_var(copy, row);
                    }
                }
                if let Some(copy) = r.own_copy {
                    if self.cap_substitutions.contains_key(&r.callee) {
                        let row = self.instantiate_row(&CapRow::var(r.callee), &map);
                        self.bind_cap_var(copy, row);
                    }
                }
            }
            if self.cap_epoch == before {
                break;
            }
        }
    }

    /// Take the verdict of every `deny!` block of the module, now that the whole
    /// module has been checked and nothing can bind any more. LEDGER root R3.
    ///
    /// Each obligation is resolved to the bits it holds today and judged. An
    /// obligation that still depends on an unbound var is also re-instantiated at
    /// every reference to the declaration that holds it (the vars left are, by
    /// construction, that declaration's own polymorphic parameter rows, which
    /// only a reference binds), and the copy is judged and, when it too still
    /// depends on unbound vars, passed on to the declaration holding the
    /// reference. A (span, owner, row) triple is processed once, so a recursion
    /// that hands its own parameter on converges.
    pub fn settle_denies(&mut self) -> Vec<DenyViolation> {
        let mut out: Vec<DenyViolation> = Vec::new();
        let base = std::mem::take(&mut self.deny_obligations);
        let refs_all = std::mem::take(&mut self.instantiations);
        if base.is_empty() {
            // Kept for `complete_rows_for_report`; nothing else reads them.
            self.instantiations = refs_all;
            return out;
        }
        self.complete_references(&refs_all);
        let mut refs: HashMap<CapVarId, Vec<usize>> = HashMap::new();
        for (i, r) in refs_all.iter().enumerate() {
            refs.entry(r.callee).or_default().push(i);
        }
        let mut seen: std::collections::HashSet<(Span, Option<CapVarId>, CapRow)> =
            std::collections::HashSet::new();
        let mut reported: std::collections::HashSet<(Span, String)> =
            std::collections::HashSet::new();
        let mut work: Vec<DenyObligation> = base;
        while let Some(ob) = work.pop() {
            let resolved = self.resolve_cap_row(&ob.row);
            if !seen.insert((ob.span, ob.owner, resolved.clone())) {
                continue;
            }
            let mut bits = resolved.concrete_bits();
            // A method of a trait impl is reached through the trait's signature
            // too, and nothing binds its parameter rows there: a block that
            // still depends on one of them is judged on whatever a caller might
            // pass, which is `all`.
            if let Some(owner) = ob.owner {
                if self.dispatch_owners.contains(&owner)
                    && (ob.via.is_none() || !refs.contains_key(&owner))
                {
                    if let Some(poly) = self.owner_poly.get(&owner) {
                        let open_param = resolved.var_ids().iter().any(|v| {
                            !self.cap_substitutions.contains_key(v) && poly.contains(v)
                        });
                        if open_param {
                            bits = crate::ty::CapBits::ALL;
                        }
                    }
                }
            }
            let names = match ob.allowed {
                Some(allowed) => crate::ty::caps_not_allowed(allowed, bits),
                None => crate::ty::denied_caps_used(&ob.denied, bits),
            };
            for name in names {
                if reported.insert((ob.span, name.clone())) {
                    out.push(DenyViolation {
                        span: ob.span,
                        denied: name,
                        via: ob.via,
                        allowed: ob.allowed,
                    });
                }
            }
            let Some(owner) = ob.owner else {
                continue;
            };
            let unbound = resolved
                .var_ids()
                .iter()
                .any(|v| !self.cap_substitutions.contains_key(v));
            if !unbound {
                continue;
            }
            let Some(idxs) = refs.get(&owner) else {
                continue;
            };
            for &i in idxs {
                let r = &refs_all[i];
                let map: HashMap<CapVarId, CapVarId> = r.map.iter().copied().collect();
                let row = self.instantiate_row(&ob.row, &map);
                work.push(DenyObligation {
                    denied: ob.denied.clone(),
                    row,
                    span: ob.span,
                    owner: r.owner,
                    via: Some(r.span),
                    allowed: ob.allowed,
                });
            }
        }
        // Source order, whatever order the worklist happened to reach them in.
        out.sort_by(|a, b| {
            (a.span.file_id, a.span.start, &a.denied).cmp(&(b.span.file_id, b.span.start, &b.denied))
        });
        out
    }

    /// Remember that the body being checked wrote `row` into the storage var
    /// `storage` of a container it was handed.
    fn record_param_store(&mut self, storage: CapVarId, row: CapRow) {
        if let Some(scope) = self.effect_scope.as_mut() {
            let entry = (storage, row);
            if !scope.param_stores.contains(&entry) {
                scope.param_stores.push(entry);
            }
        }
    }

    /// Remember that a lambda body wrote `row` into the storage var `storage` of
    /// one of its annotated container parameters, and write it into whatever
    /// slot that var is already bound to (see `lambda_input_stores`).
    fn record_lambda_store(&mut self, storage: CapVarId, row: CapRow) {
        let rows = self.lambda_input_stores.entry(storage).or_default();
        if !rows.contains(&row) {
            rows.push(row.clone());
        }
        self.store_into_input(storage, row);
    }

    /// Like `mark_input_storage`, for the annotated container parameters of a
    /// lambda (one monomorphic value: see `lambda_input_cap_vars`).
    pub fn mark_lambda_input_storage(&mut self, param_ty: &Type) {
        let mut vars: Vec<CapVarId> = Vec::new();
        Self::storage_rows_in(param_ty, false, &mut vars);
        for v in vars {
            self.slot_cap_vars.insert(v);
            self.input_storage_cap_vars.insert(v);
            self.lambda_input_cap_vars.insert(v);
        }
    }

    /// Write `row` into the storage the call-site copy `target` of a
    /// parameter's storage var stands for: every slot reachable from it (the
    /// caller's array literal slot, a struct field's slot, ...) is widened.
    ///
    /// `target` is the call's fresh copy and is bound by unifying the argument
    /// against the parameter, so this must run AFTER the arguments are unified.
    /// When no slot is reachable (the argument was a temporary with a closed
    /// row, or the call reached a function value and the arguments are not
    /// known yet) there is no storage a later read could see, and nothing is
    /// bound.
    ///
    /// A slot that is itself the storage of a container the ENCLOSING body was
    /// handed (a helper passing its own parameter on) is recorded as a store of
    /// that body instead of being bound, so helpers compose.
    fn store_into_input(&mut self, target: CapVarId, row: CapRow) {
        let mut slots: Vec<CapVarId> = Vec::new();
        let mut stack: Vec<CapVarId> = vec![target];
        let mut seen: std::collections::HashSet<CapVarId> = std::collections::HashSet::new();
        while let Some(v) = stack.pop() {
            if !seen.insert(v) {
                continue;
            }
            if v != target && self.slot_cap_vars.contains(&v) {
                slots.push(v);
            }
            if let Some(CapRow::Resolved { vars, .. }) = self.cap_substitutions.get(&v) {
                stack.extend(vars.iter().copied());
            }
        }
        slots.sort_unstable();
        for s in slots {
            if self.input_storage_cap_vars.contains(&s) && self.is_frozen(s) {
                self.record_param_store(s, row.clone());
            } else {
                self.bind_cap_var(s, row.clone());
            }
            self.spread_store(s, &row);
        }
    }

    /// Mark the rows that are the STORAGE of the containers in `param_types`
    /// (see `input_storage_cap_vars`). The value's own row is not storage: a
    /// parameter that IS a function carries the authority of the closure the
    /// caller passed, and the body cannot store into it.
    pub fn mark_input_storage(&mut self, param_types: &[Type]) {
        let mut vars: Vec<CapVarId> = Vec::new();
        for t in param_types {
            Self::storage_rows_in(t, false, &mut vars);
        }
        for v in vars {
            self.slot_cap_vars.insert(v);
            self.input_storage_cap_vars.insert(v);
        }
    }

    /// The function values a declaration RETURNS have container parameters of
    /// their own (`fn mk(g: fn() -> str) -> fn([fn() -> str])`, a factory), and the
    /// declaration's body stores into them through the value it hands out: the
    /// body of a lambda it returns, or the declaration it names. Every reference
    /// to the declaration freshens the signature vars of its return type, so the
    /// function value a caller holds has a parameter var nothing was ever filed
    /// against. Mark those vars as the storage of containers the declaration was
    /// HANDED, exactly like its own parameters (`mark_input_storage`): a store
    /// that reaches one is recorded as the declaration's effect and replayed at
    /// every reference with that reference's arguments.
    pub fn mark_returned_fn_storage(&mut self, ret: &Type) {
        let mut vars: Vec<CapVarId> = Vec::new();
        Self::returned_fn_storage_rows(ret, &mut vars);
        for v in vars {
            self.slot_cap_vars.insert(v);
            self.input_storage_cap_vars.insert(v);
        }
    }

    /// The storage rows of the parameters of every function type inside `ty`.
    fn returned_fn_storage_rows(ty: &Type, out: &mut Vec<CapVarId>) {
        match ty {
            Type::Function { params, ret, .. } => {
                for p in params {
                    Self::storage_rows_in(p, false, out);
                }
                Self::returned_fn_storage_rows(ret, out);
            }
            Type::Array { element, .. } | Type::Set { element } => {
                Self::returned_fn_storage_rows(element, out)
            }
            Type::Tuple { elements } => {
                for e in elements {
                    Self::returned_fn_storage_rows(e, out);
                }
            }
            Type::Map { key, value } => {
                Self::returned_fn_storage_rows(key, out);
                Self::returned_fn_storage_rows(value, out);
            }
            Type::Option { inner }
            | Type::Reference { inner, .. }
            | Type::Shared { inner }
            | Type::Weak { inner }
            | Type::Pointer { inner, .. } => Self::returned_fn_storage_rows(inner, out),
            Type::Result { ok, err } => {
                Self::returned_fn_storage_rows(ok, out);
                Self::returned_fn_storage_rows(err, out);
            }
            Type::Struct { generics, .. } | Type::Enum { generics, .. } => {
                for g in generics {
                    Self::returned_fn_storage_rows(g, out);
                }
            }
            _ => {}
        }
    }

    /// The storage rows a value of type `ty` carries (C01: does a lambda
    /// parameter hold functions in a container?).
    pub fn has_storage_rows(&self, ty: &Type) -> bool {
        let mut v = Vec::new();
        Self::storage_rows_in(&self.resolve(ty), false, &mut v);
        !v.is_empty()
    }

    fn storage_rows_in(ty: &Type, in_container: bool, out: &mut Vec<CapVarId>) {
        match ty {
            Type::Function { caps, .. } if in_container => out.extend_from_slice(caps.var_ids()),
            Type::Array { element, .. } | Type::Set { element } => {
                Self::storage_rows_in(element, true, out)
            }
            Type::Map { key, value } => {
                Self::storage_rows_in(key, true, out);
                Self::storage_rows_in(value, true, out);
            }
            Type::Struct { generics, .. } | Type::Enum { generics, .. } => {
                for g in generics {
                    Self::storage_rows_in(g, true, out);
                }
            }
            // A tuple, an Option or a Result is not storage itself, it holds
            // values: a container inside one is still the caller's container, so
            // a store through `p.0[i] = g` is a store into it (LEDGER item 119).
            // Skipping them left such a parameter's rows unmarked, the body's
            // store was bound to the parameter's own var instead of recorded, and
            // no call replayed it into the array the caller built.
            Type::Tuple { elements } => {
                for e in elements {
                    Self::storage_rows_in(e, in_container, out);
                }
            }
            Type::Option { inner } => Self::storage_rows_in(inner, in_container, out),
            Type::Result { ok, err } => {
                Self::storage_rows_in(ok, in_container, out);
                Self::storage_rows_in(err, in_container, out);
            }
            Type::Reference { inner, mutable } | Type::Pointer { inner, mutable } => {
                Self::storage_rows_in(inner, in_container || *mutable, out)
            }
            Type::Shared { inner } | Type::Weak { inner } => {
                Self::storage_rows_in(inner, in_container, out)
            }
            _ => {}
        }
    }

    /// The row a reference to a declaration is charged: its own total, chased
    /// as far as it is known today, except that a slot var stays a reference
    /// (see `resolve_cap_row_keeping_slots`).
    pub fn resolve_own_cap_row(&self, own: CapVarId) -> CapRow {
        self.resolve_cap_row_keeping_slots(&CapRow::var(own))
    }

    /// Mint a fresh capability-row variable that stands for a storage
    /// location. See `slot_cap_vars`.
    pub fn fresh_slot_cap_var(&mut self) -> CapVarId {
        let id = self.fresh_cap_var();
        self.slot_cap_vars.insert(id);
        id
    }

    /// Mark every capability-row variable written inside `ty` as a slot.
    /// Used on the types of declared storage: struct fields, enum payloads,
    /// annotated `let` bindings. `global` is true for storage the whole
    /// program shares (a field, a payload, a global binding) and false for a
    /// local binding's annotation; see `global_slot_cap_vars`.
    pub fn mark_slot_rows(&mut self, ty: &Type, global: bool) {
        match ty {
            Type::Function { ret, caps, .. } => {
                for &v in caps.var_ids() {
                    self.slot_cap_vars.insert(v);
                    if global {
                        self.global_slot_cap_vars.insert(v);
                    }
                }
                // Parameter rows are the signature's polymorphism, not storage
                // (see `generalize_rows`); only the value's own row and the
                // row of what it returns are slots.
                self.mark_slot_rows(ret, global);
            }
            Type::Array { element, .. } | Type::Set { element } => {
                self.mark_slot_rows(element, global)
            }
            Type::Tuple { elements } => {
                for e in elements {
                    self.mark_slot_rows(e, global);
                }
            }
            Type::Map { key, value } => {
                self.mark_slot_rows(key, global);
                self.mark_slot_rows(value, global);
            }
            Type::Option { inner }
            | Type::Reference { inner, .. }
            | Type::Shared { inner }
            | Type::Weak { inner }
            | Type::Pointer { inner, .. } => self.mark_slot_rows(inner, global),
            Type::Result { ok, err } => {
                self.mark_slot_rows(ok, global);
                self.mark_slot_rows(err, global);
            }
            Type::Struct { generics, .. } | Type::Enum { generics, .. } => {
                for g in generics {
                    self.mark_slot_rows(g, global);
                }
            }
            _ => {}
        }
    }

    /// True iff a function type appears anywhere inside `ty`.
    pub fn type_has_fn(ty: &Type) -> bool {
        match ty {
            Type::Function { .. } => true,
            Type::Array { element, .. } | Type::Set { element } => Self::type_has_fn(element),
            Type::Tuple { elements } => elements.iter().any(Self::type_has_fn),
            Type::Map { key, value } => Self::type_has_fn(key) || Self::type_has_fn(value),
            Type::Option { inner }
            | Type::Reference { inner, .. }
            | Type::Shared { inner }
            | Type::Weak { inner }
            | Type::Pointer { inner, .. } => Self::type_has_fn(inner),
            Type::Result { ok, err } => Self::type_has_fn(ok) || Self::type_has_fn(err),
            Type::Struct { generics, .. } | Type::Enum { generics, .. } => {
                generics.iter().any(Self::type_has_fn)
            }
            _ => false,
        }
    }

    /// Rewrite every function row inside `ty` into a reference to a slot var,
    /// so a later store into a location of this type can WIDEN the row.
    ///
    /// A row that is already nothing but slot vars is kept when
    /// `keep_slot_refs` (the type IS that storage location: a generic type
    /// variable bound to a container's element type). Any other row (a closed
    /// copy a call returned, a lambda's accumulated charge, a function
    /// reference) gets a fresh slot bound to it, so widening the slot never
    /// touches the vars the row mentions.
    pub fn generalize_rows(&mut self, ty: &Type, keep_slot_refs: bool) -> Type {
        self.generalize_rows_in(ty, keep_slot_refs, false)
    }

    /// `generalize_rows`, told whether `ty` sits inside a container (see
    /// `in_container`). The fresh slot that replaces the row of a function type
    /// inside a container is the same storage as the row it replaces, so it is
    /// tied to it (`add_alias`): a store through the new name reaches the old.
    /// The fresh slot of a closure VALUE is a copy and is not tied.
    fn generalize_rows_in(&mut self, ty: &Type, keep_slot_refs: bool, in_container: bool) -> Type {
        if !Self::type_has_fn(ty) {
            return ty.clone();
        }
        match ty {
            Type::Function { params, ret, caps } => {
                // Only the value's OWN row and the row of what it returns are
                // storage. A parameter's row is the signature's polymorphism:
                // the body's charge for calling that parameter is expressed in
                // THAT var, so a call site binds it by unifying the argument
                // into the parameter type. Replacing it with a fresh slot cuts
                // that link and the argument's authority never reaches the
                // body's charge.
                let ret = Box::new(self.generalize_rows_in(ret, keep_slot_refs, false));
                let caps = self.slot_row_for(caps, keep_slot_refs, in_container);
                Type::Function {
                    params: params.clone(),
                    ret,
                    caps,
                }
            }
            Type::Array { element, size } => Type::Array {
                element: Box::new(self.generalize_rows_in(element, keep_slot_refs, true)),
                size: *size,
            },
            Type::Set { element } => Type::Set {
                element: Box::new(self.generalize_rows_in(element, keep_slot_refs, true)),
            },
            Type::Tuple { elements } => Type::Tuple {
                elements: elements
                    .iter()
                    .map(|e| self.generalize_rows_in(e, keep_slot_refs, in_container))
                    .collect(),
            },
            Type::Map { key, value } => Type::Map {
                key: Box::new(self.generalize_rows_in(key, keep_slot_refs, true)),
                value: Box::new(self.generalize_rows_in(value, keep_slot_refs, true)),
            },
            Type::Option { inner } => Type::Option {
                inner: Box::new(self.generalize_rows_in(inner, keep_slot_refs, in_container)),
            },
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(self.generalize_rows_in(ok, keep_slot_refs, in_container)),
                err: Box::new(self.generalize_rows_in(err, keep_slot_refs, in_container)),
            },
            Type::Struct { name, generics } => Type::Struct {
                name: name.clone(),
                generics: generics
                    .iter()
                    .map(|g| self.generalize_rows_in(g, keep_slot_refs, true))
                    .collect(),
            },
            Type::Enum { name, generics } => Type::Enum {
                name: name.clone(),
                generics: generics
                    .iter()
                    .map(|g| self.generalize_rows_in(g, keep_slot_refs, true))
                    .collect(),
            },
            Type::Reference { inner, mutable } => Type::Reference {
                inner: Box::new(self.generalize_rows_in(inner, keep_slot_refs, in_container || *mutable)),
                mutable: *mutable,
            },
            Type::Shared { inner } => Type::Shared {
                inner: Box::new(self.generalize_rows_in(inner, keep_slot_refs, in_container)),
            },
            Type::Weak { inner } => Type::Weak {
                inner: Box::new(self.generalize_rows_in(inner, keep_slot_refs, in_container)),
            },
            Type::Pointer { inner, mutable } => Type::Pointer {
                inner: Box::new(self.generalize_rows_in(inner, keep_slot_refs, in_container || *mutable)),
                mutable: *mutable,
            },
            other => other.clone(),
        }
    }

    fn slot_row_for(&mut self, row: &CapRow, keep_slot_refs: bool, in_container: bool) -> CapRow {
        match row {
            // Terminal: an unresolvable row stays unresolvable.
            CapRow::Unknown => CapRow::Unknown,
            CapRow::Resolved { concrete, vars } => {
                if keep_slot_refs
                    && concrete.is_empty()
                    && !vars.is_empty()
                    && vars.iter().all(|v| self.slot_cap_vars.contains(v))
                {
                    return row.clone();
                }
                let slot = self.fresh_slot_cap_var();
                self.bind_cap_var(slot, row.clone());
                if in_container {
                    // The storage of a container, renamed: the same array under a
                    // new row var, not a copy of what it holds.
                    for &w in vars {
                        self.add_alias(slot, w);
                    }
                }
                CapRow::var(slot)
            }
        }
    }

    /// The element type of an array / map literal whose first element has
    /// type `first`: the same shape, with every function row replaced by a
    /// fresh slot (bound to the first element's row), so that unifying the
    /// remaining elements into it UNIONS their rows. Typing the literal by its
    /// first element alone dropped every later element's row.
    pub fn literal_slot_type(&mut self, first: &Type) -> Type {
        let resolved = self.resolve(first);
        if !Self::type_has_fn(&resolved) {
            return first.clone();
        }
        self.generalize_rows(&resolved, false)
    }

    /// Capability-row unification for two function types that flow together.
    /// `c1` is the DESTINATION row (the expected / declared / slot side) and
    /// `c2` the row flowing into it; below a function type's parameter list the
    /// caller swaps them, because a parameter position is contravariant.
    ///
    /// A var on the destination side is bound to `c2` when it is still
    /// unbound (the original behaviour) OR when it is a slot: a slot that is
    /// already bound is WIDENED, because the destination row is the union of
    /// everything stored into it. `bind_cap_var` unions, so rows only grow.
    /// A bound var that is not a slot (a function's own total) is left alone:
    /// its binding is the declaration's fact, not storage. A var that is the
    /// storage of a container the body being checked was HANDED is never
    /// bound: the store is recorded and replayed at the call.
    ///
    /// When the destination is fully known (closed), the original rule
    /// applies: the still-unbound vars of the source take the destination's
    /// row. It never applies to a SIGNATURE var of the body being checked
    /// (`is_frozen`): that var stands for whatever the caller passes, and
    /// binding it narrows the caller's argument away. A lambda's annotated
    /// parameter row is widened, not skipped, once it is bound.
    fn unify_rows(&mut self, c1: &CapRow, c2: &CapRow) {
        if c1 == c2 || c1.is_unknown() {
            return;
        }
        // What the destination holds BEFORE this flow widens it. A destination
        // that is fully known (closed) hands its row to the source's still
        // unbound vars -- the original rule, and the one a parameter position
        // relies on: `map(tools, invoke)` unifies the element row (the
        // destination) with `invoke`'s own parameter row (an unbound var of
        // the source), and that var must take the element's row.
        let before = self.resolve_cap_row(c1);
        let container = self.in_container;
        for &v in c1.var_ids() {
            if self.sealed_cap_vars.contains_key(&v) {
                // A written row: the flow is judged against it, never widens it.
                self.bind_cap_var(v, c2.clone());
                continue;
            }
            if !container {
                // A closure VALUE flows into the slot `v`: a store. It is a store
                // into every container `v` is one name for as well (`store_row`).
                self.store_row(v, c2);
                continue;
            }
            // Two containers meet: they are one value, so a closure stored into
            // the destination later (or before: `add_alias` replays the log) is
            // stored into the source as well. The rows below flow as before.
            for &w in c2.var_ids() {
                self.add_alias(v, w);
            }
            if self.input_storage_cap_vars.contains(&v) && self.is_frozen(v) {
                // A store into a container this body was handed (LEDGER root
                // R2, item 112): never bind the parameter's storage var.
                if self.lambda_input_cap_vars.contains(&v) {
                    self.record_lambda_store(v, c2.clone());
                } else {
                    self.record_param_store(v, c2.clone());
                }
                continue;
            }
            if !self.cap_substitutions.contains_key(&v) || self.slot_cap_vars.contains(&v) {
                self.bind_cap_var(v, c2.clone());
            }
        }
        if before.is_closed() && !c2.is_unknown() {
            for &v in c2.var_ids() {
                let open = !self.cap_substitutions.contains_key(&v);
                if (open || self.lambda_param_cap_vars.contains(&v)) && !self.is_frozen(v) {
                    self.bind_cap_var(v, before.clone());
                }
            }
        }
    }

    /// A closure VALUE with row `row` is stored into the element storage `v` of a
    /// container: widen `v`, and every container `v` is one name for (`alias_src`),
    /// so a store through one name is seen through the others. A call's copy of a
    /// parameter's storage (`let a = get(h); a[0] = g`), a struct field that holds
    /// a container the caller built, a local that was bound from either: each is
    /// the same array as the one it came from, and the row layer used to widen
    /// only the var the store named.
    fn store_row(&mut self, v: CapVarId, row: &CapRow) {
        self.widen_slot(v, row);
        self.spread_store(v, row);
    }

    /// Widen one storage var by a stored row. A parameter's storage var of the body
    /// being checked is recorded instead of bound (the store is the declaration's
    /// effect, replayed at each call); a var that is bound and is neither a slot nor
    /// a container name is the declaration's own fact and is left alone.
    fn widen_slot(&mut self, v: CapVarId, row: &CapRow) {
        if self.input_storage_cap_vars.contains(&v) && self.is_frozen(v) {
            if self.lambda_input_cap_vars.contains(&v) {
                self.record_lambda_store(v, row.clone());
            } else {
                self.record_param_store(v, row.clone());
            }
            return;
        }
        if !self.cap_substitutions.contains_key(&v)
            || self.slot_cap_vars.contains(&v)
            || self.alias_src.contains_key(&v)
        {
            self.bind_cap_var(v, row.clone());
        }
    }

    /// Log the store of `row` into `v` and carry it to the storage `v` aliases,
    /// each (var, row) once, so a cycle of aliases ends.
    fn spread_store(&mut self, v: CapVarId, row: &CapRow) {
        if !self.note_store(v, row) {
            return;
        }
        let mut work: Vec<CapVarId> = self.alias_src.get(&v).cloned().unwrap_or_default();
        while let Some(x) = work.pop() {
            if self.is_foreign_sig_var(x) || !self.note_store(x, row) {
                continue;
            }
            self.widen_slot(x, row);
            if let Some(srcs) = self.alias_src.get(&x) {
                work.extend(srcs.iter().copied());
            }
        }
    }

    /// A signature var of a declaration other than the one being checked. An alias
    /// edge made inside a body may name that body's own parameter storage (a struct
    /// field the body filled from its parameter), and the edge outlives the body: a
    /// store made later in ANOTHER declaration must not be bound to the parameter's
    /// var, which every call freshens. The store reaches that parameter's callers
    /// through the body's summary instead: the flow is replayed at each reference
    /// as an edge to that reference's copy (`replay_store_effects`).
    fn is_foreign_sig_var(&self, x: CapVarId) -> bool {
        self.sig_poly_vars.contains(&x) && !self.is_frozen(x)
    }

    fn note_store(&mut self, v: CapVarId, row: &CapRow) -> bool {
        if !self.store_seen.insert((v, row.clone())) {
            return false;
        }
        self.store_log.entry(v).or_default().push(row.clone());
        true
    }

    /// The container whose storage var is `v` is the container whose storage var
    /// is `w`. What was stored into `v` before this edge existed reaches `w` now:
    /// a store is replayed when the callee's reference is typed, which is before
    /// the arguments of that call are unified.
    fn add_alias(&mut self, v: CapVarId, w: CapVarId) {
        if v == w {
            return;
        }
        let edges = self.alias_src.entry(v).or_default();
        if edges.contains(&w) {
            return;
        }
        edges.push(w);
        if self.is_foreign_sig_var(w) {
            return;
        }
        if let Some(rows) = self.store_log.get(&v).cloned() {
            for r in rows {
                self.store_row(w, &r);
            }
        }
    }

    /// A call-site copy of a container's storage var is bound to the row the
    /// callee gave the var: the container it hands out is the one it read.
    fn alias_storage_copy(&mut self, copy: CapVarId, row: &CapRow) {
        if self.storage_copy_vars.contains(&copy) {
            for &w in row.var_ids() {
                self.add_alias(copy, w);
            }
        }
    }

    /// True iff `v` is a row var of the SIGNATURE of a function body that is
    /// being checked right now: the declaration's polymorphic parameter and
    /// return vars (`effect_scope.poly`), or the row vars in the parameter types
    /// of a lambda whose body is open (`frozen_cap_vars`).
    ///
    /// A signature var is an INPUT of the body: it stands for whatever the
    /// caller passes. A flow inside the body must not bind it to anything
    /// narrower than that, or every caller is told the parameter is that
    /// narrower row and the argument's authority is never charged (LEDGER root
    /// R2, the returned-container shape: `let mut a = [safe]; a = push(a, g)`
    /// bound `g`'s var to `safe`'s empty row).
    fn is_frozen(&self, v: CapVarId) -> bool {
        self.frozen_cap_vars.contains_key(&v)
            || self.effect_scope.as_ref().is_some_and(|s| s.poly.contains(&v))
    }

    /// Every row var that appears anywhere in `ty`: the value's own row, the
    /// rows of its parameters and result, and the rows of its element,
    /// payload and generic argument types.
    pub fn row_vars_in(ty: &Type, out: &mut Vec<CapVarId>) {
        match ty {
            Type::Function { params, ret, caps } => {
                out.extend_from_slice(caps.var_ids());
                for p in params {
                    Self::row_vars_in(p, out);
                }
                Self::row_vars_in(ret, out);
            }
            Type::Array { element, .. } | Type::Set { element } => Self::row_vars_in(element, out),
            Type::Tuple { elements } => {
                for e in elements {
                    Self::row_vars_in(e, out);
                }
            }
            Type::Map { key, value } => {
                Self::row_vars_in(key, out);
                Self::row_vars_in(value, out);
            }
            Type::Option { inner }
            | Type::Reference { inner, .. }
            | Type::Shared { inner }
            | Type::Weak { inner }
            | Type::Pointer { inner, .. } => Self::row_vars_in(inner, out),
            Type::Result { ok, err } => {
                Self::row_vars_in(ok, out);
                Self::row_vars_in(err, out);
            }
            Type::Struct { generics, .. } | Type::Enum { generics, .. } => {
                for g in generics {
                    Self::row_vars_in(g, out);
                }
            }
            _ => {}
        }
    }

    /// Freeze the row vars in `tys` for the duration of a lambda body (see
    /// `is_frozen`). Returns what was frozen, to hand back to `unfreeze_rows`.
    pub fn freeze_rows_of(&mut self, tys: &[Type]) -> Vec<CapVarId> {
        let mut vars: Vec<CapVarId> = Vec::new();
        for t in tys {
            let resolved = self.resolve(t);
            Self::row_vars_in(&resolved, &mut vars);
        }
        vars.sort_unstable();
        vars.dedup();
        for &v in &vars {
            *self.frozen_cap_vars.entry(v).or_insert(0) += 1;
        }
        vars
    }

    /// End the freeze opened by `freeze_rows_of`.
    pub fn unfreeze_rows(&mut self, vars: Vec<CapVarId>) {
        for v in vars {
            if let Some(n) = self.frozen_cap_vars.get_mut(&v) {
                *n -= 1;
                if *n == 0 {
                    self.frozen_cap_vars.remove(&v);
                }
            }
        }
    }

    /// Mark the rows of a lambda's own annotated parameter type as storage.
    /// A lambda is one monomorphic value: each call site (and each
    /// higher-order use of it) feeds the SAME parameter row, so the row is the
    /// union of everything it was ever called with.
    pub fn mark_lambda_param_rows(&mut self, ty: &Type) {
        self.mark_slot_rows(ty, false);
        if let Type::Function { caps, .. } = ty {
            for &v in caps.var_ids() {
                self.lambda_param_cap_vars.insert(v);
            }
        }
    }

    /// Attach trait bounds to a (fresh, call-site) generic type variable.
    pub fn set_var_bounds(&mut self, id: u32, bounds: Vec<String>) {
        if !bounds.is_empty() {
            self.var_bounds.insert(id, bounds);
        }
    }

    /// When a bounded var binds to a concrete type, verify the bounds.
    /// Binding to another var transfers the bounds; `any`/error is exempt.
    fn check_var_bounds(&mut self, id: u32, bound_to: &Type, span: Span) -> Result<(), Diagnostic> {
        let Some(bounds) = self.var_bounds.get(&id).cloned() else {
            return Ok(());
        };
        let type_name = match bound_to {
            Type::Var(other) => {
                let entry = self.var_bounds.entry(*other).or_default();
                for b in bounds {
                    if !entry.contains(&b) {
                        entry.push(b);
                    }
                }
                return Ok(());
            }
            Type::Error => return Ok(()),
            Type::DynTrait { trait_name } => {
                for b in &bounds {
                    if b != trait_name {
                        return Err(Diagnostic::error(format!(
                            "the trait `{b}` is not implemented for `dyn {trait_name}`"
                        ))
                        .with_label(span, format!("`dyn {trait_name}` does not satisfy the `{b}` bound")));
                    }
                }
                return Ok(());
            }
            Type::Struct { name, .. } | Type::Enum { name, .. } => name.clone(),
            other => format!("{other}"),
        };
        for b in &bounds {
            if !self.implements_trait(&type_name, b) {
                return Err(Diagnostic::error(format!(
                    "the trait `{b}` is not implemented for `{type_name}`"
                ))
                .with_label(
                    span,
                    format!("`{type_name}` does not satisfy the `{b}` bound required here"),
                )
                .with_note(format!(
                    "add `impl {b} for {type_name} {{ ... }}` or pass a type that implements the trait"
                )));
            }
        }
        Ok(())
    }

    /// Record that `type_name` implements `trait_name` (called by the
    /// checker when it registers an `impl Trait for Type` block).
    pub fn register_trait_impl(&mut self, type_name: String, trait_name: String) {
        self.trait_impls.insert((type_name, trait_name));
    }

    /// True if an `impl trait_name for type_name` block was registered.
    pub fn implements_trait(&self, type_name: &str, trait_name: &str) -> bool {
        self.trait_impls
            .contains(&(type_name.to_string(), trait_name.to_string()))
    }

    /// Generate a fresh, unresolved type variable.
    pub fn fresh_var(&mut self) -> Type {
        let id = self.next_var;
        self.next_var += 1;
        Type::Var(id)
    }

    /// Apply all known substitutions to a type, recursively resolving
    /// type variables to their concrete types.
    ///
    /// Resource-DoS guard (LEDGER item 19, 2026-08-05): this is the ACTUAL
    /// site of the "generic that pairs its own type parameter" exponential
    /// blowup, not `kryos-mir`'s `mono_mangled_name` as an earlier round of
    /// this investigation assumed from the mangled-name symptom alone --
    /// `kryos check` never reaches MIR lowering at all
    /// (`check_file_with_options_full` stops after type-check/ownership/
    /// capabilities), so the ~65s-at-depth-24 hang measured under `kryos
    /// check` happens entirely here. `fn dup<T>(x: T) -> (T, T)` chained
    /// (`dup(dup(dup(x)))`) binds a type VARIABLE to a `Type::Tuple`
    /// containing the PREVIOUS type TWICE; this function rebuilds a fresh,
    /// fully-expanded (non-shared) tree on every call, so a chain of N
    /// `dup` calls costs O(2^N) to resolve even once -- and `unify` (below)
    /// calls `resolve` on both operands at the START of every single
    /// unification, so the cost is paid repeatedly, not once. Bounded via
    /// `resolve_bounded`, which aborts the walk (not just the allocation)
    /// the instant the node budget is exhausted, so detecting the
    /// violation costs at most `MAX_RESOLVE_NODES` node visits -- never the
    /// exponential true size of the pathological type.
    pub fn resolve(&self, ty: &Type) -> Type {
        let mut budget = MAX_RESOLVE_NODES;
        match self.resolve_bounded(ty, &mut budget) {
            Some(resolved) => resolved,
            None => kryos_errors::ResourceLimitExceeded::abort(format!(
                "type resolution produced a concrete type exceeding \
                 {MAX_RESOLVE_NODES} type-tree nodes while resolving a single type. \
                 This is the signature of a generic that PAIRS or otherwise \
                 duplicates its own type parameter in its return type across a \
                 chain of calls (e.g. `fn f<T>(x: T) -> (T, T) {{ return (x, x) }}` \
                 called as `f(f(f(x)))`), which doubles the concrete type's size at \
                 every level and produces an exponentially large type from a \
                 linear source program. Break the chain, or stop pairing the \
                 generic's own result back into itself."
            )),
        }
    }

    /// Bounded worker for `resolve`: mirrors its exact recursive structure,
    /// decrementing `budget` by one per node visited and returning `None`
    /// the INSTANT `budget` reaches zero -- before descending into any
    /// further children, and short-circuiting the whole walk via `?` the
    /// moment any nested call bails. This keeps the cost of DETECTING a
    /// pathological type bounded by `budget`, never by the type's true
    /// (possibly exponential) size.
    fn resolve_bounded(&self, ty: &Type, budget: &mut usize) -> Option<Type> {
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        Some(match ty {
            Type::Var(id) => {
                if let Some(resolved) = self.substitutions.get(id) {
                    // Chase the substitution chain (handles transitive vars).
                    self.resolve_bounded(resolved, budget)?
                } else {
                    ty.clone()
                }
            }
            Type::Array { element, size } => Type::Array {
                element: Box::new(self.resolve_bounded(element, budget)?),
                size: *size,
            },
            Type::Tuple { elements } => {
                let mut out = Vec::with_capacity(elements.len());
                for e in elements {
                    out.push(self.resolve_bounded(e, budget)?);
                }
                Type::Tuple { elements: out }
            }
            Type::Map { key, value } => Type::Map {
                key: Box::new(self.resolve_bounded(key, budget)?),
                value: Box::new(self.resolve_bounded(value, budget)?),
            },
            Type::Set { element } => Type::Set {
                element: Box::new(self.resolve_bounded(element, budget)?),
            },
            Type::Option { inner } => Type::Option {
                inner: Box::new(self.resolve_bounded(inner, budget)?),
            },
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(self.resolve_bounded(ok, budget)?),
                err: Box::new(self.resolve_bounded(err, budget)?),
            },
            Type::Struct { name, generics } => {
                let mut out = Vec::with_capacity(generics.len());
                for g in generics {
                    out.push(self.resolve_bounded(g, budget)?);
                }
                Type::Struct {
                    name: name.clone(),
                    generics: out,
                }
            }
            Type::Enum { name, generics } => {
                let mut out = Vec::with_capacity(generics.len());
                for g in generics {
                    out.push(self.resolve_bounded(g, budget)?);
                }
                Type::Enum {
                    name: name.clone(),
                    generics: out,
                }
            }
            Type::Function { params, ret, caps } => {
                let mut out = Vec::with_capacity(params.len());
                for p in params {
                    out.push(self.resolve_bounded(p, budget)?);
                }
                Type::Function {
                    params: out,
                    ret: Box::new(self.resolve_bounded(ret, budget)?),
                    // The row is carried AS WRITTEN, not flattened to the
                    // bits its vars hold today (R2). A flattened row is a
                    // closed copy: a closure stored into the slot this type
                    // came from met that copy in `unify`, hit the
                    // closed/closed no-op, and was dropped. Every consumer
                    // that needs the bits (the call-site charge, the `deny!`
                    // verdict, `instantiate_row`) resolves the row itself.
                    caps: caps.clone(),
                }
            }
            Type::Reference { inner, mutable } => Type::Reference {
                inner: Box::new(self.resolve_bounded(inner, budget)?),
                mutable: *mutable,
            },
            Type::Shared { inner } => Type::Shared {
                inner: Box::new(self.resolve_bounded(inner, budget)?),
            },
            Type::Weak { inner } => Type::Weak {
                inner: Box::new(self.resolve_bounded(inner, budget)?),
            },
            Type::Pointer { inner, mutable } => Type::Pointer {
                inner: Box::new(self.resolve_bounded(inner, budget)?),
                mutable: *mutable,
            },
            // Primitives and Error pass through unchanged.
            _ => ty.clone(),
        })
    }

    /// `unify` with the container flag set to `container` for the duration of the
    /// call (see `in_container`).
    /// G4 round 24: unify a container's element / argument types. A container
    /// element is never rewrapped, so a struct there does not become `dyn`
    /// (`w = Wrap { v: B {..} }` into a `Wrap<dyn Sh>`).
    fn unify_in_nd(&mut self, container: bool, a: &Type, b: &Type, span: Span) -> Result<(), Diagnostic> {
        let saved = self.no_dyn_coerce;
        self.no_dyn_coerce = true;
        let r = self.unify_in(container, a, b, span);
        self.no_dyn_coerce = saved;
        r
    }

    fn unify_nd(&mut self, a: &Type, b: &Type, span: Span) -> Result<(), Diagnostic> {
        let saved = self.no_dyn_coerce;
        self.no_dyn_coerce = true;
        let r = self.unify_nested(a, b, span);
        self.no_dyn_coerce = saved;
        r
    }

    /// `unify` of a component type (see `unify_depth`).
    fn unify_nested(&mut self, a: &Type, b: &Type, span: Span) -> Result<(), Diagnostic> {
        self.unify_depth += 1;
        let r = self.unify(a, b, span);
        self.unify_depth -= 1;
        r
    }

    /// Ownership round L (MS-1): the type variable at the end of `t`'s binding chain when that
    /// chain ends in the never type. Such a variable was settled only by an expression that does
    /// not produce a value, so a real type met later replaces the binding instead of being
    /// accepted as `!` (`fn pick<T>(a: fn() -> T, x: T)` with `a` a `-> !` function and `x` an
    /// `i64` makes `T` an `i64`, not a `!` the caller may read as anything).
    fn never_bound_var(&self, t: &Type) -> Option<u32> {
        let mut cur = t.clone();
        let mut last = None;
        for _ in 0..64 {
            match cur {
                Type::Var(id) => {
                    let next = self.substitutions.get(&id)?;
                    last = Some(id);
                    cur = next.clone();
                }
                Type::Never => return last,
                _ => return None,
            }
        }
        None
    }

    /// V59-1 / V59-2: a bare `Option` / `Result` (payload erased to `any`)
    /// met a payload-bearing one: the payload's type vars are bound to nothing,
    /// so they stand for that `any` (`any_met`) and, for the checker, for
    /// whatever `enum` of that name the program declares (`erased_met`).
    fn note_erased(&mut self, en: &'static str, payloads: &[&Type], span: Span) {
        if self.any_met_off {
            return;
        }
        fn vars(t: &Type, out: &mut Vec<u32>) {
            match t {
                Type::Var(v) => out.push(*v),
                Type::Array { element: e, .. }
                | Type::Set { element: e }
                | Type::Option { inner: e }
                | Type::Shared { inner: e }
                | Type::Weak { inner: e }
                | Type::Reference { inner: e, .. } => vars(e, out),
                Type::Tuple { elements } => elements.iter().for_each(|e| vars(e, out)),
                Type::Map { key, value } => {
                    vars(key, out);
                    vars(value, out);
                }
                Type::Result { ok, err } => {
                    vars(ok, out);
                    vars(err, out);
                }
                Type::Struct { generics, .. } | Type::Enum { generics, .. } => {
                    generics.iter().for_each(|g| vars(g, out))
                }
                _ => {}
            }
        }
        let mut found = Vec::new();
        for p in payloads {
            vars(&self.resolve(p), &mut found);
        }
        if found.is_empty() {
            let full = payloads.iter().map(|p| self.resolve(p)).collect();
            self.erased_typed.push((en, full, span));
        }
        for v in found {
            self.any_met.push(v);
            self.erased_met.push((v, en));
        }
    }

    fn unify_in(
        &mut self,
        container: bool,
        a: &Type,
        b: &Type,
        span: Span,
    ) -> Result<(), Diagnostic> {
        let saved = self.in_container;
        self.in_container = container;
        let r = self.unify_nested(a, b, span);
        self.in_container = saved;
        r
    }

    /// Unify two types, making them equal. Returns Ok(()) on success,
    /// or an error diagnostic on type mismatch.
    ///
    /// When a type variable is unified with a concrete type, the binding
    /// is recorded in the substitution map.
    pub fn unify(&mut self, a: &Type, b: &Type, span: Span) -> Result<(), Diagnostic> {
        // A `dyn` reached through a type variable (a generic `T` bound to
        // `dyn Mk` by another argument) is not a boxing site either.
        let a_via_var = matches!(a, Type::Var(_));
        if let Some(id) = self.never_bound_var(a) {
            let rb = self.resolve(b);
            if !matches!(rb, Type::Never | Type::Var(_)) && !self.occurs_in(id, &rb) {
                self.check_var_bounds(id, &rb, span)?;
                self.substitutions.insert(id, rb);
                return Ok(());
            }
        }
        if let Some(id) = self.never_bound_var(b) {
            let ra = self.resolve(a);
            if !matches!(ra, Type::Never | Type::Var(_)) && !self.occurs_in(id, &ra) {
                self.check_var_bounds(id, &ra, span)?;
                self.substitutions.insert(id, ra);
                return Ok(());
            }
        }
        let a = self.resolve(a);
        let b = self.resolve(b);

        // Error types unify with anything (error recovery).
        if a.is_error() || b.is_error() {
            if !self.any_met_off {
                if let (Type::Var(v), _) | (_, Type::Var(v)) = (&a, &b) {
                    self.any_met.push(*v);
                }
            }
            return Ok(());
        }

        match (&a, &b) {
            // Identical types always unify.
            _ if a == b => Ok(()),

            // Type variable on the left: bind it.
            (Type::Var(id), _) => {
                if self.occurs_in(*id, &b) {
                    Err(Diagnostic::error(format!("infinite type: ?T{id} = {b}"))
                        .with_label(span, "recursive type detected"))
                } else {
                    self.check_var_bounds(*id, &b, span)?;
                    let b = self.generalize_rows(&b, true);
                    self.substitutions.insert(*id, b);
                    Ok(())
                }
            }

            // Type variable on the right: bind it.
            (_, Type::Var(id)) => {
                if self.occurs_in(*id, &a) {
                    Err(Diagnostic::error(format!("infinite type: ?T{id} = {a}"))
                        .with_label(span, "recursive type detected"))
                } else {
                    self.check_var_bounds(*id, &a, span)?;
                    let a = self.generalize_rows(&a, true);
                    self.substitutions.insert(*id, a);
                    Ok(())
                }
            }

            // Array: element types must match. When combining arrays of
            // different fixed sizes, silently coerce to a dynamic array
            // (size = None) so that concatenation and accumulation patterns
            // work without errors.
            (
                Type::Array {
                    element: e1,
                    size: _,
                },
                Type::Array {
                    element: e2,
                    size: _,
                },
            ) => {
                // Unify element types. Size mismatches are allowed - different
                // fixed sizes unify successfully, treating the result as a
                // dynamic array [T]. No error on [T; N] vs [T; M].
                self.unify_in_nd(true, e1, e2, span)
            }

            // Tuple: same length, pairwise unification.
            (Type::Tuple { elements: e1 }, Type::Tuple { elements: e2 }) => {
                if e1.len() != e2.len() {
                    return Err(Diagnostic::error(format!(
                        "tuple length mismatch: {} vs {}",
                        e1.len(),
                        e2.len()
                    ))
                    .with_label(span, "different tuple lengths"));
                }
                for (t1, t2) in e1.iter().zip(e2.iter()) {
                    self.unify_nd(t1, t2, span)?;
                }
                Ok(())
            }

            // Map: key and value types must match.
            (Type::Map { key: k1, value: v1 }, Type::Map { key: k2, value: v2 }) => {
                self.unify_in_nd(true, k1, k2, span)?;
                self.unify_in_nd(true, v1, v2, span)
            }

            // Set: element types must match.
            (Type::Set { element: e1 }, Type::Set { element: e2 }) => {
                self.unify_in_nd(true, e1, e2, span)
            }

            // Option: inner types must match.
            (Type::Option { inner: i1 }, Type::Option { inner: i2 }) => self.unify_nd(i1, i2, span),

            // Result: ok and err types must match.
            (Type::Result { ok: o1, err: e1 }, Type::Result { ok: o2, err: e2 }) => {
                self.unify_nd(o1, o2, span)?;
                self.unify_nd(e1, e2, span)
            }

            // Bridge the builtin generic `Result<T, E>` (used by annotations) and
            // the stdlib `enum Result { Ok(any), Err(any) }` (produced by
            // `Result.Ok(..)` construction). Constructors synthesize payload-
            // bearing generics ([ok, err]); check them against the annotation
            // so `-> Result<i64, str> { return Err(42) }` is rejected instead
            // of segfaulting at use (backlog #13/#19). A bare/erased enum (no
            // generics - e.g. a stdlib fn declared `-> Result`) stays
            // interchangeable, matching the documented erasure semantics.
            (Type::Result { ok, err }, Type::Enum { name, generics })
            | (Type::Enum { name, generics }, Type::Result { ok, err })
                if name == "Result" =>
            {
                if generics.len() == 2 {
                    self.unify_nd(ok, &generics[0], span)?;
                    self.unify_nd(err, &generics[1], span)?;
                } else if generics.is_empty() {
                    self.note_erased("Result", &[ok, err], span);
                }
                Ok(())
            }
            // Same bridge for `Option<T>` and `enum Option { Some(any), None }`.
            (Type::Option { inner }, Type::Enum { name, generics })
            | (Type::Enum { name, generics }, Type::Option { inner })
                if name == "Option" =>
            {
                if generics.len() == 1 {
                    self.unify_nd(inner, &generics[0], span)?;
                } else if generics.is_empty() {
                    self.note_erased("Option", &[inner], span);
                }
                Ok(())
            }

            // Erased-compat: a bare stdlib `Result`/`Option` enum (no
            // generics) unifies with any payload-bearing instantiation of
            // the same enum - bare annotations erase payloads to i64 slots
            // (CLAUDE.md gotcha #13) and stdlib helpers are typed that way.
            (
                Type::Enum {
                    name: n1,
                    generics: g1,
                },
                Type::Enum {
                    name: n2,
                    generics: g2,
                },
            ) if n1 == n2
                && (n1 == "Result" || n1 == "Option")
                && g1.len() != g2.len()
                && (g1.is_empty() || g2.is_empty()) =>
            {
                let en = if n1 == "Option" { "Option" } else { "Result" };
                let full: Vec<&Type> = g1.iter().chain(g2.iter()).collect();
                self.note_erased(en, &full, span);
                Ok(())
            }

            // Struct: same name, pairwise generic unification.
            (
                Type::Struct {
                    name: n1,
                    generics: g1,
                },
                Type::Struct {
                    name: n2,
                    generics: g2,
                },
            ) if n1 == n2 && g1.len() == g2.len() => {
                for (t1, t2) in g1.iter().zip(g2.iter()) {
                    self.unify_in_nd(true, t1, t2, span)?;
                }
                Ok(())
            }

            // Enum: same name, pairwise generic unification.
            (
                Type::Enum {
                    name: n1,
                    generics: g1,
                },
                Type::Enum {
                    name: n2,
                    generics: g2,
                },
            ) if n1 == n2 && g1.len() == g2.len() => {
                for (t1, t2) in g1.iter().zip(g2.iter()) {
                    self.unify_in_nd(true, t1, t2, span)?;
                }
                Ok(())
            }

            // Function: same arity, pairwise param + return unification.
            //
            // The bare `fn` type (produced by the parser when no signature
            // follows the `fn` keyword) encodes an opaque any-callable as
            // `fn(any) -> any` (after type resolution, that's a function
            // type whose single parameter and return are both Type::Error).
            // Any concrete function type unifies with the opaque callable
            // without arity or parameter-type checking.
            (
                Type::Function {
                    params: p1,
                    ret: r1,
                    caps: c1,
                },
                Type::Function {
                    params: p2,
                    ret: r2,
                    caps: c2,
                },
            ) => {
                let is_opaque = |params: &Vec<Type>, ret: &Type| -> bool {
                    params.len() == 1
                        && matches!(&params[0], Type::Error)
                        && matches!(ret, Type::Error)
                };
                if is_opaque(p1, r1) || is_opaque(p2, r2) {
                    // Opaque `fn` unifies with anything, capability row
                    // included -- an opaque callable's own row is never
                    // meaningful, so there is nothing to bind here.
                    return Ok(());
                }
                if p1.len() != p2.len() {
                    return Err(Diagnostic::error(format!(
                        "function parameter count mismatch: {} vs {}",
                        p1.len(),
                        p2.len()
                    ))
                    .with_label(span, "different parameter counts")
                    .with_code(kryos_errors::codes::E0100));
                }
                // A parameter position is contravariant (LEDGER root R2): what
                // the EXPECTED function hands its parameter flows into the
                // FOUND function's parameter. Rows met below here are told so.
                let outer_contravariant = self.contravariant;
                self.contravariant = !outer_contravariant;
                // G4 round 22: a function value is not rewrapped, so a `dyn`
                // parameter or return must match exactly (`fn(A)` from a
                // `fn(dyn Mk)` handed the raw struct to code expecting a box).
                let outer_no_dyn = self.no_dyn_coerce;
                self.no_dyn_coerce = true;
                let mut param_result: Result<(), Diagnostic> = Ok(());
                for (t1, t2) in p1.iter().zip(p2.iter()) {
                    if let Err(e) = self.unify_in(false, t1, t2, span) {
                        param_result = Err(e);
                        break;
                    }
                }
                self.contravariant = outer_contravariant;
                let ret_result = match param_result {
                    Ok(()) => self.unify_in(false, r1, r2, span),
                    Err(e) => Err(e),
                };
                self.no_dyn_coerce = outer_no_dyn;
                ret_result?;
                // Capability-row unification (spec §2.3): never a hard
                // error -- accept/reject for a function TYPE is decided
                // entirely by params/ret above (Stage 1 adds no new
                // rejection). `c1` is the destination row, `c2` the row
                // flowing into it; see `unify_rows` for the slot widening
                // that closed the closed/closed no-op (LEDGER root R2). In a
                // parameter position the flow runs the other way: `c2` is the
                // destination.
                let outer_flow = self.row_flow_span.replace(span);
                if outer_contravariant {
                    self.unify_rows(c2, c1);
                } else {
                    self.unify_rows(c1, c2);
                }
                self.row_flow_span = outer_flow;
                Ok(())
            }

            // Reference: mutability and inner type must match.
            (
                Type::Reference {
                    inner: i1,
                    mutable: m1,
                },
                Type::Reference {
                    inner: i2,
                    mutable: m2,
                },
            ) if m1 == m2 => self.unify_in(self.in_container || *m1, i1, i2, span),

            // Shared: inner types must match.
            (Type::Shared { inner: i1 }, Type::Shared { inner: i2 }) => self.unify_nested(i1, i2, span),

            // Weak: inner types must match.
            (Type::Weak { inner: i1 }, Type::Weak { inner: i2 }) => self.unify_nested(i1, i2, span),

            // Pointer: mutability and inner type must match.
            (
                Type::Pointer {
                    inner: i1,
                    mutable: m1,
                },
                Type::Pointer {
                    inner: i2,
                    mutable: m2,
                },
            ) if m1 == m2 => self.unify_in(self.in_container || *m1, i1, i2, span),

            // Dynamic trait objects: a concrete struct type can be assigned
            // to `dyn Trait` ONLY when an `impl Trait for Struct` exists - 
            // an unimplemented coercion type-checked clean and segfaulted at
            // the first vtable dispatch (backlog #18/#34).
            // G4 round 21: one way only. `unify(expected, found)`: a struct
            // FOUND where a `dyn` is EXPECTED is a coercion; a `dyn` found
            // where a struct is expected handed the dyn box (another impl's
            // value) to code reading the struct (`fn g(x: A)` given `dyn Mk`
            // holding a `B`). A parameter position flips the direction.
            (Type::Struct { name: sname, .. }, Type::DynTrait { trait_name })
            | (Type::DynTrait { trait_name }, Type::Struct { name: sname, .. })
                if matches!(&a, Type::Struct { .. }) != self.contravariant =>
            {
                Err(Diagnostic::error(format!(
                    "a `dyn {trait_name}` value cannot be used as `{sname}`"
                ))
                .with_label(span, format!("expected `{sname}`, found `dyn {trait_name}`"))
                .with_note("a `dyn` value may hold any implementing type; call trait methods on it instead")
                .with_code(kryos_errors::codes::E0100))
            }
            (Type::DynTrait { trait_name }, Type::Struct { name: sname, .. })
            | (Type::Struct { name: sname, .. }, Type::DynTrait { trait_name })
                if self.no_dyn_coerce || (a_via_var && matches!(&a, Type::DynTrait { .. })) =>
            {
                Err(Diagnostic::error(format!(
                    "`{sname}` is not converted to `dyn {trait_name}` here"
                ))
                .with_label(span, format!("expected `dyn {trait_name}`, found `{sname}`"))
                .with_note(format!(
                    "a struct becomes `dyn {trait_name}` only when stored into a `dyn` slot (a `let` / parameter / field / `return` declared `dyn {trait_name}`); bind it there first"
                ))
                .with_code(kryos_errors::codes::E0100))
            }
            (Type::Struct { name: sname, .. }, Type::DynTrait { trait_name })
            | (Type::DynTrait { trait_name }, Type::Struct { name: sname, .. }) => {
                if self.implements_trait(sname, trait_name) {
                    Ok(())
                } else {
                    Err(Diagnostic::error(format!(
                        "the trait `{trait_name}` is not implemented for `{sname}`"
                    ))
                    .with_label(
                        span,
                        format!("`{sname}` cannot be coerced to `dyn {trait_name}`"),
                    )
                    .with_note(format!(
                        "add `impl {trait_name} for {sname} {{ ... }}` or pass a type that implements the trait"
                    )))
                }
            }
            // Two dyn Traits unify if they name the same trait.
            (Type::DynTrait { trait_name: t1 }, Type::DynTrait { trait_name: t2 }) if t1 == t2 => {
                Ok(())
            }

            // Never unifies with anything (diverging expressions): a found `!` fits any slot.
            // Ownership round L (MS-1): an expected `!` inside another type (a function type's
            // return, an element, a payload) takes only a `!` -- `unify(expected, found)` -- so
            // a returning function never becomes a `-> !` one (`let mut f = g` then `f = h`).
            (_, Type::Never) => Ok(()),
            (Type::Never, _) if self.unify_depth == 0 => Ok(()),

            // Integer widening: smaller signed → larger signed, smaller unsigned → larger unsigned.
            // This allows integer literals (default i32) to be used where i64 is expected.
            _ if is_int_widening(&a, &b) || is_int_widening(&b, &a) => Ok(()),

            // usize/isize are pointer-sized integers that lower to i64 in MIR
            // (lower_resolved_type maps both to MirType::I64). Treat them as
            // unifiable with any integer type -- the lowering sign/zero-extends.
            // Without this, `let n: usize = 42` failed (42 is i64, n is USize:
            // different signedness -> not int-widening -> mismatch).
            (Type::USize | Type::ISize, other) | (other, Type::USize | Type::ISize)
                if other.is_integer() =>
            {
                Ok(())
            }

            // Everything else is a mismatch.
            _ => {
                let mut diag =
                    Diagnostic::error(format!("type mismatch: expected `{a}`, found `{b}`"))
                        .with_label(span, format!("expected type `{a}`, found `{b}`"))
                        .with_code(kryos_errors::codes::E0100);

                // Add helpful notes for common mismatches.
                if (a == Type::Str && b.is_numeric()) || (b == Type::Str && a.is_numeric()) {
                    diag = diag.with_note("try using `to_string()` to convert a number to a string, or use `parse()` to convert a string to a number");
                } else if (a == Type::Bool && (b.is_numeric() || b == Type::Str))
                    || (b == Type::Bool && (a.is_numeric() || a == Type::Str))
                {
                    diag = diag.with_note(
                        "Kryos does not implicitly convert between bool and other types",
                    );
                }

                Err(diag)
            }
        }
    }

    /// Occurs check: returns true if variable `id` appears anywhere in `ty`.
    /// Prevents infinite type construction (e.g., T = List<T>).
    fn occurs_in(&self, id: u32, ty: &Type) -> bool {
        let ty = self.resolve(ty);
        match &ty {
            Type::Var(other_id) => *other_id == id,
            Type::Array { element, .. } => self.occurs_in(id, element),
            Type::Tuple { elements } => elements.iter().any(|e| self.occurs_in(id, e)),
            Type::Map { key, value } => self.occurs_in(id, key) || self.occurs_in(id, value),
            Type::Set { element } => self.occurs_in(id, element),
            Type::Option { inner } => self.occurs_in(id, inner),
            Type::Result { ok, err } => self.occurs_in(id, ok) || self.occurs_in(id, err),
            Type::Struct { generics, .. } | Type::Enum { generics, .. } => {
                generics.iter().any(|g| self.occurs_in(id, g))
            }
            Type::Function { params, ret, .. } => {
                params.iter().any(|p| self.occurs_in(id, p)) || self.occurs_in(id, ret)
            }
            Type::Reference { inner, .. }
            | Type::Shared { inner }
            | Type::Weak { inner }
            | Type::Pointer { inner, .. } => self.occurs_in(id, inner),
            _ => false,
        }
    }

    /// Default any remaining unresolved integer type variables to i32,
    /// and float type variables to f64. Called after inference completes.
    pub fn default_numeric_vars(&mut self) {
        // Collect unresolved vars (those with no substitution).
        let unresolved: Vec<u32> = (0..self.next_var)
            .filter(|id| {
                let resolved = self.resolve(&Type::Var(*id));
                matches!(resolved, Type::Var(_))
            })
            .collect();

        // For now, default all unresolved vars to Type::Error.
        // In practice, integer/float literals get constrained during checking;
        // any truly unconstrained vars are errors.
        for id in unresolved {
            self.substitutions.entry(id).or_insert(Type::Error);
        }
    }

    /// Instantiate a type by replacing old type variable IDs with fresh ones.
    ///
    /// Given a mapping from old var IDs to new var IDs, recursively walk the
    /// type and replace any `Var(old_id)` with `Var(new_id)`. This is used
    /// to create fresh copies of generic function signatures at each call site
    /// so that unification at one call doesn't pollute another.
    ///
    /// Capability-row variables nested inside `ty` are left UNCHANGED by
    /// this entry point (empty `cap_var_map`) - every existing caller of
    /// `instantiate` predates capability-row polymorphism and instantiates
    /// ordinary struct/enum generics where no row-variable freshening is
    /// needed. `instantiate_sig` (the one place row-variable freshening
    /// actually matters, spec §2.3) calls `instantiate_with_caps` directly
    /// with a real `cap_var_map` instead.
    pub fn instantiate(&self, ty: &Type, var_map: &HashMap<u32, u32>) -> Type {
        self.instantiate_impl(ty, var_map, None)
    }

    /// Same as `instantiate`, but also remaps any `CapVarId` found inside a
    /// nested `Type::Function`'s `caps` row through `cap_var_map` (mirrors
    /// `var_map`'s treatment of ordinary `Type::Var`). See
    /// `docs/capability-effects-spec.md` §2.3.
    pub fn instantiate_with_caps(
        &self,
        ty: &Type,
        var_map: &HashMap<u32, u32>,
        cap_var_map: &HashMap<CapVarId, CapVarId>,
    ) -> Type {
        self.instantiate_impl(ty, var_map, Some(cap_var_map))
    }

    /// `cap_var_map == None` is the ordinary-generics entry point: the type's
    /// rows are carried through untouched. They used to be flattened here
    /// (`instantiate_row` resolves first), which froze a struct field's
    /// declaration-global slot var at the first value stored into it.
    fn instantiate_impl(
        &self,
        ty: &Type,
        var_map: &HashMap<u32, u32>,
        cap_var_map: Option<&HashMap<CapVarId, CapVarId>>,
    ) -> Type {
        match ty {
            Type::Var(id) => {
                if let Some(&new_id) = var_map.get(id) {
                    Type::Var(new_id)
                } else {
                    ty.clone()
                }
            }
            Type::Array { element, size } => Type::Array {
                element: Box::new(self.instantiate_impl(element, var_map, cap_var_map)),
                size: *size,
            },
            Type::Tuple { elements } => Type::Tuple {
                elements: elements
                    .iter()
                    .map(|e| self.instantiate_impl(e, var_map, cap_var_map))
                    .collect(),
            },
            Type::Map { key, value } => Type::Map {
                key: Box::new(self.instantiate_impl(key, var_map, cap_var_map)),
                value: Box::new(self.instantiate_impl(value, var_map, cap_var_map)),
            },
            Type::Set { element } => Type::Set {
                element: Box::new(self.instantiate_impl(element, var_map, cap_var_map)),
            },
            Type::Option { inner } => Type::Option {
                inner: Box::new(self.instantiate_impl(inner, var_map, cap_var_map)),
            },
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(self.instantiate_impl(ok, var_map, cap_var_map)),
                err: Box::new(self.instantiate_impl(err, var_map, cap_var_map)),
            },
            Type::Struct { name, generics } => Type::Struct {
                name: name.clone(),
                generics: generics
                    .iter()
                    .map(|g| self.instantiate_impl(g, var_map, cap_var_map))
                    .collect(),
            },
            Type::Enum { name, generics } => Type::Enum {
                name: name.clone(),
                generics: generics
                    .iter()
                    .map(|g| self.instantiate_impl(g, var_map, cap_var_map))
                    .collect(),
            },
            Type::Function { params, ret, caps } => Type::Function {
                params: params
                    .iter()
                    .map(|p| self.instantiate_impl(p, var_map, cap_var_map))
                    .collect(),
                ret: Box::new(self.instantiate_impl(ret, var_map, cap_var_map)),
                caps: match cap_var_map {
                    Some(map) => self.instantiate_row(caps, map),
                    None => caps.clone(),
                },
            },
            Type::Reference { inner, mutable } => Type::Reference {
                inner: Box::new(self.instantiate_impl(inner, var_map, cap_var_map)),
                mutable: *mutable,
            },
            Type::Shared { inner } => Type::Shared {
                inner: Box::new(self.instantiate_impl(inner, var_map, cap_var_map)),
            },
            Type::Weak { inner } => Type::Weak {
                inner: Box::new(self.instantiate_impl(inner, var_map, cap_var_map)),
            },
            Type::Pointer { inner, mutable } => Type::Pointer {
                inner: Box::new(self.instantiate_impl(inner, var_map, cap_var_map)),
                mutable: *mutable,
            },
            // Primitives, Error, Never, DynTrait, etc. pass through unchanged.
            _ => ty.clone(),
        }
    }

    /// Create fresh type variables for a generic function signature and return
    /// the instantiated param types and return type.
    ///
    /// For each generic type parameter's original var ID, a new fresh var is
    /// allocated, and all occurrences in the param/ret types are replaced.
    /// Also freshens every `generic_cap_var_ids` entry the SAME way (spec
    /// §2.3/§4): a row-polymorphic HOF's callback-parameter row gets a
    /// fresh `CapVarId` at each call site, exactly like `T`/`U`, so
    /// unifying THIS call's actual argument only binds THIS call's copy of
    /// the row var, never polluting another call site (mirrors why
    /// ordinary generic vars are freshened at all -- ADR already proven
    /// sound for `T`/`U`, applied one field over).
    /// Returns `(params, ret, var_map, cap_var_map)` -- `cap_var_map` is the
    /// freshening this call site applied to `sig.generic_cap_var_ids`,
    /// returned so the caller can ALSO remap `sig.own_cap_var`'s resolved
    /// row through it (see `check.rs`'s `Expr::Identifier` arm) -- `
    /// own_cap_var` itself is deliberately not a member of
    /// `generic_cap_var_ids`, so it is not freshened directly here.
    pub fn instantiate_sig(
        &mut self,
        sig: &crate::env::FunctionSig,
    ) -> (Vec<Type>, Type, HashMap<u32, u32>, HashMap<CapVarId, CapVarId>) {
        if sig.generic_var_ids.is_empty() && sig.generic_cap_var_ids.is_empty() {
            // Non-generic function - no instantiation needed.
            let params = sig.params.iter().map(|(_, t)| t.clone()).collect();
            return (params, sig.ret.clone(), HashMap::new(), HashMap::new());
        }

        // Build old_id → new_id mapping.
        let mut var_map = HashMap::new();
        for &old_id in &sig.generic_var_ids {
            let new_var = self.fresh_var();
            if let Type::Var(new_id) = new_var {
                var_map.insert(old_id, new_id);
            }
        }

        // Same freshening for the declaration's own capability-row
        // variables (unannotated fn-typed param/return positions).
        let mut cap_var_map: HashMap<CapVarId, CapVarId> = HashMap::new();
        for &old_id in &sig.generic_cap_var_ids {
            cap_var_map.insert(old_id, self.fresh_cap_var());
        }
        // The copies of the vars that are the storage of a container in the
        // signature: a container parameter's element row, the row of a container
        // the function returns, the container parameters of a function it returns.
        let mut storage: Vec<CapVarId> = Vec::new();
        for (_, t) in &sig.params {
            Self::storage_rows_in(t, false, &mut storage);
        }
        Self::storage_rows_in(&sig.ret, false, &mut storage);
        Self::returned_fn_storage_rows(&sig.ret, &mut storage);
        for old_id in storage {
            if let Some(&new_id) = cap_var_map.get(&old_id) {
                self.storage_copy_vars.insert(new_id);
            }
        }

        let params = sig
            .params
            .iter()
            .map(|(_, t)| self.instantiate_with_caps(t, &var_map, &cap_var_map))
            .collect();
        let ret = self.instantiate_with_caps(&sig.ret, &var_map, &cap_var_map);

        (params, ret, var_map, cap_var_map)
    }

    /// Get the current substitution map (for debugging/testing).
    pub fn substitutions(&self) -> &HashMap<u32, Type> {
        &self.substitutions
    }
}
