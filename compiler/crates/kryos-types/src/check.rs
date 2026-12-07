//! Type checking pass - walks the AST and validates types.
//!
//! Resolves `TypeExpr` → `Type`, infers types for unannotated let bindings,
//! checks function bodies, binary ops, calls, field access, etc.
//! Reports mismatches as `Diagnostic` errors.

use kryos_ast::{BinOp, Block, Decl, Expr, JoinPart, Module, Pattern, Stmt, TypeExpr, UnOp};
use kryos_errors::{Diagnostic, Span};

use crate::builtin_methods::{
    builtin_accepts_receiver, callee_span, is_builtin_method_name, same_receiver_kind,
    BuiltinMethodSugar, NameShadow, SugarKey,
};
use crate::env::{EnumDef, FunctionSig, StructDef, TypeEnv};
use crate::infer::InferenceEngine;
use crate::range::{self, Arith, Iv, RVal};
use crate::ty::Type;

/// Names of compiler-only pseudo-calls: MIR emits and the backends match them
/// by name, but no runtime exports them, so no `extern` may declare them.
/// Must contain `kryos_mir::ir::STRUCT_SHARE_FN` (asserted by a mir test).
pub const COMPILER_ONLY_SYMBOLS: &[&str] = &["kryos_struct_share"];

/// `kryos_*` and `__*` are the compiler's and runtime's namespace: runtime
/// natives, MIR pseudo-calls the lowering and every backend match BY NAME
/// (`kryos_struct_share`, `kryos_global_get`, ...), and generated helpers
/// (`__kryos_drop_<T>`, `__kryos_clone_<T>`, state machines, the resolver's
/// `__kry_pm_*` mangling). A user declaration that DEFINES such a name is
/// resolved by those name matches instead of by the user's own symbol:
/// `fn kryos_struct_share(..)` segfaulted the JIT and returned 0 on AOT;
/// `fn kryos_array_get` made LLVM emit a duplicate definition. Every defining
/// declaration (fn, struct, enum, trait, actor, alias, const/global) is
/// rejected, E0509.
///
/// This runs on the PARSED user modules (the root and each non-stdlib import),
/// before imports are merged and mangled: the stdlib is the trusted computing
/// base and the resolver itself mints `__kry_pm_*` names into the merged
/// module. `extern` natives stay legal (stdlib and tests declare them; E0508
/// and the capability table govern them) except the compiler-only
/// pseudo-symbols, which are not runtime symbols at all.
pub fn reserved_name_diagnostics(module: &Module) -> Vec<Diagnostic> {
    fn reserved(name: &str) -> bool {
        name.starts_with("kryos_") || name.starts_with("__")
    }
    let mut diags = Vec::new();
    for decl in &module.declarations {
        let (name, span, what) = match decl {
            Decl::Function { name, span, .. } => (name, *span, "function"),
            Decl::Struct { name, span, .. } => (name, *span, "struct"),
            Decl::Enum { name, span, .. } => (name, *span, "enum"),
            Decl::Trait { name, span, .. } => (name, *span, "trait"),
            Decl::Actor { name, span, .. } => (name, *span, "actor"),
            Decl::TypeAlias { name, span, .. } => (name, *span, "type alias"),
            Decl::Const { name, span, .. } => (name, *span, "global"),
            Decl::Extern { items, .. } => {
                for item in items {
                    if let Decl::Function { name, span, .. } = item {
                        if COMPILER_ONLY_SYMBOLS.contains(&name.as_str()) {
                            diags.push(
                                Diagnostic::error(format!(
                                    "extern function `{name}` is a compiler-internal pseudo-call, not a runtime symbol -- it cannot be declared (see `kryos explain E0509`)"
                                ))
                                .with_label(*span, "here")
                                .with_code(kryos_errors::codes::E0509),
                            );
                        }
                    }
                }
                continue;
            }
            _ => continue,
        };
        if reserved(name) {
            diags.push(
                Diagnostic::error(format!(
                    "{what} name `{name}` is reserved -- the `kryos_` and `__` prefixes belong to the compiler and runtime (rename it; see `kryos explain E0509`)"
                ))
                .with_label(span, "here")
                .with_code(kryos_errors::codes::E0509),
            );
        }
    }
    diags
}

/// The main type checker.
pub struct TypeChecker {
    pub env: TypeEnv,
    pub engine: InferenceEngine,
    pub diagnostics: Vec<Diagnostic>,
    /// The expected return type of the function currently being checked.
    current_return_type: Option<Type>,
    /// The name of the function currently being checked (for better error messages).
    current_function_name: Option<String>,
    /// Functions marked with @deprecated - emit warnings on call.
    deprecated_functions: std::collections::HashSet<String>,
    /// Top-level function names already registered this module, for duplicate
    /// detection (local-vs-local and local-vs-imported -- imports are merged
    /// as ordinary decls by the resolver). Builtin shadowing stays allowed
    /// (builtins are not decls).
    seen_fn_names: std::collections::HashSet<String>,
    /// Functions marked with @pure - cannot call non-pure or do I/O.
    pure_functions: std::collections::HashSet<String>,
    /// Names declared as ACTORS. Actors register as struct-like types (so
    /// `self.field` type-checks in handlers), which wrongly let the
    /// struct-literal form `Counter { count: 0 }` type-check -- the LLVM
    /// backend cannot compile it, and actor state is private by design.
    actor_names: std::collections::HashSet<String>,
    /// Whether we are currently inside a @pure function body.
    in_pure_function: bool,
    /// The current `Self` type - set when checking trait/impl blocks.
    current_self_type: Option<Type>,
    /// Duplicate-binding detection for the pattern currently being bound.
    /// Set to an empty map at each top-level `bind_pattern` entry; every
    /// GENUINE binding (not a bare-variant tag test) records its name here,
    /// and a repeat (`let (a, a) = ..`, `P(x, x) => ..`) is rejected --
    /// previously the last duplicate silently won.
    pattern_dup_seen: Option<std::collections::HashMap<String, Span>>,
    /// Maps generic type variable id → list of trait bound names. Populated
    /// when entering a generic function with bounds (e.g. `<T: Showable>`).
    /// Used in MethodCall resolution: when `obj_ty` resolves to a Type::Var
    /// that has registered bounds, the method is looked up on the bound
    /// traits' method signatures so `x.show()` typechecks inside
    /// `fn announce<T: Showable>(x: T)`.
    generic_var_bounds: std::collections::HashMap<u32, Vec<String>>,
    /// Bidirectional inference: pushed expected types for lambda args,
    /// keyed by the lambda's span. Set by `Expr::FnCall` before inferring
    /// a Lambda arg whose corresponding param is a Function type; consumed
    /// by `Expr::Lambda` to pre-unify un-annotated params and return.
    lambda_expected_types: std::collections::HashMap<Span, (Vec<Type>, Type)>,
    /// Resolved concrete types for each lambda's UN-annotated parameters,
    /// keyed by the lambda's span. Recorded after a lambda is checked so the
    /// MIR lowering can type the closure's params (otherwise it defaults them
    /// to i64, miscompiling e.g. a `str` closure passed to a higher-order fn).
    /// Per param: Some(TypeExpr) for an inferred un-annotated param, None when
    /// the param was annotated or its type stayed unresolved.
    resolved_lambda_params: std::collections::HashMap<Span, Vec<Option<TypeExpr>>>,
    /// Resolved type of an unannotated `let X = []` (empty-array) binding, keyed
    /// by the Let span. The element type is only known after later `push(X, v)`
    /// unification, so this is resolved at end-of-check. The MIR consumes it to
    /// type the local (its own inference defaults an empty array's element to
    /// i64, which mis-types `X[i].field` / aggregate elements on AOT).
    resolved_let_types: std::collections::HashMap<Span, Type>,
    /// Every OTHER unannotated, non-destructuring `let` that has an initializer,
    /// keyed by the Let span. Resolved at end-of-check; only the ones whose type
    /// is (or contains) a concrete `Result<T, E>` are exported (merged into the
    /// `let_types` map). The MIR types a bare `Ok(x)` / `Err(e)` literal as the
    /// type-erased `Result` stub because the OTHER type argument is not bound by
    /// the payload, so an unannotated `let mut xs = [Ok("a")]` / `let y = Ok("a")`
    /// local lost its `str` payload and every container read / overwrite of it
    /// skipped the retain / release (use-after-free).
    resolved_result_lets: std::collections::HashMap<Span, (Type, bool)>,
    /// Fresh vars `stdlib_bridge_generics` left for the slot a `Ok(x)` /
    /// `Err(e)` literal does not bind (`E` of `Ok`, `T` of `Err`). When nothing
    /// ever constrains one, no code can read it typed, so the export gives it
    /// the same i64 slot the MIR gives an unbound enum parameter.
    bridge_open_vars: Vec<u32>,
    /// The type of every call-, tuple- or array-literal-shaped expression that is
    /// consumed by its TYPE with no `let` to retype it: a `match` scrutinee (`match Ok("v1") {..}`,
    /// `match f(x) {..}`, and the `?` / `if let` / `while let` desugars), an
    /// interpolated part (`"{Ok("v1")}"`) and an argument of `to_string` /
    /// `println` / `print` / `format`. Keyed by the expression's span, with
    /// whether it sits inside a generic declaration. Resolved at end-of-check
    /// and exported next to `let_types`: the MIR types a call from its
    /// arguments or the callee alone, so a constructor or an unannotated
    /// closure result in such a position lost the payload type the checker
    /// already knew and bound `Ok(p)` as an i64 (a `str` printed as a raw
    /// pointer).
    exported_expr_types: Vec<(Span, Type, bool)>,
    /// G4 round 26: function-typed expressions by span (the `key_fn` of a
    /// `group_by` call is judged against the keys it produces).
    fn_tys_by_span: std::collections::HashMap<Span, Type>,
    /// The literal shape of every integer / tuple / array / map / struct literal and
    /// `Some` / `Ok` / `Err` constructor the checker has typed, keyed by span (the
    /// latest inference wins; a non-literal expression clears its span). The integer
    /// width rule is applied at the one place a value meets its declared slot
    /// (`flow_lit`, called from every store hook), which needs the literal VALUES
    /// that the type alone (`i64`) has lost.
    ranges: std::collections::HashMap<Span, RVal>,
    /// The D1 type of an integer binary operation (`u8 + 1` is a `u8` here although the type
    /// engine unifies the bare literal to `i64`): what the MIR types it as, so the range rule
    /// sees the same operand width the runtime computes at.
    d1_types: std::collections::HashMap<Span, Type>,
    /// The `min..=max` of every integer-typed expression the checker typed (the type of the
    /// "any value" part of a join with a literal arm).
    int_tys: std::collections::HashMap<Span, (i128, i128)>,
    /// Spans an out-of-range literal was already reported at.
    lit_range_reported: std::collections::HashSet<Span>,
    /// Constant operations (keyed by declaration and root span) whose value has not met a context
    /// yet; what is left at the end of the check is an i64 operation (`resolve_konst`).
    konst_pending: std::collections::HashMap<(usize, Span), range::Konst>,
    /// The reading each constant operation took (true: u64), so a value seen twice (a tuple
    /// projection, a generic passthrough) is judged one way.
    konst_choice: std::collections::HashMap<(usize, Span), bool>,
    /// Immutable top-level integer constants of a declared 64-bit type: name -> (value, is u64).
    /// A use in arithmetic is a constant operand folded exactly in that type (`range::Iv::fix`).
    global_konsts: std::collections::HashMap<String, (i128, bool)>,
    /// Immutable top-level constants of a narrower integer type: name -> (value, type); only a
    /// constant shift reads it (`narrow_const_op`).
    global_narrow_konsts: std::collections::HashMap<String, (i128, Type)>,
    /// The exact value of each narrow constant operation that held (`narrow_const_op`), by the
    /// span of the operation: the operand of the next step of a chain.
    narrow_konsts: std::collections::HashMap<Span, (i128, Type)>,
    /// How many always-true / always-false comparison warnings were issued (capped).
    cmp_never_warned: u32,
    /// The slot each generic-call expression lands in, keyed by the call's span: a call with result
    /// type `T` takes `T` from it. Filled ONLY by `seed_slot` (every position that expects a type:
    /// let, assignment, return, tail, argument, field, element, operand) and read once, where the
    /// call is inferred.
    call_slots: std::collections::HashMap<Span, Type>,
    /// The literal token an enclosing unary minus is about to negate: `-9223372036854775808` is
    /// the i64 MIN, so this one literal is typed i64; every other literal above i64::MAX is a u64.
    neg_literal: Option<Span>,
    /// Spans of expressions whose resolved type is exported to the MIR even when
    /// it holds no `Result` / `Option` (the `[str]` of an arg-bound `to_array(r)`).
    forced_export_spans: std::collections::HashSet<Span>,
    /// Calls (outside generic bodies) the MIR may need typed u64 (`b.get() / 2` for a `get` that returns a generic `T` bound to u64).
    u64_call_spans: Vec<(Span, Type)>,
    /// Calls used as the receiver of another method call (`nb.get().get()`), outside generic bodies.
    recv_call_spans: Vec<(Span, Type)>,
    /// A `let` span recorded twice with a different type.
    let_collisions: Vec<(Span, Type)>,
    /// Same for `resolved_let_types` (empty-array / empty-map / block `let`s, `any` refinements).
    let_type_collisions: Vec<(Span, Type)>,
    /// The latest inferred type of every field / index access, so an argument of
    /// that shape can be read back by span (see `bind_to_array_element`).
    access_types: std::collections::HashMap<Span, Type>,
    /// Argument spans of the integer-arithmetic builtins (`wrapping_*`, ...)
    /// whose inferred types `check_int_arith_builtin` reads.
    int_arith_args: std::collections::HashMap<Span, Option<Type>>,
    /// Spans of literal-like integer expressions (`5`, `-1`, `2 * 3`): their range check is
    /// `check_iv`'s, never the narrowing rule's.
    lit_like_spans: std::collections::HashSet<Span>,
    /// Range expressions written directly as a `for` iterable: the only place a range is
    /// lowered (a stored range value iterated zero times, ledger Z02).
    for_range_spans: std::collections::HashSet<Span>,
    /// The types of container-valued expressions (tuple, array, map, Option, Result) that hold
    /// integers: `flow_lit` judges their elements against a slot when no literal range is known.
    cont_tys: std::collections::HashMap<Span, Type>,
    /// Key types of every map/set-typed expression, judged once inference is over
    /// (`check_map_key_types`): the runtime hashes a key as its 64-bit word, so only
    /// scalar and str keys compare by value (ledger Z07).
    map_key_tys: Vec<(Span, Type)>,
    /// Argument spans of calls to builtins: their `i64` parameters stand for any integer
    /// (`min`, `max`, `abs`, ...), so the narrowing rule does not judge them.
    builtin_arg_spans: std::collections::HashSet<Span>,
    /// The latest inferred type of every call-shaped expression (and whether
    /// it sits in a generic declaration), so an argument's type can be read
    /// back by span after the call that consumes it has been checked.
    call_types: std::collections::HashMap<Span, (Type, bool)>,
    /// Call sites of a generic free function with a type parameter that
    /// appears only in its RETURN type (`to_array<T>(r: Result) -> [T]`), as
    /// `(key span, callee, the call site's fresh var for that parameter,
    /// inside a generic declaration)`. Nothing at the call can ever bind such
    /// a parameter except the surrounding context; when none does (a
    /// `println(to_array(r)[0])`, `for x in to_array(r)`) the element type is
    /// unknown to the MIR and a `str` prints as a raw pointer. Swept at
    /// end-of-check by `report_unbound_generic_calls`.
    unbindable_calls: Vec<(Span, String, u32, bool)>,
    /// Spans of identifiers that are the callee of a call expression.
    call_callee_spans: std::collections::HashSet<Span>,
    /// Key spans `report_unbindable_generic_call` (the `let`-binding check)
    /// already reported, so the end-of-check sweep does not report them twice.
    unbindable_reported: std::collections::HashSet<Span>,
    /// Number of enclosing generic declarations (fn / impl / trait): inside
    /// one, an unresolved var may be a type parameter, never defaulted.
    generic_scope_depth: u32,
    /// The type-parameter vars of the generic body being checked (body-local and
    /// signature ids). Arithmetic does not default them to i64 and an integer
    /// literal beside one adopts it (`check_generic_params_rigid`).
    rigid_generic_ids: Vec<u32>,
    /// G4 round 13: inside an `impl<T>` method, the ids that name ONE type
    /// parameter (the impl body's var, the method signature's, the target
    /// definition's -- a `self.v` read carries the definition's). A requirement
    /// noted on any of them is filed under all, so the method's instantiation
    /// judges it (`self.v[i]` with `Box<i64>` forged a handle).
    req_alias_groups: Vec<Vec<u32>>,
    /// Every rigid type-parameter id seen so far (all generic bodies), for the
    /// end-of-check judges that run after `rigid_generic_ids` is restored.
    all_rigid_ids: std::collections::HashSet<u32>,
    /// G4-N1: the un-annotated parameter types of every lambda, resolved for
    /// the MIR after checking (see `export_lambda_param_types`).
    pending_lambda_params: Vec<(Span, Vec<Option<Type>>, Option<Type>, Vec<(Vec<u32>, String)>)>,
    /// G4 round 27: the enclosing generic function's type parameters (their
    /// signature / body variables and name), so an un-annotated closure
    /// parameter that is `T` reaches MIR as `T` (substituted per instantiation)
    /// instead of an `i64`.
    current_generic_names: Vec<(Vec<u32>, String)>,
    /// G4 round 27: requirements noted on a variable that is not (yet) one of
    /// the generic body's parameters (a closure parameter joined to `T` only by
    /// the call that follows); re-noted when the body is done.
    deferred_generic_reqs: Vec<(Type, GenReqKind, Span)>,
    /// G4 round 27: `<` / `>` / `<=` / `>=` on an operand whose type was still
    /// open (a closure parameter typed only by the call that follows); judged
    /// once checking is done.
    pending_order_checks: Vec<(Type, &'static str, Span)>,
    /// G4 round 28: requirements noted on a type still open outside a generic
    /// body (an unannotated parameter, a closure parameter, `let xs = []`),
    /// judged against what it resolved to once checking is done.
    late_reqs: Vec<(Type, GenReqKind, Span)>,
    flushing_reqs: bool,
    /// G4 round 28: unannotated parameters of named functions / methods and
    /// their types, exported so MIR types them (they were all `i64`).
    named_param_vars: Vec<(Span, Type)>,
    /// G4 round 29: the unannotated actor message parameters among them.
    actor_param_vars: Vec<(Span, Type)>,
    /// G4 round 29: every unannotated `let`'s type, judged once checking is done.
    let_f32_checks: Vec<(Span, Type)>,
    /// G4 round 30: the scope depth outside each enclosing threaded `parallel for` body.
    parallel_for_depths: Vec<usize>,
    /// G4 round 31: indirect writes out of a threaded `parallel for`. `pw_facts`: (function or
    /// method name, root variable) pairs the body writes in a way its caller sees (an in-place
    /// builtin, or a store through an index); `pw_edges`: (function, root) passed to (callee,
    /// parameter); `pw_closures` / `pw_closure_edges` / `pw_closure_calls`: the same for named
    /// closures and their captures; `pw_lambdas`: the enclosing closures (scope depth, name,
    /// writes a capture); `pw_checks` / `pw_closure_checks`: calls in a threaded body that pass
    /// an outer variable / call an outer closure, judged once every body is checked.
    pw_facts: std::collections::HashSet<(String, String)>,
    pw_edges: Vec<((String, String), (String, String))>,
    pw_closures: std::collections::HashSet<String>,
    pw_closure_edges: Vec<(String, (String, String))>,
    pw_closure_calls: Vec<(String, String)>,
    pw_lambdas: Vec<(usize, Option<String>, bool)>,
    pw_pending_closure: Option<String>,
    pw_checks: Vec<(String, String, Span, String)>,
    pw_closure_checks: Vec<(String, Span)>,
    /// G4 round 32: the parameter names of each named closure (keyed `|fn|name|scope`), and
    /// `let f = w` aliases of a named function (same key).
    pw_closure_params: std::collections::HashMap<String, Vec<String>>,
    pw_fn_alias: std::collections::HashMap<String, String>,
    /// G4 round 34: closures shared with another thread. A closure value referenced inside a
    /// `spawn` / threaded `parallel for` body runs on that thread, and its by-reference
    /// captures (a map written by key, an array grown in place, anything it only reads) are the
    /// SAME values the creating function still holds. `sh_refs`: every local variable reference
    /// (function, name, scope depth, span); `sh_marks`: reference span -> 1 written in place,
    /// 2 rebound / written whole (a closure then owns a moved copy); `sh_argflows`: a reference
    /// passed to (callee, parameter), written if that parameter is; `sh_lams`: closures
    /// (function, span, capture depth); `sh_threads`: thread bodies (function, span, a variable
    /// of lower depth crosses in); `sh_binds`: `let c = |..|` / `c = |..|` (function, name, depth,
    /// closure span); `sh_loops`: loop bodies.
    sh_refs: Vec<(String, String, usize, Span)>,
    sh_marks: std::collections::HashMap<(u32, u32), u8>,
    sh_argflows: Vec<((u32, u32), (String, String))>,
    sh_lams: Vec<(String, Span, usize)>,
    sh_threads: Vec<(String, Span, usize)>,
    sh_binds: Vec<(String, String, usize, Span)>,
    sh_loops: Vec<(String, Span)>,
    /// G4 round 34: values stored into a variable (`let h = H { f: a }`, `h = [a]`, `h.f = a`,
    /// `push(h, a)`): (function, variable, depth, value span) - a closure reaching a thread
    /// through that variable. `sh_callees`: reference spans that are the callee of a call.
    sh_lets: Vec<(String, String, usize, Span)>,
    /// G4 round 35: per `sh_refs` entry, the variable's type and whether it is `let mut`;
    /// named calls (caller, callee, span); calls through a function value (caller, span);
    /// functions used as values; actor handlers (they run on the actor's thread); whether a
    /// function value crosses into an actor message; module-level `let mut` names.
    sh_ref_info: Vec<(Type, bool)>,
    sh_calls: Vec<(String, String, Span)>,
    sh_valcalls: Vec<(String, Span)>,
    sh_fnvals: std::collections::HashSet<String>,
    sh_actor_fns: Vec<String>,
    sh_fn_cross: bool,
    sh_mut_globals: std::collections::HashSet<String>,
    /// G4 round 35: closure literals passed straight to a parameter (literal span, (callee,
    /// parameter)); `parallel for` bodies (run by several workers at once).
    sh_lamflows: Vec<(Span, (String, String))>,
    sh_multi: std::collections::HashSet<(u32, u32)>,
    /// G4 round 35: actor handler parameters (an argument runs on the actor's thread).
    sh_actor_params: Vec<(String, String)>,
    sh_flow_log: Vec<((u32, u32), (String, String))>,
    sh_callees: std::collections::HashSet<(u32, u32)>,
    /// G4-N1: indexes into a container whose type was unknown when checked:
    /// (container, index, result, span).
    deferred_indexes: Vec<(Type, Type, Type, Span)>,
    /// G3-N5/N6: what a generic body does with each type parameter, keyed by
    /// every var id of that parameter (the signature's ids among them).
    generic_reqs: std::collections::HashMap<u32, Vec<GenReq>>,
    /// G4 round 14: every requirement with the type parameter it names and the
    /// item-6 scope of the body it sits in, for the dispatch walk
    /// (`derive_dispatch_reqs`): a method reached through a bound, a `dyn` vtable or
    /// a default method has no call site `check_generic_instantiations` sees.
    req_events: Vec<(Type, GenReq, Option<usize>)>,
    /// Every `req_alias_groups` group of every impl body checked.
    all_alias_groups: Vec<Vec<u32>>,
    /// G4 round 14: the methods a trait default body calls on `self`, by the default's
    /// `own_cap_var` (an implementer inherits the default with the same id).
    default_self_calls: std::collections::HashMap<u32, Vec<String>>,
    /// The `own_cap_var` of the default method body being checked.
    current_default_cap: Option<u32>,
    /// G4 round 18: identifier spans where a trait default method may use its
    /// own `Self` value (a method receiver, a `let` / assignment value, a
    /// `return`, a bare statement). Any other use is E0110.
    default_self_ok: std::collections::HashSet<Span>,
    /// G4 round 20: traits with a method taking `Self` other than as the
    /// receiver (trait -> method). Such a trait cannot be `dyn`: through `dyn`
    /// the argument was another impl's box read as the receiver's struct.
    self_param_traits: std::collections::HashMap<String, String>,
    /// G4 round 23: per trait method, for each non-receiver parameter and the
    /// return: (mentions `Self`, mentions `dyn <this trait>`), from the AST. In
    /// the resolved signature both are `dyn <trait>`; impl conformance needs
    /// to tell them apart.
    trait_slots: std::collections::HashMap<(String, String), (Vec<(bool, bool)>, (bool, bool))>,
    /// G4 round 23: closures being checked (a `return` inside one is not a
    /// `dyn` boxing site).
    lambda_depth: u32,
    /// G4 round 24: expressions whose value holds a `dyn` (directly, in a
    /// container, or in a struct / enum field), with their type.
    dyn_print_spans: std::collections::HashMap<Span, Type>,
    /// Method calls on a generic struct / enum receiver: (callee `own_cap_var`, method,
    /// receiver, item-6 scope, span); the ones that reach a default method are
    /// dispatches into the implementer's methods (`derive_dispatch_reqs`).
    recv_method_calls: Vec<(u32, String, Type, Option<usize>, Span)>,
    /// G3-N5/N6: every instantiation of a generic signature: its var map, the
    /// call span, and the rigid ids of the generic body it sits in (if any).
    /// The caller's type parameters, as groups of ids that stand for one parameter.
    generic_insts: Vec<(std::collections::HashMap<u32, u32>, Span, Vec<Vec<u32>>)>,
    /// Nesting depth of enclosing `unsafe { }` blocks. Raw-pointer dereference
    /// is only permitted when this is > 0 (else E0500).
    unsafe_depth: u32,
    /// Actor handlers declared with a non-void return type, keyed by
    /// (actor name, handler name) -> declared return type. Actor dispatch is
    /// genuinely asynchronous (each actor runs on its own OS thread; sends
    /// enqueue into a mailbox with no reply channel -- see
    /// kryos-rt/src/actor.rs), so a handler's return value can never reach
    /// the call site. The handler BODY still type-checks against its
    /// declared return (so `fn add(x: i64) -> i64 { return memory }` is
    /// valid Kryos, matching docs/09-concurrency.md), but calling it is
    /// rejected here rather than silently threading back 0 (the previous
    /// bug: the call-site FunctionSig.ret was wrongly set to the declared
    /// type even though codegen discards the actual return).
    actor_nonvoid_handlers: std::collections::HashMap<(String, String), Type>,
    /// Set by `Stmt::Let` just before checking a Lambda-valued initializer
    /// (`let name = |...| { ... }`, which is also what a nested/local named
    /// `fn name(...) { ... }` desugars to in the parser). Consumed once by
    /// the very next `Expr::Lambda` check, which pre-binds `name` to its own
    /// (still-inferring) Function type in the ENCLOSING scope before pushing
    /// the lambda's body scope -- so a self-recursive call inside the body
    /// resolves instead of raising E0102 "undefined variable". Mirrors the
    /// top-level two-pass model (signatures collected before any body is
    /// checked) for this one nested/let-bound case.
    pending_self_recursive_name: Option<String>,
    /// Spans of array-literal expressions whose declared/parameter type is
    /// SPECIFICALLY `[dyn Trait]` (an array of a `dyn` element), which
    /// `reject_dyn_in_container` already rejects with E0110 before the
    /// literal is ever inferred. Consulted by `Expr::ArrayLiteral` to skip
    /// its normal pairwise element-unification: forcing `[A{}, B{}]`'s
    /// elements to unify with each other produced a second, confusing
    /// `E0100 type mismatch: expected A, found B` on top of the real E0110
    /// -- noise, since the annotation was already rejected as unsupported
    /// and the elements were never supposed to be the SAME concrete type.
    /// Populated by `Stmt::Let` from the raw (pre-resolution) `TypeExpr`, so
    /// this is narrowly scoped to the dyn-in-array shape specifically --
    /// NOT to "any annotation that happened to resolve to Type::Error"
    /// (e.g. a plain unknown-type-name annotation over a genuinely
    /// mismatched array literal must keep BOTH diagnostics).
    suppress_array_elem_unify: std::collections::HashSet<Span>,
    /// Array literals, `if`s and `match`es whose integer type the context gives (an annotation,
    /// a parameter): `typed_int_join` does not judge them.
    typed_join_lits: std::collections::HashSet<Span>,
    /// The `if`s (keyed by their then-block span) and `match`es (keyed by their first arm's span)
    /// whose integer type the context gives: exported under `JOIN_CTX_FILE` so the MIR keeps the
    /// context's typing for them instead of the order-independent join (the MIR lowers a match
    /// from its arms, without the match's own span).
    ctx_join_keys: std::collections::HashSet<Span>,
    /// `(function_name, param_index)` pairs whose DECLARED param type was
    /// rejected by `reject_dyn_in_container` (a `[dyn Trait]`/`(dyn Trait,
    /// ..)` container annotation, already reported as E0110 at the
    /// function's own declaration) and therefore resolved to `Type::Error`
    /// in `FunctionSig.params`. `FunctionSig` only stores the final
    /// resolved `Type`, with no way to tell "this Error came from a
    /// rejected dyn container" apart from "this Error came from an
    /// unrelated unknown-type-name annotation" at a later call site -- so
    /// this side table is populated once, at the point the raw `TypeExpr`
    /// is still available (signature registration), and consulted by the
    /// call-argument checker to decide whether an array-literal ARGUMENT
    /// passed for that exact parameter should skip its own pairwise
    /// element-unify (mirrors `suppress_array_elem_unify`'s already-fixed
    /// `let x: [dyn Trait] = [A{}, B{}]` case, extended to a call site:
    /// `use_handlers([A{}, B{}])`). Narrowly scoped to this one param
    /// identity, not to "any Type::Error param", so an unrelated genuinely
    /// mismatched array literal passed to a DIFFERENT opaque-typed param
    /// keeps both diagnostics.
    dyn_container_reject_params: std::collections::HashSet<(String, usize)>,

    /// LEDGER item 6: `(function name, param index)` of every free-function
    /// parameter annotated literally `any` that the body uses ONLY as the
    /// haystack of `contains(p, ..)`. That read is correct for a `str` payload
    /// (pinned by `contains_any_param_str`), so a `str` argument stays accepted
    /// there; every other use of an `any` param prints the raw pointer.
    any_str_safe_params: std::collections::HashSet<(String, usize)>,
    /// LEDGER item 6: addresses of the statements that yield a fn / method /
    /// handler body's IMPLICIT value (the last statement of the body, recursing
    /// through a trailing if/elif/else or try/catch). The tail is never unified
    /// against the declared return type, so a `str` tail of a `-> any` fn needs
    /// its own record. Keyed by address.
    fn_tail_stmts: std::collections::HashSet<usize>,
    /// LEDGER item 6: every store into a slot that is, or contains, `any`.
    any_events: Vec<AnyEvent>,
    /// LEDGER item 6: every instantiation of a generic declaration.
    any_sites: Vec<AnySite>,
    /// LEDGER item 6: the generic declarations whose bodies were checked.
    any_scopes: Vec<AnyScope>,
    /// LEDGER item 6: method calls on a bounded generic parameter.
    any_dispatches: Vec<AnyDispatch>,
    /// G4 round 3: annotated module-level `let`s whose initializer named a
    /// declaration made later in the file (typed `Type::Error` with its E0102
    /// suppressed). Their store is judged once every declaration is known.
    deferred_global_any: Vec<(Type, Expr, Span, AnyStore)>,
    /// G4 round 4: operands consumed as a heap handle (indexed, a field or
    /// method receiver, iterated, a dereferencing builtin's argument). One
    /// whose type is still `any` at the end of the check is E0110.
    any_operands: Vec<(Type, Span, String)>,
    /// G4 round 4: binary operands; an `any` beside a heap-handle operand
    /// (`"pre" + a`, `s == a`) is used as that handle.
    any_binops: Vec<(Type, Type, Span)>,
    /// G4 round 5: `as` casts whose source or target was not yet known (or
    /// was `any`) when checked; judged against the closed cast set at the end.
    pending_casts: Vec<(Type, Type, Span)>,
    /// LEDGER item 6: what each call-site type var was bound to through the
    /// arguments (see `AnyWitness`).
    any_witnesses: Vec<AnyWitness>,
    /// LEDGER item 6: the entry of `any_scopes` for the body being checked.
    current_any_scope: Option<usize>,
    /// LEDGER item 6: the closure body being checked was typed from the bare
    /// opaque `fn` of a builtin's or the stdlib's own parameter (the `any`
    /// bridge), so its return is not a slot.
    any_ret_exempt: bool,
    /// LEDGER item 6: closure literals (by span) passed for a builtin's or a
    /// stdlib function's parameter, set where the call pushes the expected type
    /// and consumed by `Expr::Lambda`.
    lambda_bridge: std::collections::HashSet<Span>,

    // ── Capability-typed fn values (Stage 1: representation + inference,
    // no enforcement -- docs/capability-effects-spec.md) ──────────────
    /// Fresh capability-row variable ids collected while resolving a
    /// SINGLE declaration's own signature (`resolve_type_expr` pushes one
    /// entry per `TypeExpr::Function` it resolves, top-level or nested
    /// inside a container/generic arg). Drained by the caller right after
    /// signature resolution into that declaration's `FunctionSig::
    /// generic_cap_var_ids`. Left un-drained (and simply ignored) for
    /// non-declaration resolutions (e.g. a struct field's own type, a
    /// `let` annotation) -- harmless, since nothing else reads this field.
    pending_cap_var_ids: Vec<crate::ty::CapVarId>,
    /// One entry per function/lambda body CURRENTLY being checked (a
    /// stack because bodies nest: a lambda literal inside a function
    /// body inside another lambda...). Every gated-builtin call and every
    /// call through a resolved `Type::Function` value unions its
    /// `caps`/required bits into `.last_mut()`. Popped and used to
    /// finalize that body's own inferred row when the body finishes.
    cap_accum_stack: Vec<crate::ty::CapRow>,
    /// State-field names of the actor whose handler body is currently being
    /// checked, restricted to fields whose type CONTAINS a function anywhere.
    /// Empty outside an actor handler.
    ///
    /// Reading one of these fields yields `CapRow::Unknown`, never the
    /// declaration's row var. An actor's state is mutable storage that ANY
    /// handler may write at ANY prior dispatch, so the closure sitting in a
    /// fn-bearing state field at a given call site is genuinely not knowable
    /// statically -- exactly the condition `CapRow::Unknown` exists for. The
    /// capability checker already takes this stance for `self.<field>()` (see
    /// `resolve_actor_self_field_invoke_caps`); this is the same rule applied
    /// to the row.
    current_actor_fn_state_fields: std::collections::HashSet<String>,
    /// The actor whose handler body is being checked (G4-V6). Only its own
    /// handlers may read or destructure its state; a user `impl`/trait block
    /// on the actor type sets `current_self_type` but not this.
    current_actor_handler: Option<String>,
    /// `KRYOS_DUMP_FN_EFFECTS=1` debug dump, read once at construction.
    /// When set, every declared function and lambda literal's FINAL
    /// (fully `resolve_cap_row`-resolved) capability row is recorded here
    /// as it finishes checking, and `kryos-driver` prints it after the
    /// whole module is checked -- ground truth for verifying the
    /// inference against, per this stage's acceptance criteria.
    dump_fn_effects: bool,
    /// `(label, span, row)` entries recorded when `dump_fn_effects` is on.
    /// `row` is recorded RAW (not yet `resolve_cap_row`-resolved) since
    /// more bindings can still land after this entry is pushed (e.g. an
    /// earlier function referencing a later one); the actual dump output
    /// resolves each entry's row once, at the very end of the whole
    /// module (see `TypeChecker::dump_fn_effects_report`).
    pub cap_effects_log: Vec<(String, Span, crate::ty::CapRow)>,
    /// One shared, permanently-empty-bound capability-row var used as
    /// EVERY compiler-builtin `FunctionSig`'s `own_cap_var`. A builtin
    /// referenced as a first-class value therefore always displays `{}`
    /// via this field -- the REAL gated-capability charge for a builtin
    /// CALL is applied separately, by name, at the call site
    /// (`accumulate_builtin_call`, reusing `kryos_capabilities::model::
    /// required_capability_for_builtin` directly) rather than by encoding
    /// per-builtin capability info into all ~200 registrations below,
    /// which would duplicate that table's maintenance burden a second
    /// time in this crate.
    builtin_cap_var: crate::ty::CapVarId,
    /// Span of the bare identifier currently being inferred as the CALLEE of a
    /// call. A compiler builtin has no function body to take the address of, so
    /// the identifier arm rejects a builtin named anywhere else (`let f = exit`).
    callee_ident_span: Option<Span>,
    /// The (`deny!` statement, capability) pairs already reported, so the
    /// verdict taken when the module is done (`settle_denies`) does not repeat
    /// one the block reported when it was checked.
    denies_reported: std::collections::HashSet<(Span, String)>,
    /// The trait whose default method body is being checked right now. Inside it
    /// `self` is typed as the trait (the body is checked once for every
    /// implementer), but it is not a `dyn` value: see `reference_trait_dispatch`.
    trait_default_self: Option<String>,
    /// The type each non-generic `type` alias resolved to when it was declared.
    /// An alias is its expansion at every use (`freshen_alias_rows`): the row
    /// vars written into it are not shared between the uses.
    type_alias_types: std::collections::HashMap<String, Type>,
    /// The call sites accepted as builtin method sugar (`xs.len()` as `len(xs)`),
    /// handed back with the diagnostics so `elaborate_builtin_methods` can rewrite
    /// them into ordinary calls before any later pass sees them. See
    /// `builtin_methods.rs`.
    builtin_sugar: BuiltinMethodSugar,
    /// Address of the top-level declaration being registered or checked right now
    /// (0 outside one): the part of a sugared call's identity that tells two
    /// modules' same-span calls apart. Set by the OUTERMOST `register_decl` /
    /// `check_decl` only.
    cur_decl_addr: usize,
    /// Span file id of the top-level declaration being checked (B9: is this
    /// the stdlib's own code?).
    cur_decl_file: Option<u32>,
    /// Stdlib structs annotated `@opaque`: runtime handles (a heap address, a
    /// descriptor, a native token) whose fields only the stdlib may touch.
    opaque_structs: std::collections::HashSet<String>,
    /// First argument of the call being checked whose type is already known: the
    /// receiver of a sugared method call, typed once as the receiver and not again
    /// as `args[0]` of the call it is rewritten to (typing it twice would double a
    /// chain's work at every link). Keyed by the address of that argument in the
    /// synthesized call, consumed by `infer_call_arg`.
    pretyped_first_arg: Option<(usize, Type)>,
}

/// How much of every per-pass record a checking pass of `check_module` had filed
/// when it started, so a pass whose output is thrown away (the call-graph-order
/// pass) can be rolled back. See `TypeChecker::pass_marks`.
struct PassMarks {
    diagnostics: usize,
    denies: (usize, usize),
    log: usize,
    exported: usize,
    unbindable: usize,
    bridge: usize,
    /// `(any_events, any_sites, any_scopes, any_witnesses, any_dispatches)` -- the item-6 records, see `AnyEvent`.
    any: (usize, usize, usize, usize, usize),
}

// ── LEDGER item 6: the `any`-slot rule ───────────────────────────────────────
//
// `any` is erased to a bare i64 at runtime with NO type tag (item 6, an ABI-
// blocked design note: a tagged `any` is not on the table). A `str` handle is
// i64-shaped, so it survives the erasure but renders as a raw pointer when read
// back through `to_string`/`println`/interpolation; `bool` (i1) and `f64`/`f32`
// are not i64-shaped, so they are reinterpreted. The compiler therefore must
// never let a value of those four types INTO a slot whose declared type is, or
// contains, `any`.
//
// ONE rule, applied wherever a value is stored into a declared slot: every such
// site records an `AnyEvent` (slot type, value type, span, kind) and the
// end-of-check pass `report_any_flows` judges them all with ONE structural walk
// (`any_flow`). An event whose value type is a generic parameter of the
// enclosing declaration cannot be judged where it is written (the body is
// checked once, `T` unbound); it stays pending, and every instantiation of the
// declaration (`AnySite`, recorded where the checker freshens the signature)
// substitutes the concrete types and judges the same event again -- the
// post-monomorphization check, at the instantiating call site, with the store's
// own span attached. A chain of generic callers hands the pending event up until
// a concrete caller closes it.

/// How a value reaches a slot whose declared type is, or contains, `any`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnyStore {
    /// A call argument. `root`: a bare `any` PARAMETER is itself a checked slot
    /// (a user function, method, trait method or closure; the polymorphic
    /// builtins and the stdlib's own `any` bridge API are not). `str_ok`: the
    /// parameter is used only as the haystack of `contains(p, ..)`, which is
    /// correct for a `str` (pinned by `contains_any_param_str`).
    Arg { root: bool, str_ok: bool },
    /// `return v`, and the implicit tail of a function or closure body.
    Ret,
    /// `let [mut] x: any = v`.
    LetAny,
    /// `let x: <type containing any> = v` (`[any]`, `(any, i64)`, `Wrap<any>`,
    /// `fn() -> any`). Only `str` counts here: `let a: [any] = [1.5, 2.5]` read
    /// back through an `f64` target is a pinned working shape
    /// (`tests/conformance/conf_data.kry`); a `bool`/`f64`/`f32` is rejected at
    /// every boundary that passes the erased value on (call, return, field,
    /// assignment, variant payload).
    LetAnn,
    /// `place = v` (a local, a field, an element).
    Assign,
    /// `S { field: v }`.
    Field,
    /// `E.V(v)` for a user enum whose variant payload is, or contains, `any`.
    Variant,
    /// `v as any`. A `bool`/`f64`/`f32` is CONVERTED by the cast (`2.5 as any` is `2`,
    /// like `2.5 as i64`), so only a `str` handle, which the cast reinterprets, counts.
    Cast,
}

/// What a store kind counts as an erasing flow.
#[derive(Clone, Copy)]
struct AnyPolicy {
    /// `bool`/`f64`/`f32` count (they are reinterpreted, not converted).
    scalars: bool,
    /// A bare `any` at the ROOT of the slot is a checked slot.
    root: bool,
    /// A `str` at the ROOT of the slot is accepted.
    root_str_ok: bool,
}

impl AnyStore {
    fn policy(self) -> AnyPolicy {
        match self {
            AnyStore::Arg { root, str_ok } => AnyPolicy {
                scalars: true,
                root,
                root_str_ok: str_ok,
            },
            AnyStore::LetAnn | AnyStore::Cast => AnyPolicy {
                scalars: false,
                root: true,
                root_str_ok: false,
            },
            _ => AnyPolicy {
                scalars: true,
                root: true,
                root_str_ok: false,
            },
        }
    }

    fn what(self) -> &'static str {
        match self {
            AnyStore::Arg { .. } => "an argument",
            AnyStore::Ret => "a return value",
            AnyStore::LetAny | AnyStore::LetAnn => "a `let` binding",
            AnyStore::Assign => "an assignment",
            AnyStore::Field => "a struct field",
            AnyStore::Variant => "an enum variant payload",
            AnyStore::Cast => "a cast",
        }
    }
}

/// The verdict of walking one `(slot, value)` pair.
enum AnyFlow {
    Clean,
    /// A generic parameter of the enclosing declaration reaches an `any`
    /// position: undecidable until the declaration is instantiated.
    Pending,
    /// `Bad(t, false)`: this `str`/`bool`/`f64`/`f32` reaches an `any`
    /// position. `Bad(t, true)`: an erased `any` value reaches a slot of the
    /// heap-handle type `t` (G4 round 3).
    Bad(Type, bool),
}

/// One store of a value into a declared slot that is, or contains, `any`.
struct AnyEvent {
    slot: Type,
    val: Type,
    span: Span,
    kind: AnyStore,
    /// The generic declaration whose body holds the store (index into
    /// `any_scopes`), `None` outside one.
    scope: Option<usize>,
}

/// One instantiation of a generic declaration: where the checker freshened its
/// signature (a call), with what it bound each template var to. `callee` is the
/// declaration's `own_cap_var`, unique per declaration.
struct AnySite {
    callee: u32,
    map: Vec<(u32, Type)>,
    span: Span,
    scope: Option<usize>,
}

/// What one call argument bound a call-site type var to. `fn put<T>(xs: [T],
/// v: T)` called as `put(any_array, "hi")` binds `T` to `any` through the
/// container (the unifier lets `any` meet everything and binds nothing) and then
/// stores `"hi"` into it: the container position `[T]` is a nested witness of
/// type `any`, the root position `v: T` a root witness of type `str`.
struct AnyWitness {
    var: u32,
    /// The var is the whole parameter type (a value passed), not a position
    /// inside a container argument.
    root: bool,
    ty: Type,
    span: Span,
    scope: Option<usize>,
}

/// A method call on a value whose type is a BOUNDED generic parameter (`s.put()`
/// in `fn go<S: Sink>(s: S)`): the callee is the impl of the bound trait for
/// whatever `S` is instantiated with, which only the instantiation can name. The
/// same record stands for a generic-struct value coerced to `dyn Trait`
/// (`go(W { v: "hi" })` with `fn go(s: dyn Sink)`): the vtable holds the impl's
/// method for `W<str>`, one record per trait method.
struct AnyDispatch {
    method: String,
    recv: Type,
    scope: Option<usize>,
    /// Where the dispatch is written (the span a non-generic `dyn` coercion is
    /// reported at).
    span: Span,
}

/// A generic declaration whose body was checked: the template vars its events
/// mention (the signature's own, plus the impl target's struct/enum definition
/// vars, which `self.field` reads carry) and the body-local aliases of them
/// (`let y: T` in the body resolves `T` to a fresh var, not the signature's).
struct AnyScope {
    key: u32,
    name: String,
    canon: Vec<u32>,
    aliases: Vec<(u32, u32)>,
}

/// How deep the item-6 judge follows a chain of instantiations (generic callers, dispatches,
/// the generic declarations a dispatched method calls). Every distinct (declaration, types)
/// pair is judged once, so only polymorphic recursion (`f<T>(x: T) { f([x]) }`, whose type
/// grows at every level and which the MIR monomorphizer rejects) ever reaches the limit.
const ANY_DEPTH_LIMIT: usize = 64;

/// The end-of-check judge of the item-6 records (`TypeChecker::report_any_flows`).
struct AnyJudge<'a> {
    engine: &'a InferenceEngine,
    env: &'a TypeEnv,
    scopes: &'a [AnyScope],
    sites: &'a [AnySite],
    events: &'a [AnyEvent],
    dispatches: &'a [AnyDispatch],
    /// Event indices by the scope holding the store.
    events_by_scope: std::collections::HashMap<usize, Vec<usize>>,
    dispatches_by_scope: std::collections::HashMap<usize, Vec<usize>>,
    /// Scope index by the declaration's `own_cap_var`.
    scope_by_key: std::collections::HashMap<u32, usize>,
    /// Per scope: the representative of each of its template vars (and of their
    /// body-local aliases) after unification, back to the canonical var.
    renames: Vec<std::collections::HashMap<u32, Type>>,
    /// Per scope: its canonical template vars.
    tvs: Vec<std::collections::HashSet<u32>>,
    /// Instantiation sites by the declaration they instantiate.
    by_callee: std::collections::HashMap<u32, Vec<usize>>,
    /// Instantiation sites by the generic declaration whose body holds the call.
    sites_by_scope: std::collections::HashMap<usize, Vec<usize>>,
    no_tv: std::collections::HashSet<u32>,
    /// `TypeChecker::default_self_calls` (set by the round-14 requirement walk only).
    default_calls: std::collections::HashMap<u32, Vec<String>>,
}

impl<'a> AnyJudge<'a> {
    fn new(
        engine: &'a InferenceEngine,
        env: &'a TypeEnv,
        scopes: &'a [AnyScope],
        sites: &'a [AnySite],
        events: &'a [AnyEvent],
        dispatches: &'a [AnyDispatch],
    ) -> Self {
        let renames = scopes
            .iter()
            .map(|sc| {
                let mut m = std::collections::HashMap::new();
                for &c in &sc.canon {
                    if let Type::Var(r) = engine.resolve(&Type::Var(c)) {
                        m.insert(r, Type::Var(c));
                    }
                }
                for &(a, c) in &sc.aliases {
                    if let Type::Var(r) = engine.resolve(&Type::Var(a)) {
                        m.entry(r).or_insert(Type::Var(c));
                    }
                }
                m
            })
            .collect();
        let tvs = scopes
            .iter()
            .map(|sc| sc.canon.iter().copied().collect())
            .collect();
        let mut by_callee: std::collections::HashMap<u32, Vec<usize>> =
            std::collections::HashMap::new();
        let mut sites_by_scope: std::collections::HashMap<usize, Vec<usize>> =
            std::collections::HashMap::new();
        for (i, s) in sites.iter().enumerate() {
            by_callee.entry(s.callee).or_default().push(i);
            if let Some(sc) = s.scope {
                sites_by_scope.entry(sc).or_default().push(i);
            }
        }
        let mut events_by_scope: std::collections::HashMap<usize, Vec<usize>> =
            std::collections::HashMap::new();
        for (i, e) in events.iter().enumerate() {
            if let Some(sc) = e.scope {
                events_by_scope.entry(sc).or_default().push(i);
            }
        }
        let mut dispatches_by_scope: std::collections::HashMap<usize, Vec<usize>> =
            std::collections::HashMap::new();
        for (i, d) in dispatches.iter().enumerate() {
            if let Some(sc) = d.scope {
                dispatches_by_scope.entry(sc).or_default().push(i);
            }
        }
        let scope_by_key = scopes
            .iter()
            .enumerate()
            .map(|(i, sc)| (sc.key, i))
            .collect();
        Self {
            engine,
            env,
            scopes,
            sites,
            events,
            dispatches,
            events_by_scope,
            dispatches_by_scope,
            scope_by_key,
            renames,
            tvs,
            by_callee,
            sites_by_scope,
            no_tv: std::collections::HashSet::new(),
            default_calls: std::collections::HashMap::new(),
        }
    }

    /// The impl method dispatch record `di` reaches under `map` (written in scope
    /// `k`), and the map of that method's template vars to the receiver's types.
    fn dispatch_target(
        &self,
        di: usize,
        k: Option<usize>,
        map: &std::collections::HashMap<u32, Type>,
    ) -> Option<(usize, std::collections::HashMap<u32, Type>)> {
        let d = &self.dispatches[di];
        let recv = TypeChecker::any_subst(&self.canon(&d.recv, k), map);
        self.method_target(&recv, &d.method)
    }

    /// Every method body a call of `method` on `recv` runs: the method itself, and
    /// when it is an inherited trait default, the methods its body calls on `self`.
    fn method_targets(
        &self,
        recv: &Type,
        method: &str,
    ) -> Vec<(usize, std::collections::HashMap<u32, Type>)> {
        let (Type::Struct { name: tname, .. } | Type::Enum { name: tname, .. }) = recv else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut todo = vec![method.to_string()];
        let mut done: std::collections::HashSet<String> = std::collections::HashSet::new();
        while let Some(m) = todo.pop() {
            if !done.insert(m.clone()) {
                continue;
            }
            if let Some(t) = self.method_target(recv, &m) {
                out.push(t);
            }
            if let Some(sig) = self.env.lookup_method(tname, &m) {
                if let Some(calls) = self.default_calls.get(&sig.own_cap_var) {
                    todo.extend(calls.iter().cloned());
                }
            }
        }
        out
    }

    /// The impl method a call of `method` on the concrete receiver `recv` reaches,
    /// and the map of that method's template vars to the receiver's types.
    fn method_target(
        &self,
        recv: &Type,
        method: &str,
    ) -> Option<(usize, std::collections::HashMap<u32, Type>)> {
            let (tname, targs) = match recv {
                Type::Struct { name, generics } | Type::Enum { name, generics } => {
                    (name.as_str(), generics)
                }
                _ => return None,
            };
            let Some(sig) = self.env.lookup_method(tname, method) else {
                return None;
            };
            let Some(&m) = self.scope_by_key.get(&sig.own_cap_var) else {
                return None;
            };
            let mut map_m: std::collections::HashMap<u32, Type> = std::collections::HashMap::new();
            let def_ids = self
                .env
                .lookup_struct(tname)
                .map(|x| x.generic_var_ids.clone())
                .or_else(|| self.env.lookup_enum(tname).map(|x| x.generic_var_ids.clone()));
            if let Some(ids) = def_ids {
                if ids.len() == targs.len() {
                    for (id, g) in ids.iter().zip(targs.iter()) {
                        map_m.insert(*id, g.clone());
                    }
                }
            }
            if let Some((_, self_ty)) = sig.params.first() {
                let mut w = Vec::new();
                TypeChecker::generic_witnesses(self_ty, recv, true, &mut w);
                for (var, _, ty) in w {
                    map_m.entry(var).or_insert(ty);
                }
                // A bare `self` of a generic impl is checked as the target with the
                // impl's leading signature vars (G4 round 13/14), so those stand for
                // the receiver's type arguments, position by position.
                if matches!(self_ty, Type::Struct { generics, .. } | Type::Enum { generics, .. } if generics.is_empty())
                    && sig.generic_var_ids.len() >= targs.len()
                {
                    for (id, g) in sig.generic_var_ids.iter().zip(targs.iter()) {
                        map_m.entry(*id).or_insert_with(|| g.clone());
                    }
                }
            }
            Some((m, map_m))
    }

    /// G4 round 14: walk the instantiations of scope `k` under `map` the way
    /// `judge_scope` does, collecting each requirement (`GenReq`) of the bodies it
    /// reaches with the type its parameter is instantiated with. `via` turns true
    /// once the walk passes a dispatch (a method reached through a bound, a `dyn`
    /// vtable or a default method); before that, a chain of direct generic calls is
    /// `check_generic_instantiations`'s.
    #[allow(clippy::too_many_arguments)]
    fn req_walk(
        &self,
        k: usize,
        map: &std::collections::HashMap<u32, Type>,
        at: Span,
        via: bool,
        depth: usize,
        reqs_by_scope: &std::collections::HashMap<usize, Vec<usize>>,
        req_events: &[(Type, GenReq, Option<usize>)],
        seen: &mut std::collections::HashSet<String>,
        hits: &mut Vec<(usize, Type)>,
    ) {
        if depth >= ANY_DEPTH_LIMIT {
            hits.push((usize::MAX, Type::Error));
            return;
        }
        let mut pairs: Vec<(u32, String)> =
            map.iter().map(|(v, t)| (*v, format!("{t:?}"))).collect();
        pairs.sort();
        if !seen.insert(format!("R{k}|{pairs:?}|{via}")) {
            return;
        }
        if via {
            if let Some(list) = reqs_by_scope.get(&k) {
                for &ri in list {
                    let t = TypeChecker::any_subst(&self.canon(&req_events[ri].0, Some(k)), map);
                    hits.push((ri, t));
                }
            }
        }
        if let Some(ds) = self.dispatches_by_scope.get(&k) {
            for &di in ds {
                let d = &self.dispatches[di];
                let recv = TypeChecker::any_subst(&self.canon(&d.recv, Some(k)), map);
                for (m, map_m) in self.method_targets(&recv, &d.method) {
                    self.req_walk(m, &map_m, at, true, depth + 1, reqs_by_scope, req_events, seen, hits);
                }
            }
        }
        if let Some(list) = self.sites_by_scope.get(&k) {
            for &si in list {
                let site = &self.sites[si];
                let Some(&c) = self.scope_by_key.get(&site.callee) else {
                    continue;
                };
                let map_c: std::collections::HashMap<u32, Type> = site
                    .map
                    .iter()
                    .map(|(old, img)| (*old, TypeChecker::any_subst(&self.canon(img, Some(k)), map)))
                    .collect();
                self.req_walk(c, &map_c, at, via, depth + 1, reqs_by_scope, req_events, seen, hits);
            }
        }
    }

    /// The method calls on a bounded generic parameter inside declaration `k`,
    /// judged under one instantiation of `k` (`map`: k's template vars to the
    /// types they were bound to, written in `owner`'s terms): the receiver is now
    /// a concrete `Wrap<str>`, so the trait's impl method for it is known, and
    /// the stores in ITS body are judged with the receiver's type arguments.
    #[allow(clippy::too_many_arguments)]
    fn dispatch(
        &self,
        k: usize,
        map: &std::collections::HashMap<u32, Type>,
        owner: Option<usize>,
        at: Span,
        depth: usize,
        seen: &mut std::collections::HashSet<String>,
        reported: &mut std::collections::HashSet<(Span, Span)>,
        out: &mut Vec<Diagnostic>,
    ) {
        if depth >= ANY_DEPTH_LIMIT {
            Self::too_deep(at, reported, out);
            return;
        }
        let Some(ds) = self.dispatches_by_scope.get(&k) else {
            return;
        };
        for &di in ds {
            self.dispatch_one(di, Some(k), map, owner, at, depth, seen, reported, out);
        }
    }

    /// One dispatch record `di` (written in scope `k`, `None` outside any generic
    /// declaration), judged under `map`.
    #[allow(clippy::too_many_arguments)]
    fn dispatch_one(
        &self,
        di: usize,
        k: Option<usize>,
        map: &std::collections::HashMap<u32, Type>,
        owner: Option<usize>,
        at: Span,
        depth: usize,
        seen: &mut std::collections::HashSet<String>,
        reported: &mut std::collections::HashSet<(Span, Span)>,
        out: &mut Vec<Diagnostic>,
    ) {
        if depth >= ANY_DEPTH_LIMIT {
            Self::too_deep(at, reported, out);
            return;
        }
        if let Some((m, map_m)) = self.dispatch_target(di, k, map) {
            let tag = format!("d{di}@{}:{}", at.start, at.end);
            self.judge_scope(m, &map_m, owner, at, &tag, depth, seen, reported, out);
        }
    }

    /// Instantiate the declaration scope `m` under `map_m` (its canonical template
    /// vars to concrete types, written in `owner`'s terms) the way a monomorphizer
    /// would: judge the stores in its body, the dispatches it makes, and the stores
    /// of every generic declaration it calls, with the arguments it passes them.
    /// The calls need this because a dispatch (a method reached through a bound or
    /// a `dyn` vtable) has no call site of its own for the upward walk
    /// (`instantiate`) to start from.
    #[allow(clippy::too_many_arguments)]
    fn judge_scope(
        &self,
        m: usize,
        map_m: &std::collections::HashMap<u32, Type>,
        owner: Option<usize>,
        at: Span,
        tag: &str,
        depth: usize,
        seen: &mut std::collections::HashSet<String>,
        reported: &mut std::collections::HashSet<(Span, Span)>,
        out: &mut Vec<Diagnostic>,
    ) {
        if depth >= ANY_DEPTH_LIMIT {
            Self::too_deep(at, reported, out);
            return;
        }
        // One scope instantiated twice with the same types (two paths of calls reach it) is
        // judged once: what it reports does not depend on the path.
        let mut pairs: Vec<(u32, String)> =
            map_m.iter().map(|(k, v)| (*k, format!("{v:?}"))).collect();
        pairs.sort();
        if !seen.insert(format!("S{m}|{pairs:?}|{}:{}", at.start, at.end)) {
            return;
        }
        if let Some(evs) = self.events_by_scope.get(&m) {
            for &ei in evs {
                let ev = &self.events[ei];
                let slot2 = TypeChecker::any_subst(&self.canon(&ev.slot, Some(m)), map_m);
                let val2 = TypeChecker::any_subst(&self.canon(&ev.val, Some(m)), map_m);
                if !seen.insert(format!("{tag}|{ei}|{slot2:?}|{val2:?}")) {
                    continue;
                }
                match TypeChecker::any_flow(
                    &slot2,
                    &val2,
                    true,
                    ev.kind.policy(),
                    self.template_vars(owner),
                    0,
                ) {
                    AnyFlow::Bad(bad, out_dir) => {
                        if reported.insert((at, ev.span)) {
                            out.push(TypeChecker::any_diag(
                                ev.kind,
                                &bad,
                                at,
                                Some((ev.span, self.scopes[m].name.as_str())),
                                TypeChecker::type_has_fn(&slot2) || TypeChecker::type_has_fn(&val2),
                            out_dir,
                            ));
                        }
                    }
                    AnyFlow::Pending => {
                        if let Some(up) = owner {
                            self.instantiate(ev, slot2, val2, up, 1, seen, reported, out);
                        }
                    }
                    AnyFlow::Clean => {}
                }
            }
        }
        self.dispatch(m, map_m, owner, at, depth + 1, seen, reported, out);
        if let Some(list) = self.sites_by_scope.get(&m) {
            for &si in list {
                let site = &self.sites[si];
                let Some(&c) = self.scope_by_key.get(&site.callee) else {
                    continue;
                };
                let map_c: std::collections::HashMap<u32, Type> = site
                    .map
                    .iter()
                    .map(|(old, img)| {
                        (*old, TypeChecker::any_subst(&self.canon(img, Some(m)), map_m))
                    })
                    .collect();
                let tag_c = format!("{tag}>{si}");
                self.judge_scope(c, &map_c, owner, at, &tag_c, depth + 1, seen, reported, out);
            }
        }
    }

    /// The chain of instantiations reaching `at` is deeper than the judge follows
    /// (`ANY_DEPTH_LIMIT`): whether it reaches an `any` slot is unknown, which is
    /// rejected, not accepted (a deep chain must not be a way around the rule).
    fn too_deep(
        at: Span,
        reported: &mut std::collections::HashSet<(Span, Span)>,
        out: &mut Vec<Diagnostic>,
    ) {
        if reported.insert((at, at)) {
            out.push(
                Diagnostic::error(format!(
                    "cannot tell whether this reaches an `any` slot -- the chain of generic instantiations behind it is more than {ANY_DEPTH_LIMIT} deep (a polymorphic recursion grows the type at every level), and a chain that cannot be judged is rejected because `any` is erased to a bare i64 with no type tag. Flatten the chain or give the slot its concrete type."
                ))
                .with_label(at, "instantiation chain too deep to judge")
                .with_code(kryos_errors::codes::E0110),
            );
        }
    }

    /// `ty` resolved through the final substitution, its template vars named by
    /// their canonical ids in `scope`.
    fn canon(&self, ty: &Type, scope: Option<usize>) -> Type {
        let r = self.engine.resolve(ty);
        match scope {
            Some(i) => TypeChecker::any_subst(&r, &self.renames[i]),
            None => r,
        }
    }

    fn template_vars(&self, scope: Option<usize>) -> &std::collections::HashSet<u32> {
        match scope {
            Some(i) => &self.tvs[i],
            None => &self.no_tv,
        }
    }

    /// Re-judge the pending event `ev` (its `slot`/`val` written over the
    /// template vars of `scope`) under every instantiation of that declaration.
    /// Still pending after the substitution -- the call sits in a generic
    /// declaration itself -- it goes up to that declaration's own callers.
    #[allow(clippy::too_many_arguments)]
    fn instantiate(
        &self,
        ev: &AnyEvent,
        slot: Type,
        val: Type,
        scope: usize,
        depth: usize,
        seen: &mut std::collections::HashSet<String>,
        reported: &mut std::collections::HashSet<(Span, Span)>,
        out: &mut Vec<Diagnostic>,
    ) {
        // Polymorphic recursion (`f<T>(x: T) { f([x]) }`) grows the type at every
        // level; a chain this deep cannot be judged, which is not a pass.
        if depth >= ANY_DEPTH_LIMIT {
            Self::too_deep(ev.span, reported, out);
            return;
        }
        let Some(list) = self.by_callee.get(&self.scopes[scope].key) else {
            return;
        };
        let name = ev
            .scope
            .map(|i| self.scopes[i].name.as_str())
            .unwrap_or("this declaration");
        for &si in list {
            let site = &self.sites[si];
            let map: std::collections::HashMap<u32, Type> = site
                .map
                .iter()
                .map(|(old, img)| (*old, self.canon(img, site.scope)))
                .collect();
            let slot2 = TypeChecker::any_subst(&slot, &map);
            let val2 = TypeChecker::any_subst(&val, &map);
            if !seen.insert(format!("{si}|{slot2:?}|{val2:?}")) {
                continue;
            }
            match TypeChecker::any_flow(
                &slot2,
                &val2,
                true,
                ev.kind.policy(),
                self.template_vars(site.scope),
                0,
            ) {
                AnyFlow::Bad(bad, out_dir) => {
                    if reported.insert((site.span, ev.span)) {
                        out.push(TypeChecker::any_diag(
                            ev.kind,
                            &bad,
                            site.span,
                            Some((ev.span, name)),
                            TypeChecker::type_has_fn(&slot2) || TypeChecker::type_has_fn(&val2),
                            out_dir,
                        ));
                    }
                }
                AnyFlow::Pending => {
                    if let Some(up) = site.scope {
                        self.instantiate(ev, slot2, val2, up, depth + 1, seen, reported, out);
                    }
                }
                AnyFlow::Clean => {}
            }
        }
    }
}

impl Default for TypeChecker {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeChecker {
    pub fn new() -> Self {
        let mut engine = InferenceEngine::new();
        let builtin_cap_var = engine.fresh_cap_var();
        engine.bind_cap_var(builtin_cap_var, crate::ty::CapRow::empty());
        Self {
            env: TypeEnv::new(),
            engine,
            diagnostics: Vec::new(),
            current_return_type: None,
            current_function_name: None,
            deprecated_functions: std::collections::HashSet::new(),
            seen_fn_names: std::collections::HashSet::new(),
            pure_functions: std::collections::HashSet::new(),
            actor_names: std::collections::HashSet::new(),
            in_pure_function: false,
            current_self_type: None,
            generic_var_bounds: std::collections::HashMap::new(),
            lambda_expected_types: std::collections::HashMap::new(),
            resolved_lambda_params: std::collections::HashMap::new(),
            resolved_let_types: std::collections::HashMap::new(),
            exported_expr_types: Vec::new(),
            fn_tys_by_span: std::collections::HashMap::new(),
            ranges: std::collections::HashMap::new(),
            d1_types: std::collections::HashMap::new(),
            int_tys: std::collections::HashMap::new(),
            lit_range_reported: std::collections::HashSet::new(),
            konst_pending: std::collections::HashMap::new(),
            global_konsts: std::collections::HashMap::new(),
            global_narrow_konsts: std::collections::HashMap::new(),
            narrow_konsts: std::collections::HashMap::new(),
            cmp_never_warned: 0,
            konst_choice: std::collections::HashMap::new(),
            call_slots: std::collections::HashMap::new(),
            neg_literal: None,
            forced_export_spans: std::collections::HashSet::new(),
            u64_call_spans: Vec::new(),
            recv_call_spans: Vec::new(),
            let_collisions: Vec::new(),
            let_type_collisions: Vec::new(),
            access_types: std::collections::HashMap::new(),
            int_arith_args: std::collections::HashMap::new(),
            lit_like_spans: std::collections::HashSet::new(),
            for_range_spans: std::collections::HashSet::new(),
            cont_tys: std::collections::HashMap::new(),
            map_key_tys: Vec::new(),
            builtin_arg_spans: std::collections::HashSet::new(),
            call_types: std::collections::HashMap::new(),
            unbindable_calls: Vec::new(),
            call_callee_spans: std::collections::HashSet::new(),
            unbindable_reported: std::collections::HashSet::new(),
            resolved_result_lets: std::collections::HashMap::new(),
            bridge_open_vars: Vec::new(),
            generic_scope_depth: 0,
            rigid_generic_ids: Vec::new(),
            req_alias_groups: Vec::new(),
            all_rigid_ids: std::collections::HashSet::new(),
            pending_lambda_params: Vec::new(),
            current_generic_names: Vec::new(),
            deferred_generic_reqs: Vec::new(),
            pending_order_checks: Vec::new(),
            late_reqs: Vec::new(),
            flushing_reqs: false,
            named_param_vars: Vec::new(),
            actor_param_vars: Vec::new(),
            let_f32_checks: Vec::new(),
            parallel_for_depths: Vec::new(),
            pw_facts: std::collections::HashSet::new(),
            pw_edges: Vec::new(),
            pw_closures: std::collections::HashSet::new(),
            pw_closure_edges: Vec::new(),
            pw_closure_calls: Vec::new(),
            pw_lambdas: Vec::new(),
            pw_pending_closure: None,
            pw_checks: Vec::new(),
            pw_closure_checks: Vec::new(),
            pw_closure_params: std::collections::HashMap::new(),
            pw_fn_alias: std::collections::HashMap::new(),
            sh_refs: Vec::new(),
            sh_marks: std::collections::HashMap::new(),
            sh_argflows: Vec::new(),
            sh_lams: Vec::new(),
            sh_threads: Vec::new(),
            sh_binds: Vec::new(),
            sh_loops: Vec::new(),
            sh_lets: Vec::new(),
            sh_ref_info: Vec::new(),
            sh_calls: Vec::new(),
            sh_valcalls: Vec::new(),
            sh_fnvals: std::collections::HashSet::new(),
            sh_actor_fns: Vec::new(),
            sh_fn_cross: false,
            sh_mut_globals: std::collections::HashSet::new(),
            sh_lamflows: Vec::new(),
            sh_multi: std::collections::HashSet::new(),
            sh_actor_params: Vec::new(),
            sh_flow_log: Vec::new(),
            sh_callees: std::collections::HashSet::new(),
            deferred_indexes: Vec::new(),
            generic_reqs: std::collections::HashMap::new(),
            req_events: Vec::new(),
            all_alias_groups: Vec::new(),
            default_self_calls: std::collections::HashMap::new(),
            current_default_cap: None,
            default_self_ok: std::collections::HashSet::new(),
            self_param_traits: std::collections::HashMap::new(),
            trait_slots: std::collections::HashMap::new(),
            lambda_depth: 0,
            dyn_print_spans: std::collections::HashMap::new(),
            recv_method_calls: Vec::new(),
            generic_insts: Vec::new(),
            unsafe_depth: 0,
            actor_nonvoid_handlers: std::collections::HashMap::new(),
            pending_self_recursive_name: None,
            pattern_dup_seen: None,
            suppress_array_elem_unify: std::collections::HashSet::new(),
            typed_join_lits: std::collections::HashSet::new(),
            ctx_join_keys: std::collections::HashSet::new(),
            dyn_container_reject_params: std::collections::HashSet::new(),
            any_str_safe_params: std::collections::HashSet::new(),
            fn_tail_stmts: std::collections::HashSet::new(),
            any_events: Vec::new(),
            any_sites: Vec::new(),
            any_scopes: Vec::new(),
            any_dispatches: Vec::new(),
            deferred_global_any: Vec::new(),
            any_operands: Vec::new(),
            any_binops: Vec::new(),
            pending_casts: Vec::new(),
            any_witnesses: Vec::new(),
            current_any_scope: None,
            any_ret_exempt: false,
            lambda_bridge: std::collections::HashSet::new(),
            pending_cap_var_ids: Vec::new(),
            cap_accum_stack: Vec::new(),
            current_actor_fn_state_fields: std::collections::HashSet::new(),
            current_actor_handler: None,
            dump_fn_effects: std::env::var("KRYOS_DUMP_FN_EFFECTS")
                .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
            cap_effects_log: Vec::new(),
            builtin_cap_var,
            callee_ident_span: None,
            denies_reported: std::collections::HashSet::new(),
            trait_default_self: None,
            type_alias_types: std::collections::HashMap::new(),
            builtin_sugar: BuiltinMethodSugar::default(),
            cur_decl_addr: 0,
            cur_decl_file: None,
            opaque_structs: std::collections::HashSet::new(),
            pretyped_first_arg: None,
        }
    }

    /// Union `row` into the capability accumulator for whichever
    /// function/lambda body is currently being checked (no-op if nothing
    /// is on the stack -- e.g. a call made while resolving a top-level
    /// `let mut` initializer outside any function body). See the "single
    /// enforcement rule" write-up in `docs/capability-effects-spec.md` §6:
    /// this is the ONE place authority a value carries gets folded into
    /// its caller's own requirement, driven entirely by the callee's
    /// TYPE -- never by re-deriving provenance from the call's syntax.
    /// True if `ty` contains a function type anywhere reachable inside it
    /// (directly, or nested in a tuple / option / array / map / reference).
    /// Used to decide whether an actor state field is fn-BEARING; a tuple
    /// element counts, which is exactly the shape that leaked (LEDGER item 32:
    /// `pair: (i64, fn() -> str)`).
    fn type_contains_function(ty: &Type) -> bool {
        match ty {
            Type::Function { .. } => true,
            Type::Tuple { elements } => elements.iter().any(Self::type_contains_function),
            Type::Array { element, .. } => Self::type_contains_function(element),
            Type::Option { inner } | Type::Reference { inner, .. } => {
                Self::type_contains_function(inner)
            }
            Type::Map { key, value } => {
                Self::type_contains_function(key) || Self::type_contains_function(value)
            }
            _ => false,
        }
    }

    /// The type an UNANNOTATED `let` binds its name to (LEDGER root R2).
    ///
    /// A call returns its function rows as closed copies, and a function
    /// value or a lambda is typed by its own closed row, so a name bound to
    /// either would have no row a later store could widen: `let mut f = safe`
    /// then `f = reader` met two closed rows. A function VALUE bound to a name
    /// is its own storage location (fresh row bound to what it holds now).
    /// A container keeps the slots it already has (a second name for the same
    /// array is the same storage) and only its closed rows become slots.
    fn generalize_binding_type(&mut self, inferred: Type) -> Type {
        let resolved = self.engine.resolve(&inferred);
        if !InferenceEngine::type_has_fn(&resolved) {
            return inferred;
        }
        let own_location = matches!(resolved, Type::Function { .. });
        self.engine.generalize_rows(&resolved, !own_location)
    }

    fn accumulate_caps(&mut self, row: &crate::ty::CapRow) {
        if let Some(top) = self.cap_accum_stack.last_mut() {
            *top = top.union(row);
        }
    }

    /// Union a single gated-builtin/extern capability bit, by NAME, into
    /// the current accumulator. Reuses `kryos_capabilities::model`'s
    /// builtin-name table directly (this crate depends on
    /// `kryos-capabilities` for exactly this bridge -- see `ty.rs`'s
    /// `CapBits::from_capability` doc comment) rather than duplicating an
    /// ~80-line, actively-maintained table a second time.
    fn accumulate_builtin_call(&mut self, name: &str) {
        if let Some(cap) = kryos_capabilities::model::required_capability_for_builtin(name) {
            let bits = crate::ty::CapBits::from_capability(cap);
            if let Some(top) = self.cap_accum_stack.last_mut() {
                *top = top.union_bits(bits);
            }
        }
    }

    /// Record a fn-typed binding's row for the `KRYOS_DUMP_FN_EFFECTS`
    /// debug dump. `row` is stored as given (may still contain open vars
    /// resolved only once the WHOLE module finishes checking); resolution
    /// happens in `dump_fn_effects_report`, called once at the very end.
    fn log_fn_effect(&mut self, label: impl Into<String>, span: Span, row: crate::ty::CapRow) {
        if self.dump_fn_effects {
            self.cap_effects_log.push((label.into(), span, row));
        }
    }

    /// Render the final (fully resolved) capability row for every logged
    /// fn-typed binding, one line per entry, in recording order. Called
    /// once by `kryos-driver` after the whole module (register_decl +
    /// check_decl for every declaration) has finished checking, so every
    /// forward reference has had a chance to resolve.
    pub fn dump_fn_effects_report(&self) -> String {
        let mut out = String::new();
        for (label, span, row) in &self.cap_effects_log {
            let resolved = self.engine.resolve_cap_row(row);
            out.push_str(&format!(
                "{label} @ {}:{} => {}\n",
                span.start, span.end, resolved.display()
            ));
        }
        out
    }

    /// Reject duplicate names in a parameter list. Params are stored
    /// positionally with no uniqueness check, so `fn f(a: i64, a: i64)`
    /// silently resolved `a` to the LAST duplicate.
    fn check_duplicate_params(&mut self, params: &[kryos_ast::Param], what: &str) {
        let mut seen = std::collections::HashSet::new();
        for p in params {
            // `_` is the discard placeholder -- `fn f(_: i64, _: i64)` is
            // deliberate "ignore both", not a duplicate.
            if p.name == "_" {
                continue;
            }
            if !seen.insert(p.name.as_str()) {
                self.error(
                    format!(
                        "duplicate parameter `{}` in {what} -- each parameter name may appear only once",
                        p.name
                    ),
                    p.span,
                );
            }
        }
    }

    /// Reject duplicate generic parameter names (`fn f<T, T>(..)`).
    /// Reject an enum-variant construction whose argument count differs from
    /// the variant's declared field count. Silently zipping min(args, fields)
    /// dropped extra args and left too-few constructions with garbage payload.
    fn check_variant_construct_arity(
        &mut self,
        variant: &str,
        declared: usize,
        provided: usize,
        span: Span,
    ) {
        if declared != provided {
            self.error_with_code(
                format!(
                    "enum variant `{variant}` takes {declared} argument{} but {provided} {} provided",
                    if declared == 1 { "" } else { "s" },
                    if provided == 1 { "was" } else { "were" }
                ),
                span,
                kryos_errors::codes::E0110,
            );
        }
    }

    /// Bidirectional inference for a TAIL-position closure literal (implicit
    /// return): `fn mk() -> fn(f64) -> f64 { |x| x * x }`. If the body's last
    /// statement is a bare un-annotated lambda and the enclosing function's
    /// declared return type is `fn(A) -> B`, seed `lambda_expected_types` so
    /// the lambda's params/return infer from the declaration -- the same
    /// seeding the FnCall-arg and `return <lambda>` paths do. Without this the
    /// tail lambda type-checked with FRESH vars that never unified against the
    /// declared return (check_block validates statements only), so its params
    /// silently defaulted to i64 -- an f64 body computed on garbage bits.
    /// Call after `current_return_type` is set, before `check_block(body)`.
    fn seed_tail_lambda_expected(&mut self, body: &Block) {
        Self::collect_tail_stmts(body, &mut self.fn_tail_stmts);
        if let Some(Stmt::Expr {
            expr:
                Expr::Lambda {
                    params: lparams,
                    span: lspan,
                    ..
                },
            ..
        }) = body.stmts.last()
        {
            if let Some(ref expected) = self.current_return_type {
                let resolved = self.engine.resolve(expected);
                if let Type::Function { params: eps, ret: er, .. } = &resolved {
                    if eps.len() == lparams.len() {
                        self.lambda_expected_types
                            .insert(*lspan, (eps.clone(), (**er).clone()));
                    }
                }
            }
        }
    }

    /// True when every identifier use of `pname` in the Debug rendering of a
    /// function body is the first argument of a `contains(..)` call and there is
    /// at least one. Fails closed: any unrecognised shape reads as "not safe".
    fn param_used_only_as_contains_haystack(dbg: &str, pname: &str) -> bool {
        let ident = format!("Identifier {{ name: \"{pname}\", ");
        let arg0 = format!("args: [{ident}");
        let total = dbg.matches(ident.as_str()).count();
        let mut safe = 0usize;
        for (idx, _) in dbg.match_indices(arg0.as_str()) {
            let before = &dbg[..idx];
            if let Some(c) = before.rfind("callee: ") {
                if before[c..].starts_with("callee: Identifier { name: \"contains\", span: Span {") {
                    safe += 1;
                }
            }
        }
        safe > 0 && safe == total
    }

    /// Follow-up 18: a body's implicit value is its return value, so it must have the declared
    /// return type, exactly like `return v` (`fn f() -> f64 { 2 }` and `fn f() -> i64 { "s" }`
    /// compiled and returned the raw bits). A void tail (a call, `panic`, a statement-like
    /// expression) is not a value and is left to the missing-return checks.
    /// G4 round 22: `unify` where lowering never boxes a struct into a `dyn`
    /// (an `if` / `match` join, a closure's or function's implicit tail value,
    /// a struct pattern): `dyn` and a struct do not unify there.
    fn unify_no_dyn(&mut self, a: &Type, b: &Type, sp: Span) -> Result<(), Diagnostic> {
        let outer = self.engine.no_dyn_coerce;
        self.engine.no_dyn_coerce = true;
        let r = self.engine.unify(a, b, sp);
        self.engine.no_dyn_coerce = outer;
        r
    }

    fn check_implicit_return(&mut self, ret: &Type, ty: &Type, sp: Span) {
        if matches!(self.engine.resolve(ret), Type::Void) || matches!(self.engine.resolve(ty), Type::Void) {
            return;
        }
        if let Err(mut diag) = self.unify_no_dyn(ret, ty, sp) {
            if let Some(ref fn_name) = self.current_function_name {
                let (e, f) = (self.engine.resolve(ret), self.engine.resolve(ty));
                diag = Diagnostic::error(format!(
                    "function `{fn_name}` declared to return `{e}`, but body evaluates to `{f}`"
                ))
                .with_code(kryos_errors::codes::E0100)
                .with_label(sp, format!("expected `{e}`, found `{f}`"));
            }
            self.diagnostics.push(diag);
        }
    }

    /// The statements that yield a body's implicit value (see `fn_tail_stmts`):
    /// the last statement, recursing through a trailing if/elif/else or
    /// try/catch.
    fn collect_tail_stmts(block: &Block, out: &mut std::collections::HashSet<usize>) {
        match block.stmts.last() {
            Some(s @ Stmt::Expr { .. }) => {
                out.insert(s as *const Stmt as usize);
            }
            Some(Stmt::If {
                then_block,
                elif_clauses,
                else_block,
                ..
            }) => {
                Self::collect_tail_stmts(then_block, out);
                for (_, b) in elif_clauses {
                    Self::collect_tail_stmts(b, out);
                }
                if let Some(b) = else_block {
                    Self::collect_tail_stmts(b, out);
                }
            }
            Some(Stmt::TryCatch {
                try_block,
                catch_block,
                ..
            }) => {
                Self::collect_tail_stmts(try_block, out);
                Self::collect_tail_stmts(catch_block, out);
            }
            _ => {}
        }
    }

    fn check_duplicate_generics(
        &mut self,
        generics: &[kryos_ast::GenericParam],
        what: &str,
        span: Span,
    ) {
        let mut seen = std::collections::HashSet::new();
        for gp in generics {
            if !seen.insert(gp.name.as_str()) {
                self.error(
                    format!(
                        "duplicate generic parameter `{}` on {what} -- each generic parameter may appear only once",
                        gp.name
                    ),
                    span,
                );
            }
        }
    }

    /// Report an error diagnostic.
    fn error(&mut self, msg: impl Into<String>, span: Span) {
        // Uncategorized type errors still get a code so every diagnostic is
        // explainable via `kryos explain`. Specific cases use error_with_code.
        self.diagnostics.push(
            Diagnostic::error(msg)
                .with_label(span, "here")
                .with_code(kryos_errors::codes::E0110),
        );
    }

    /// Report an error diagnostic with an error code.
    fn error_with_code(&mut self, msg: impl Into<String>, span: Span, code: &str) {
        self.diagnostics.push(
            Diagnostic::error(msg)
                .with_label(span, "here")
                .with_code(code),
        );
    }

    /// Report a warning diagnostic.
    fn warning(&mut self, msg: impl Into<String>, span: Span) {
        self.diagnostics
            .push(Diagnostic::warning(msg).with_label(span, "here"));
    }

    /// Shape gate for the builtin `contains(x, needle)`: `x` is a str (str
    /// needle), a map (any key), or an array of ints / bool / char / str whose
    /// needle has the element type. Everything else used to compile and then
    /// read the handle as a string at runtime.
    fn check_contains_shape(&mut self, first: &Type, needle: &Type, first_span: Span, needle_span: Span) {
        let opaque = |t: &Type| matches!(t, Type::Error | Type::Var(_));
        if opaque(first) {
            // The first argument's type is unknown HERE: an `any` parameter
            // (erased to `Type::Error`, no runtime tag) or an un-annotated
            // closure parameter whose type is only fixed by a LATER call (the
            // closure's param types are recorded when its body is checked, so
            // MIR still sees it as unknown). MIR then takes the STRING path, so
            // a str is the only first argument that works. A str needle keeps
            // that reading for a closure param (it is inferred to be a str; a
            // later array argument is then a clean type mismatch). An `any`, or
            // any other needle, gives no such proof: reject and ask for the type.
            let needle = self.engine.resolve(needle);
            if opaque(&needle) && matches!(first, Type::Var(_)) {
                return;
            }
            // An un-annotated closure parameter with a str needle is inferred
            // to be a str. An `any` cannot be: it has no runtime tag, and the
            // str path read a `[i64]`'s elements or a map's header as strings
            // (segfault, ledger A7).
            if needle == Type::Str && matches!(first, Type::Var(_)) {
                if let Err(diag) = self.engine.unify(first, &Type::Str, first_span) {
                    self.diagnostics.push(diag);
                }
                return;
            }
            // `Type::Error` is also the cascade sentinel after an earlier
            // error; do not pile a second diagnostic on a broken program.
            if matches!(first, Type::Error) && self.diagnostics.iter().any(|d| d.is_error()) {
                return;
            }
            self.error_with_code(
                format!(
                    "`contains` cannot tell what its first argument is (an `any` or un-annotated closure parameter); annotate it, e.g. `[{needle}]`, so the array or map membership test is chosen"
                ),
                first_span,
                kryos_errors::codes::E0100,
            );
            return;
        }
        // A reference-typed first argument (`a: &[i64]`, `&mut`, `let r = &a`)
        // is NOT peeled: the MIR array/map arms match the value type only, so a
        // peeled reference would pass this gate, miss those arms and fall through
        // to the string `contains` (array handle read as a KryosString). `len`
        // rejects the same shape with a clean error; do the same here.
        if let Type::Reference { .. } = first {
            self.error_with_code(
                format!(
                    "`contains` does not accept a reference; pass the value, not `{first}`"
                ),
                first_span,
                kryos_errors::codes::E0100,
            );
            return;
        }
        match first {
            Type::Map { key, .. } => {
                // A wrong-typed needle (`m: map<str, i64>`, `contains(m, 1)`)
                // read an int as a KryosString key and segfaulted.
                let key = self.engine.resolve(key);
                if !opaque(&key) && !opaque(needle) {
                    if let Err(diag) = self.engine.unify(&key, needle, needle_span) {
                        self.diagnostics.push(diag);
                    }
                }
            }
            Type::Str => {
                if !opaque(needle) && *needle != Type::Str {
                    self.error_with_code(
                        format!("`contains` on a str needs a str needle; found `{needle}`"),
                        needle_span,
                        kryos_errors::codes::E0100,
                    );
                }
            }
            Type::Array { element, .. } => {
                let elem = self.engine.resolve(element);
                if opaque(&elem) {
                    return;
                }
                let supported = elem.is_integer()
                    || matches!(elem, Type::Bool | Type::Char | Type::Str | Type::F64);
                if !supported {
                    self.error_with_code(
                        format!(
                            "`contains` on an array supports int, f64, bool, char and str elements; found `[{elem}]`"
                        ),
                        first_span,
                        kryos_errors::codes::E0100,
                    );
                } else if !opaque(needle) {
                    if let Err(diag) = self.engine.unify(&elem, needle, needle_span) {
                        self.diagnostics.push(diag);
                    }
                }
            }
            other => {
                self.error_with_code(
                    format!("`contains` expects a str, array, or map; found `{other}`"),
                    first_span,
                    kryos_errors::codes::E0100,
                );
            }
        }
    }

    // ── LEDGER item 6: the `any`-slot rule (see `AnyStore`) ──────────────────
    //
    // Item 24 closed the direct `let x: any = <bool>` shape and items 40 / 40b
    // its call-site container siblings (`[any]`, `map<_, any>`), each at the one
    // place a concrete type still existed. Item 6 is what those could not reach:
    // a `str` (or `bool`/`f64`/`f32`) arriving in an `any` slot through ANY other
    // store, and through a GENERIC parameter, whose concrete type is unknown
    // where the body is checked. The earlier passes enumerated slot shapes one
    // by one and each left new ones uncovered; this is a single rule instead:
    // every store into a declared slot goes through `note_any_store`, every
    // verdict through `any_flow`, and a generic body's verdicts are re-judged
    // under each instantiation by `report_any_flows`.

    /// The bare `fn` type (`fn(any) -> any`) is the opaque any-callable every
    /// polymorphic callback parameter has; it unifies with every function and is
    /// never a slot.
    fn is_opaque_callable(params: &[Type], ret: &Type) -> bool {
        params.len() == 1 && matches!(params[0], Type::Error) && matches!(ret, Type::Error)
    }

    /// Is a value of type `ty` a pointer the runtime dereferences (a `str`,
    /// container, struct, enum, tuple, function, reference or raw pointer), as
    /// opposed to a scalar whose i64 bits are its whole value?
    fn is_handle_type(ty: &Type) -> bool {
        !matches!(
            ty,
            Type::Error
                | Type::Var(_)
                | Type::I8
                | Type::I16
                | Type::I32
                | Type::I64
                | Type::I128
                | Type::U8
                | Type::U16
                | Type::U32
                | Type::U64
                | Type::U128
                | Type::F32
                | Type::F64
                | Type::Bool
                | Type::Char
                | Type::USize
                | Type::ISize
                | Type::Void
                | Type::Never
        )
    }

    /// Does `ty` contain the `any` sentinel anywhere in its structure?
    fn type_has_any(ty: &Type) -> bool {
        match ty {
            Type::Error => true,
            Type::Array { element, .. }
            | Type::Set { element }
            | Type::Option { inner: element }
            | Type::Reference { inner: element, .. }
            | Type::Shared { inner: element }
            | Type::Weak { inner: element }
            | Type::Pointer { inner: element, .. } => Self::type_has_any(element),
            Type::Tuple { elements } => elements.iter().any(Self::type_has_any),
            Type::Map { key, value } => Self::type_has_any(key) || Self::type_has_any(value),
            Type::Result { ok, err } => Self::type_has_any(ok) || Self::type_has_any(err),
            // A bare stdlib `Option` / `Result` is that enum at `any` (G4 round 10).
            Type::Enum { name, generics } if generics.is_empty() && (name == "Option" || name == "Result") => true,
            Type::Struct { generics, .. } | Type::Enum { generics, .. } => {
                generics.iter().any(Self::type_has_any)
            }
            // The opaque callable is `fn(any) -> any`: its `any` parameter and
            // result are slots like any other (`any_flow` decides who may fill them).
            Type::Function { params, ret, .. } => {
                params.iter().any(Self::type_has_any) || Self::type_has_any(ret)
            }
            _ => false,
        }
    }

    /// Record the store of a value of type `val` into the declared slot `slot`
    /// (a no-op unless the slot is, or contains, `any`). Judged at the end of
    /// the check, when every type var has had its chance to bind.
    fn note_any_store(&mut self, slot: &Type, val: &Type, span: Span, kind: AnyStore) {
        // The integer width rule: the value at `span` meets its declared slot here, as at
        // every store (let, assignment, return, field, payload, argument).
        self.flow_lit(slot, span);
        // The stdlib's own bodies are the trusted bridge: `Result`/`Option` carry
        // an `any` payload by design (typed through `stdlib_bridge_generics`).
        // Free functions only: the stdlib marks its functions by name, and a user
        // METHOD that shares a name with an imported stdlib function is user code.
        if self.current_self_type.is_none()
            && self.current_function_name.as_deref().is_some_and(is_stdlib_fn)
        {
            return;
        }
        let slot = self.engine.resolve(slot);
        // A generic struct/enum value coerced to `dyn Trait` puts the impl's methods for THAT
        // instantiation into the vtable (`go(W { v: "hi" })` with `fn go(s: dyn Sink)`), so
        // the stores in the impl's bodies are judged under it, like a call through a bound.
        if let Type::DynTrait { trait_name } = &slot {
            let v = self.engine.resolve(val);
            if matches!(&v, Type::Struct { generics, .. } | Type::Enum { generics, .. } if !generics.is_empty())
            {
                let methods: Vec<String> = self
                    .env
                    .lookup_trait(trait_name)
                    .map(|t| t.methods.iter().map(|m| m.name.clone()).collect())
                    .unwrap_or_default();
                for method in methods {
                    self.any_dispatches.push(AnyDispatch {
                        method,
                        recv: v.clone(),
                        scope: self.current_any_scope,
                        span,
                    });
                }
            }
        }
        // The slot's own `any` is what a `str` is judged against; a function VALUE's `any`
        // parameter is an `any` slot too, one the slot's callers fill (`for_each(xs, pr)`
        // with `fn pr(a: any)`), so a value that carries `any` is recorded as well.
        if !Self::type_has_any(&slot) && !Self::type_has_any(&self.engine.resolve(val)) {
            return;
        }
        self.any_events.push(AnyEvent {
            slot,
            val: val.clone(),
            span,
            kind,
            scope: self.current_any_scope,
        });
    }

    /// Record the store of call argument `arg_ty` into parameter `param_ty`.
    /// `callee` is the callee's plain name and the parameter's index when the
    /// call names a function directly; `None` for a call through a value (a
    /// closure local or parameter, a fn-typed field, a returned function) and
    /// for methods, whose parameters are always user-declared.
    ///
    /// A bare `any` PARAMETER is a checked slot only for a user function: the
    /// polymorphic builtins (`to_string`, `len`, ...) share the `Type::Error`
    /// parameter shape and render by the argument's static type, and the
    /// stdlib's `any` bridge API (`std::result::ok(val: any)`) hands payloads
    /// through without rendering them. Nested positions (`[any]`,
    /// `map<_, any>`) were checked for every callee since items 40 / 40b and
    /// stay so.
    fn note_arg_store(
        &mut self,
        param_ty: &Type,
        arg_ty: &Type,
        span: Span,
        callee: Option<(&str, usize)>,
    ) {
        // G4 round 4: these builtins take `any` (or a type variable) for a
        // parameter they dereference as a str / array / map.
        const DEREF: &[&str] = &[
            "len", "__builtin_len", "push", "__builtin_push", "pop", "__builtin_pop", "contains",
            "keys", "values", "map_keys", "map_has", "map_delete", "sort", "reverse",
            "str_byte_len", "str_data_ptr", "arr_to_ptr",
        ];
        if let Some((name, _)) = callee {
            if DEREF.contains(&name)
                && self.callee_is_bridge(name)
                && matches!(self.engine.resolve(param_ty), Type::Error | Type::Var(_))
            {
                self.note_any_operand(arg_ty, span, &format!("the argument of `{name}`"));
            }
        }
        let (root, str_ok) = match callee {
            None => (true, false),
            Some((name, idx)) => {
                if self.callee_is_bridge(name) {
                    (false, false)
                } else {
                    (
                        true,
                        self.any_str_safe_params.contains(&(name.to_string(), idx)),
                    )
                }
            }
        };
        self.note_any_store(param_ty, arg_ty, span, AnyStore::Arg { root, str_ok });
        self.note_arg_witnesses(param_ty, arg_ty, span);
    }

    /// Is a call to the plain name `name` a call to a polymorphic builtin or to
    /// a stdlib function (the `any` bridge), as opposed to a user function or a
    /// fn-typed local or parameter (which shadows any function)? The bridge's
    /// bare `any` / opaque `fn` parameters are not slots.
    fn callee_is_bridge(&self, name: &str) -> bool {
        if self.env.lookup_var(name).is_some() {
            return false;
        }
        match self.env.lookup_function(name) {
            Some(sig) => sig.own_cap_var == self.builtin_cap_var || is_stdlib_fn(name),
            None => true,
        }
    }

    /// Does `ty` mention any type variable (outside a function type)?
    fn mentions_var(ty: &Type) -> bool {
        match ty {
            Type::Var(_) => true,
            Type::Array { element, .. }
            | Type::Set { element }
            | Type::Option { inner: element }
            | Type::Reference { inner: element, .. }
            | Type::Shared { inner: element }
            | Type::Weak { inner: element }
            | Type::Pointer { inner: element, .. } => Self::mentions_var(element),
            Type::Tuple { elements } => elements.iter().any(Self::mentions_var),
            Type::Map { key, value } => Self::mentions_var(key) || Self::mentions_var(value),
            Type::Result { ok, err } => Self::mentions_var(ok) || Self::mentions_var(err),
            Type::Struct { generics, .. } | Type::Enum { generics, .. } => {
                generics.iter().any(Self::mentions_var)
            }
            _ => false,
        }
    }

    /// What argument type `a` has at every type variable of the parameter type
    /// `p` (a parallel walk), and whether the variable is the whole parameter.
    fn generic_witnesses(p: &Type, a: &Type, root: bool, out: &mut Vec<(u32, bool, Type)>) {
        match (p, a) {
            (Type::Var(v), a) => out.push((*v, root, a.clone())),
            (Type::Array { element: s, .. }, Type::Array { element: v, .. })
            | (Type::Set { element: s }, Type::Set { element: v })
            | (Type::Option { inner: s }, Type::Option { inner: v })
            | (Type::Shared { inner: s }, Type::Shared { inner: v })
            | (Type::Weak { inner: s }, Type::Weak { inner: v })
            | (Type::Reference { inner: s, .. }, Type::Reference { inner: v, .. })
            | (Type::Pointer { inner: s, .. }, Type::Pointer { inner: v, .. }) => {
                Self::generic_witnesses(s, v, false, out)
            }
            (Type::Tuple { elements: s }, Type::Tuple { elements: v }) if s.len() == v.len() => {
                for (x, y) in s.iter().zip(v.iter()) {
                    Self::generic_witnesses(x, y, false, out);
                }
            }
            (Type::Map { key: sk, value: sv }, Type::Map { key: vk, value: vv }) => {
                Self::generic_witnesses(sk, vk, false, out);
                Self::generic_witnesses(sv, vv, false, out);
            }
            (Type::Result { ok: so, err: se }, Type::Result { ok: vo, err: ve }) => {
                Self::generic_witnesses(so, vo, false, out);
                Self::generic_witnesses(se, ve, false, out);
            }
            (Type::Struct { name: a, generics: s }, Type::Struct { name: b, generics: v })
            | (Type::Enum { name: a, generics: s }, Type::Enum { name: b, generics: v })
                if a == b && s.len() == v.len() =>
            {
                for (x, y) in s.iter().zip(v.iter()) {
                    Self::generic_witnesses(x, y, false, out);
                }
            }
            _ => {}
        }
    }

    /// Record what the argument `a` bound the type variables of parameter `p`
    /// to (see `AnyWitness`); only the two kinds `report_any_flows` can use are
    /// kept: an `any` inside a container argument, and a `str`/`bool`/`f64`/`f32`
    /// (or a generic parameter, judged under its instantiations) passed whole.
    fn note_arg_witnesses(&mut self, p: &Type, a: &Type, span: Span) {
        if !Self::mentions_var(p)
            || (self.current_self_type.is_none()
                && self.current_function_name.as_deref().is_some_and(is_stdlib_fn))
        {
            return;
        }
        let a = self.engine.resolve(a);
        let mut out = Vec::new();
        Self::generic_witnesses(p, &a, true, &mut out);
        for (var, root, ty) in out {
            let keep = if root {
                matches!(ty, Type::Str | Type::F64 | Type::F32 | Type::Bool | Type::Var(_))
            } else {
                matches!(ty, Type::Error)
            };
            if keep {
                self.any_witnesses.push(AnyWitness {
                    var,
                    root,
                    ty,
                    span,
                    scope: self.current_any_scope,
                });
            }
        }
    }

    /// Record one instantiation of a generic declaration: the checker has just
    /// freshened `sig`'s template vars (`var_map`, old id -> fresh id). When the
    /// call has a receiver of a generic struct/enum (`w.show()` with `w:
    /// Wrap<str>`), the receiver's type arguments also stand for the definition's
    /// own vars, which an unannotated `self.field` read carries.
    fn note_any_site(
        &mut self,
        sig: &FunctionSig,
        var_map: &std::collections::HashMap<u32, u32>,
        receiver: Option<&Type>,
        span: Span,
    ) {
        if sig.own_cap_var == self.builtin_cap_var {
            return;
        }
        let mut map: Vec<(u32, Type)> = var_map
            .iter()
            .map(|(old, new)| (*old, Type::Var(*new)))
            .collect();
        if let Some(Type::Struct { name, generics } | Type::Enum { name, generics }) = receiver {
            let def_ids = self
                .env
                .lookup_struct(name)
                .map(|d| d.generic_var_ids.clone())
                .or_else(|| self.env.lookup_enum(name).map(|d| d.generic_var_ids.clone()));
            if let Some(ids) = def_ids {
                if ids.len() == generics.len() {
                    for (id, g) in ids.iter().zip(generics.iter()) {
                        map.push((*id, g.clone()));
                    }
                }
            }
        }
        if map.is_empty() {
            return;
        }
        self.any_sites.push(AnySite {
            callee: sig.own_cap_var,
            map,
            span,
            scope: self.current_any_scope,
        });
    }

    /// Open the scope of a generic declaration's body (see `AnyScope`). `canon`
    /// are the template var ids its events mention; `aliases` pairs each
    /// body-local fresh var with the signature var it stands for.
    fn enter_any_scope(
        &mut self,
        key: u32,
        name: String,
        canon: Vec<u32>,
        aliases: Vec<(u32, u32)>,
    ) -> Option<usize> {
        if canon.is_empty() {
            return None;
        }
        self.any_scopes.push(AnyScope {
            key,
            name,
            canon,
            aliases,
        });
        Some(self.any_scopes.len() - 1)
    }

    /// Walk a declared slot type and the type of the value stored into it in
    /// parallel, looking for a `str`/`bool`/`f64`/`f32` sitting where the slot
    /// is `any`. THE rule: every verdict -- at the store itself, or re-judged
    /// under an instantiation -- is this walk.
    ///
    /// `root` is true only for the pair as written (a bare `any` at the root of
    /// a call parameter may be a polymorphic builtin's, so `AnyPolicy::root`
    /// decides whether it counts). A generic template var meeting `any` -- bare,
    /// or hidden inside a container the slot spells out (`[any]` against `T`) --
    /// is `Pending`: the declaration's instantiations decide.
    fn any_flow(
        slot: &Type,
        val: &Type,
        root: bool,
        p: AnyPolicy,
        tv: &std::collections::HashSet<u32>,
        depth: u32,
    ) -> AnyFlow {
        fn join(a: AnyFlow, b: AnyFlow) -> AnyFlow {
            match (a, b) {
                (AnyFlow::Bad(t, false), _) | (_, AnyFlow::Bad(t, false)) => AnyFlow::Bad(t, false),
                (AnyFlow::Bad(t, o), _) | (_, AnyFlow::Bad(t, o)) => AnyFlow::Bad(t, o),
                (AnyFlow::Pending, _) | (_, AnyFlow::Pending) => AnyFlow::Pending,
                _ => AnyFlow::Clean,
            }
        }
        if depth > 32 {
            return AnyFlow::Clean;
        }
        let rec = |s: &Type, v: &Type| Self::any_flow(s, v, false, p, tv, depth + 1);
        let all = |ss: &[Type], vs: &[Type]| {
            ss.iter()
                .zip(vs.iter())
                .fold(AnyFlow::Clean, |acc, (s, v)| join(acc, rec(s, v)))
        };
        match (slot, val) {
            (Type::Error, v) => {
                if root && !p.root {
                    return AnyFlow::Clean;
                }
                match v {
                    Type::Str => {
                        if root && p.root_str_ok {
                            AnyFlow::Clean
                        } else {
                            AnyFlow::Bad(Type::Str, false)
                        }
                    }
                    Type::F64 | Type::F32 | Type::Bool => {
                        if p.scalars {
                            AnyFlow::Bad(v.clone(), false)
                        } else {
                            AnyFlow::Clean
                        }
                    }
                    Type::Var(id) if tv.contains(id) => AnyFlow::Pending,
                    _ => AnyFlow::Clean,
                }
            }
            // The other direction (G4 round 3): `any` carries no runtime tag, so an
            // erased value bound to a heap-handle type turned any integer into a
            // dereferenceable `[T]` / `map` / `str` / struct handle -- arbitrary
            // memory read and write with no capability. An `any` may land only in
            // an `any` slot or a scalar one (whose bits it is).
            (s, Type::Error) if Self::is_handle_type(s) => AnyFlow::Bad(s.clone(), true),
            (Type::Var(id), Type::Error) if tv.contains(id) => AnyFlow::Pending,
            (s, Type::Var(id)) if tv.contains(id) && Self::type_has_any(s) => AnyFlow::Pending,
            (Type::Array { element: s, .. }, Type::Array { element: v, .. })
            | (Type::Set { element: s }, Type::Set { element: v })
            | (Type::Option { inner: s }, Type::Option { inner: v })
            | (Type::Shared { inner: s }, Type::Shared { inner: v })
            | (Type::Weak { inner: s }, Type::Weak { inner: v })
            | (Type::Reference { inner: s, .. }, Type::Reference { inner: v, .. })
            | (Type::Pointer { inner: s, .. }, Type::Pointer { inner: v, .. }) => rec(s, v),
            (Type::Tuple { elements: s }, Type::Tuple { elements: v }) if s.len() == v.len() => {
                all(s, v)
            }
            (Type::Map { key: sk, value: sv }, Type::Map { key: vk, value: vv }) => {
                join(rec(sk, vk), rec(sv, vv))
            }
            (Type::Result { ok: so, err: se }, Type::Result { ok: vo, err: ve }) => {
                join(rec(so, vo), rec(se, ve))
            }
            // The constructor-built bridge enums (`Some(x)` is `Enum{Option,[T]}`,
            // `Ok(x)` is `Enum{Result,[T,E]}`, see `stdlib_bridge_generics`)
            // meeting the builtin `Option<..>` / `Result<..>` slot type.
            (Type::Option { inner: s }, Type::Enum { name, generics })
                if name == "Option" && generics.len() == 1 =>
            {
                rec(s, &generics[0])
            }
            (Type::Result { ok: so, err: se }, Type::Enum { name, generics })
                if name == "Result" && generics.len() == 2 =>
            {
                join(rec(so, &generics[0]), rec(se, &generics[1]))
            }
            // G4 round 10: a BARE generic (`-> Option`, `r: Result`, `[Option]`,
            // `std::result::ok`'s `Result`) carries untyped i64 payloads: it is
            // that generic instantiated at `any`, so its payload lands in a
            // typed slot only where an `any` may (it turned any integer into
            // an array / str handle).
            (Type::Option { inner: s }, Type::Enum { name, generics })
                if name == "Option" && generics.is_empty() =>
            {
                rec(s, &Type::Error)
            }
            (Type::Result { ok: so, err: se }, Type::Enum { name, generics })
                if name == "Result" && generics.is_empty() =>
            {
                join(rec(so, &Type::Error), rec(se, &Type::Error))
            }
            (Type::Struct { name: a, generics: s }, Type::Struct { name: b, generics: v })
            | (Type::Enum { name: a, generics: s }, Type::Enum { name: b, generics: v })
                if a == b && !s.is_empty() && v.is_empty() =>
            {
                s.iter().fold(AnyFlow::Clean, |acc, si| join(acc, rec(si, &Type::Error)))
            }
            // A user generic instantiated at `any` (`Wrap<any>`) erases whatever
            // the concrete instantiation (`Wrap<str>`) holds at that argument.
            (Type::Struct { name: a, generics: s }, Type::Struct { name: b, generics: v })
            | (Type::Enum { name: a, generics: s }, Type::Enum { name: b, generics: v })
                if a == b && s.len() == v.len() =>
            {
                all(s, v)
            }
            // A function VALUE stored into a function-typed slot: what the closure
            // yields reaches the slot's return, and what callers pass the slot
            // reaches the closure's parameters (contravariant: the roles swap).
            (
                Type::Function {
                    params: sp, ret: sr, ..
                },
                Type::Function {
                    params: vp, ret: vr, ..
                },
            ) => {
                // A `bool`/`f64`/`f32` crossing a function boundary is reinterpreted whatever
                // kind of store moved the function (`let f: fn(f64) = takes_any` included).
                let fp = AnyPolicy { scalars: true, ..p };
                let recf = |s: &Type, v: &Type| Self::any_flow(s, v, false, fp, tv, depth + 1);
                // An opaque SLOT is `fn(any) -> any`: what the value returns lands in an
                // `any` result (its parameters take `any` in, the trusted direction). A
                // builtin's or the stdlib's own opaque callback parameter is the `any` bridge
                // (`unwrap_or_else(r, || "d")`) and stays a non-slot.
                if Self::is_opaque_callable(sp, sr) {
                    return if root && !p.root {
                        AnyFlow::Clean
                    } else {
                        // Its callers pass `any` to every parameter of the value
                        // (G4 round 3: `|a: [i64]| a[0]` was handed an integer).
                        vp.iter()
                            .fold(recf(sr, vr), |acc, v| join(acc, recf(v, &Type::Error)))
                    };
                }
                // An opaque VALUE takes `any` for whatever the slot's callers pass, whatever
                // the arity; what it returns is the trusted direction.
                if Self::is_opaque_callable(vp, vr) {
                    return sp
                        .iter()
                        .fold(recf(sr, vr), |acc, s| join(acc, recf(&Type::Error, s)));
                }
                if sp.len() != vp.len() {
                    return AnyFlow::Clean;
                }
                sp.iter()
                    .zip(vp.iter())
                    .fold(recf(sr, vr), |acc, (s, v)| join(acc, recf(v, s)))
            }
            _ => AnyFlow::Clean,
        }
    }

    /// Replace every `Var(id)` of `ty` that `map` names. One pass: an image is
    /// never substituted again.
    fn any_subst(ty: &Type, map: &std::collections::HashMap<u32, Type>) -> Type {
        if map.is_empty() {
            return ty.clone();
        }
        let sub = |t: &Type| Box::new(Self::any_subst(t, map));
        let subs = |ts: &[Type]| ts.iter().map(|t| Self::any_subst(t, map)).collect::<Vec<_>>();
        match ty {
            Type::Var(id) => map.get(id).cloned().unwrap_or_else(|| ty.clone()),
            Type::Array { element, size } => Type::Array {
                element: sub(element),
                size: *size,
            },
            Type::Tuple { elements } => Type::Tuple {
                elements: subs(elements),
            },
            Type::Map { key, value } => Type::Map {
                key: sub(key),
                value: sub(value),
            },
            Type::Set { element } => Type::Set {
                element: sub(element),
            },
            Type::Option { inner } => Type::Option { inner: sub(inner) },
            Type::Result { ok, err } => Type::Result {
                ok: sub(ok),
                err: sub(err),
            },
            Type::Struct { name, generics } => Type::Struct {
                name: name.clone(),
                generics: subs(generics),
            },
            Type::Enum { name, generics } => Type::Enum {
                name: name.clone(),
                generics: subs(generics),
            },
            Type::Function { params, ret, caps } => Type::Function {
                params: subs(params),
                ret: sub(ret),
                caps: caps.clone(),
            },
            Type::Reference { inner, mutable } => Type::Reference {
                inner: sub(inner),
                mutable: *mutable,
            },
            Type::Shared { inner } => Type::Shared { inner: sub(inner) },
            Type::Weak { inner } => Type::Weak { inner: sub(inner) },
            Type::Pointer { inner, mutable } => Type::Pointer {
                inner: sub(inner),
                mutable: *mutable,
            },
            _ => ty.clone(),
        }
    }

    /// The E0110 for one erasing flow. `via` is `(the store's span, the generic
    /// declaration)` when the flow was decided under an instantiation, in which
    /// case `at` is the instantiating call.
    fn any_diag(
        kind: AnyStore,
        bad: &Type,
        at: Span,
        via: Option<(Span, &str)>,
        through_fn: bool,
        out_dir: bool,
    ) -> Diagnostic {
        let what = kind.what();
        if out_dir {
            let msg = format!(
                "cannot use an `any` value as a `{bad}` ({what}) -- `any` is erased to a bare i64 at runtime with no type tag, so nothing checks that the value really is a `{bad}`; any integer would become a `{bad}` handle and read or write arbitrary memory. Give the source its concrete type (`{bad}`, or a generic `<T>`) instead of `any`, or `match` a typed `Result`/`Option`."
            );
            let diag = match via {
                None => Diagnostic::error(msg).with_label(at, format!("an `any` value used as `{bad}` here")),
                Some((store, name)) => Diagnostic::error(msg)
                    .with_label(at, format!("`{name}` is instantiated with `{bad}` here"))
                    .with_label(store, "its body turns an `any` value into that type here"),
            };
            return diag.with_code(kryos_errors::codes::E0110);
        }
        let why = if *bad == Type::Str {
            "A `str` handle is itself i64-shaped, so it survives the erasure but prints as a raw pointer (not the text) when read back through `to_string`, `println` or interpolation.".to_string()
        } else {
            format!("`{bad}`'s native representation is not i64-compatible, so the value is reinterpreted rather than converted (the same program prints a different wrong number on each backend, with no diagnostic).")
        };
        let fix = format!(
            "Give the slot its concrete type (`{bad}` instead of `any`) or a generic `<T>`, or convert the value to its final form (e.g. `to_string(..)`) before erasing it."
        );
        let diag = match via {
            None => Diagnostic::error(format!(
                "cannot store a `{bad}` value in an `any` slot ({what}) -- `any` is erased to a bare i64 at runtime with no type tag. {why} {fix}"
            ))
            .with_label(at, format!("this `{bad}` reaches an `any` slot"))
            .with_code(kryos_errors::codes::E0110),
            Some((store, name)) => Diagnostic::error(format!(
                "cannot instantiate `{name}` with a `{bad}` here -- its body stores that generic value in an `any` slot ({what}), and `any` is erased to a bare i64 at runtime with no type tag. {why} {fix}"
            ))
            .with_label(at, format!("`{name}` is instantiated with `{bad}` here"))
            .with_label(store, "the value reaches an `any` slot here")
            .with_code(kryos_errors::codes::E0110),
        };
        if through_fn {
            diag.with_note(format!(
                "the `any` is a function's parameter or result: a bare `fn` is `fn(any) -> any`, and a function declared with an `any` parameter or result has an `any` slot there. Type the callback (`fn({bad}) -> {bad}`), or make it generic (`fn(T) -> T` with `<T>`), so nothing is erased."
            ))
        } else {
            diag
        }
    }

    /// Does `ty` contain a function type anywhere in its structure?
    fn type_has_fn(ty: &Type) -> bool {
        match ty {
            Type::Function { .. } => true,
            Type::Array { element, .. }
            | Type::Set { element }
            | Type::Option { inner: element }
            | Type::Reference { inner: element, .. }
            | Type::Shared { inner: element }
            | Type::Weak { inner: element }
            | Type::Pointer { inner: element, .. } => Self::type_has_fn(element),
            Type::Tuple { elements } => elements.iter().any(Self::type_has_fn),
            Type::Map { key, value } => Self::type_has_fn(key) || Self::type_has_fn(value),
            Type::Result { ok, err } => Self::type_has_fn(ok) || Self::type_has_fn(err),
            Type::Struct { generics, .. } | Type::Enum { generics, .. } => {
                generics.iter().any(Self::type_has_fn)
            }
            _ => false,
        }
    }

    /// End-of-check: judge every recorded store (see `AnyStore`). A store whose
    /// types are concrete is judged where it was written; one that still depends
    /// on a generic parameter is re-judged under each instantiation of its
    /// declaration, recursively up the chain of generic callers, and reported at
    /// the call that makes it concrete.
    /// Is the checker inside a stdlib free function (the trusted `any` bridge)?
    fn in_stdlib_fn(&self) -> bool {
        self.current_self_type.is_none()
            && self.current_function_name.as_deref().is_some_and(is_stdlib_fn)
    }

    /// Does `t` resolve to a rigid type parameter of some generic body?
    fn is_rigid_var(&self, t: &Type) -> bool {
        let Type::Var(root) = self.engine.resolve(t) else { return false };
        self.all_rigid_ids
            .iter()
            .chain(self.req_alias_groups.iter().flatten())
            .any(|id| self.engine.resolve(&Type::Var(*id)) == Type::Var(root))
    }

    /// G4 round 5: indexing or iterating a bare type parameter `T`. Its body is
    /// checked once, so nothing judged the operation against each
    /// instantiation: `f(7)`, `f("ab")` or `f(any)` read the value as an array.
    fn rigid_container_diag(&mut self, t: &Type, span: Span, op: &str) {
        let shown = self.engine.resolve(t);
        self.error_with_code(
            format!("cannot {op} a value of generic type `{shown}` -- an unconstrained type parameter can be instantiated with any type (an integer, a string, a map with other keys), and the operation would read it as an array; declare the parameter as an array `[T]` instead"),
            span,
            kryos_errors::codes::E0100,
        );
    }

    /// Record an operand the operation at `span` dereferences as a heap handle.
    fn note_any_operand(&mut self, ty: &Type, span: Span, what: &str) {
        // A generic body's type parameter is judged per instantiation by the
        // shape requirements (`ShapeNeed`) instead.
        if self.generic_scope_depth > 0 && self.is_rigid_var(ty) {
            return;
        }
        if !self.in_stdlib_fn() {
            self.any_operands.push((ty.clone(), span, what.to_string()));
        }
    }

    /// End-of-check (G4 round 4): an `any` value used directly as a heap handle.
    /// Round 3 closed the stores (`let a: [i64] = x`); the operations
    /// themselves (`len(x)`, `x[0]`, `x[1] = v`, `for c in x`, `"s" + x`)
    /// accepted `any` as whatever operand they needed, so an integer laundered
    /// through `any` read and wrote the heap.
    fn report_any_operands(&mut self) {
        let operands = std::mem::take(&mut self.any_operands);
        let binops = std::mem::take(&mut self.any_binops);
        if self.diagnostics.iter().any(|d| d.is_error()) {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        let is_any = |t: &Type| matches!(t, Type::Error);
        for (ty, span, what) in operands {
            if is_any(&self.engine.resolve(&ty)) && seen.insert(span) {
                out.push(Self::any_operand_diag(&what, span));
            }
        }
        for (l, r, span) in binops {
            let (l, r) = (self.engine.resolve(&l), self.engine.resolve(&r));
            let used = (is_any(&l) && Self::is_handle_type(&r)) || (is_any(&r) && Self::is_handle_type(&l));
            if used && seen.insert(span) {
                let other = if is_any(&l) { r } else { l };
                out.push(Self::any_operand_diag(&format!("an operand beside a `{other}`"), span));
            }
        }
        self.diagnostics.extend(out);
    }

    /// End-of-check (G4 round 5): the `as` casts left open by inference. `any
    /// as str` (or as an array, map, struct, generic `T`) rebuilt a handle
    /// from an integer; a cast through a type variable skipped the closed
    /// cast set entirely.
    fn judge_pending_casts(&mut self) {
        let pending = std::mem::take(&mut self.pending_casts);
        let had_errors = self.diagnostics.iter().any(|d| d.is_error());
        let scalar = |t: &Type| {
            matches!(
                t,
                Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::U8 | Type::U16
                    | Type::U32 | Type::U64 | Type::U128 | Type::F32 | Type::F64 | Type::Bool
                    | Type::Char | Type::USize | Type::ISize
            )
        };
        let ptr_like = |t: &Type| {
            matches!(t, Type::Pointer { .. } | Type::Reference { .. } | Type::Shared { .. } | Type::Weak { .. })
        };
        let mut seen = std::collections::HashSet::new();
        for (src, dst, span) in pending {
            let (s, d) = (self.engine.resolve(&src), self.engine.resolve(&dst));
            if matches!(d, Type::Error) || !seen.insert(span) {
                // `x as any`: judged as a store into an `any` slot.
                continue;
            }
            if matches!(s, Type::Error) {
                if !had_errors && (Self::is_handle_type(&d) || matches!(d, Type::Var(_))) {
                    self.diagnostics.push(Self::any_operand_diag(&format!("the source of a cast to `{d}`"), span));
                }
                continue;
            }
            if s == d || ptr_like(&s) || ptr_like(&d) || (scalar(&s) && scalar(&d)) {
                continue;
            }
            self.error_with_code(
                format!("cannot cast `{s}` to `{d}` -- the cast set is integer<->integer, integer<->float, bool->integer, and char<->integer; a generic type parameter can be instantiated with any type, so a cast from or to one is outside the set"),
                span,
                kryos_errors::codes::E0100,
            );
        }
    }

    fn any_operand_diag(what: &str, span: Span) -> Diagnostic {
        Diagnostic::error(format!(
            "cannot use an `any` value as {what} -- `any` is erased to a bare i64 at runtime with no type tag, so nothing checks that the value really is a heap value; any integer would be dereferenced as one and read or write arbitrary memory. Give the source its concrete type (or a generic `<T>`) instead of `any`."
        ))
        .with_label(span, "an `any` value used as a heap value here")
        .with_code(kryos_errors::codes::E0110)
    }

    /// Judge the module-level stores deferred by a forward reference (see
    /// `deferred_global_any`): re-type the initializer now that every
    /// declaration is registered. One that still does not type is left as the
    /// forward-reference guard leaves it.
    fn judge_deferred_global_any(&mut self) {
        for (decl_ty, value, span, kind) in std::mem::take(&mut self.deferred_global_any) {
            let before = self.diagnostics.len();
            let ty = self.infer_expr_in(&value, &decl_ty);
            let unresolved = self.diagnostics.len() > before;
            self.diagnostics.truncate(before);
            if !unresolved {
                self.note_any_store(&decl_ty, &ty, span, kind);
            }
        }
    }

    fn report_any_flows(&mut self) {
        if self.any_events.is_empty() && self.any_witnesses.is_empty() {
            return;
        }
        let mut events = std::mem::take(&mut self.any_events);
        let sites = std::mem::take(&mut self.any_sites);
        let scopes = std::mem::take(&mut self.any_scopes);
        // A type var some container argument bound to `any` is an `any` slot for
        // every value the same call passed whole for it (`put(any_array, "hi")`).
        let witnesses = std::mem::take(&mut self.any_witnesses);
        let any_vars: std::collections::HashSet<u32> =
            witnesses.iter().filter(|w| !w.root).map(|w| w.var).collect();
        for w in witnesses.iter().filter(|w| w.root && any_vars.contains(&w.var)) {
            events.push(AnyEvent {
                slot: Type::Error,
                val: w.ty.clone(),
                span: w.span,
                kind: AnyStore::Arg {
                    root: true,
                    str_ok: false,
                },
                scope: w.scope,
            });
        }
        let dispatches = std::mem::take(&mut self.any_dispatches);
        // A failed expression is typed `Type::Error` too: once a real error is
        // reported, the out-direction verdicts are noise about it.
        let had_errors = self.diagnostics.iter().any(|d| d.is_error());
        let judge = AnyJudge::new(&self.engine, &self.env, &scopes, &sites, &events, &dispatches);
        let mut out: Vec<Diagnostic> = Vec::new();
        let mut reported: std::collections::HashSet<(Span, Span)> = std::collections::HashSet::new();
        for ev in &events {
            let slot = judge.canon(&ev.slot, ev.scope);
            let val = judge.canon(&ev.val, ev.scope);
            let tv = judge.template_vars(ev.scope);
            match Self::any_flow(&slot, &val, true, ev.kind.policy(), tv, 0) {
                AnyFlow::Bad(bad, out_dir) => {
                    if reported.insert((ev.span, ev.span)) {
                        out.push(Self::any_diag(
                            ev.kind,
                            &bad,
                            ev.span,
                            None,
                            Self::type_has_fn(&slot) || Self::type_has_fn(&val),
                            out_dir,
                        ));
                    }
                }
                AnyFlow::Pending => {
                    if let Some(scope) = ev.scope {
                        let mut seen = std::collections::HashSet::new();
                        judge.instantiate(ev, slot, val, scope, 0, &mut seen, &mut reported, &mut out);
                    }
                }
                AnyFlow::Clean => {}
            }
        }
        // A method call on a bounded generic parameter resolves to the trait's impl
        // only under an instantiation: judge those at every instantiating site.
        let mut seen = std::collections::HashSet::new();
        for site in &sites {
            let Some(&k) = judge.scope_by_key.get(&site.callee) else {
                continue;
            };
            let map: std::collections::HashMap<u32, Type> = site
                .map
                .iter()
                .map(|(old, img)| (*old, judge.canon(img, site.scope)))
                .collect();
            judge.dispatch(k, &map, site.scope, site.span, 0, &mut seen, &mut reported, &mut out);
        }
        // A `dyn Trait` coercion outside any generic declaration is its own instantiation.
        let no_map = std::collections::HashMap::new();
        for (di, d) in dispatches.iter().enumerate() {
            if d.scope.is_none() {
                judge.dispatch_one(di, None, &no_map, None, d.span, 0, &mut seen, &mut reported, &mut out);
            }
        }
        if had_errors {
            out.retain(|d| !d.message.starts_with("cannot use an `any` value as"));
        }
        self.diagnostics.extend(out);
    }

    /// `@pure` enforcement for a free-function / builtin callee identified by
    /// name (direct `f(..)` or module-qualified `m::f(..)`). Rejects I/O
    /// builtins and non-`@pure` user functions; a curated set of pure builtins
    /// is allowed. Method and static-method dispatch are handled separately at
    /// their call sites -- the concrete callee's purity cannot be verified
    /// (impl-method `@pure` is not tracked, and a name-based method check would
    /// be unsound across same-named methods on different types), so those are
    /// rejected outright to keep the `@pure` CSE/dead-call optimization sound.
    fn check_pure_free_call(&mut self, name: &str, span: Span) {
        if !self.in_pure_function {
            return;
        }
        let io_builtins = ["println", "print", "eprintln", "exit", "abort"];
        if io_builtins.contains(&name) {
            self.error(
                format!("`@pure` function cannot call I/O builtin `{name}`"),
                span,
            );
            return;
        }
        // An INDIRECT call through a fn-typed VALUE (`f()` where `f` is a
        // function parameter or a local holding a closure, not a named
        // function) has an unverifiable callee -- it could be impure. A @pure
        // function calling one silently ran the side effect (check passed, run
        // did the I/O, and the enclosing fn was still marked pure -> a CSE/dead-
        // call miscompile). Reject it, like method/static dispatch, to keep
        // @pure sound. (Kryos has no "pure fn" parameter type to verify against,
        // so the conservative rejection is the only sound choice.)
        if let Some(vty) = self.env.lookup_var(name).cloned() {
            if matches!(self.engine.resolve(&vty), Type::Function { .. }) {
                self.error(
                    format!(
                        "`@pure` function cannot call through the function value `{name}` -- the callee's purity cannot be verified"
                    ),
                    span,
                );
                return;
            }
        }
        if self.pure_functions.contains(name) {
            return;
        }
        // Builtins that are side-effect free may be called from a @pure fn.
        let side_effect_free_builtins = [
            "len", "range", "to_string", "typeof", "sizeof", "min", "max", "min_f", "max_f",
            "abs", "abs_f", "sqrt", "pow", "floor", "ceil", "round", "log", "log2", "log10", "sin",
            "cos", "tan", "push", "pop", "contains", "keys", "values", "split", "trim",
            "starts_with", "ends_with", "to_upper", "to_lower", "char_at", "substring", "parse_int",
            "parse_float",
        ];
        if self.env.lookup_function(name).is_some()
            && !side_effect_free_builtins.contains(&name)
        {
            self.error(
                format!("`@pure` function cannot call non-pure function `{name}`"),
                span,
            );
        }
    }

    // ── TypeExpr → Type resolution ───────────────────────────────────

    /// Resolve an AST TypeExpr to a concrete Type.
    /// Reject `dyn Trait` in a CONTAINER position (array/tuple element,
    /// Option/Result/map/user-generic argument). Trait objects in containers
    /// are unimplemented at the codegen level and used to SEGFAULT or hang at
    /// runtime on both backends -- surface a clean compile error until
    /// fat-pointer container storage lands. Single `dyn Trait` positions
    /// (params, returns, lets, struct fields) remain fully supported.
    /// G4 round 24: does a value of this type hold a `dyn` anywhere it would be
    /// printed or compared (directly, in a container, or in a struct / enum field)?
    fn holds_dyn(&self, t: &Type, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        let go = |x: &Type| self.holds_dyn(x, depth + 1);
        match t {
            Type::DynTrait { .. } => true,
            Type::Array { element, .. } | Type::Set { element } => go(element),
            Type::Option { inner } => go(inner),
            Type::Result { ok, err } => go(ok) || go(err),
            Type::Map { key, value } => go(key) || go(value),
            Type::Tuple { elements } => elements.iter().any(go),
            // A type with its own `to_string` decides how it prints (G4 round 25);
            // `==` on one holding a `dyn` panics at runtime instead.
            Type::Struct { name, .. } | Type::Enum { name, .. } if self.env.lookup_method(name, "to_string").is_some() => false,
            Type::Struct { name, generics } => {
                generics.iter().any(go)
                    || self.env.lookup_struct(name).is_some_and(|d| d.fields.iter().any(|(_, f)| go(f)))
            }
            Type::Enum { name, generics } => {
                generics.iter().any(go)
                    || self
                        .env
                        .lookup_enum(name)
                        .is_some_and(|d| d.variants.iter().any(|(_, ps)| ps.iter().any(go)))
            }
            _ => false,
        }
    }

    fn reject_dyn_in_container<'a>(
        &mut self,
        container: &str,
        args: impl Iterator<Item = &'a TypeExpr>,
    ) -> bool {
        for a in args {
            if let TypeExpr::DynTrait { trait_name, span } = a {
                self.error_with_code(
                    format!(
                        "`dyn {trait_name}` cannot be stored in {container} yet -- trait objects in containers are unimplemented; use an enum with one variant per concrete type and `match`"
                    ),
                    *span,
                    kryos_errors::codes::E0110,
                );
                return true;
            }
            // An ACTOR value stored in an array/tuple/map loses its logical
            // actor type through the handle erasure (actors are opaque i64
            // handles), so a later `container[i].handler(...)` is lowered as an
            // ordinary unmangled call and fails to LINK (unresolved external
            // symbol = bare handler name) even though `check` passed. The
            // compiler only recovers an actor's type through a struct FIELD or a
            // function RETURN, not an array element / map value. Reject up front
            // with a clear diagnostic instead of the cryptic linker error.
            if let TypeExpr::Simple { name, span } = a {
                if self.actor_names.contains(name) {
                    self.error_with_code(
                        format!(
                            "actor `{name}` cannot be stored in {container} yet -- an actor in an array/map/tuple loses its type through the handle erasure, so a method call on it fails to link; hold it in a struct field or a plain local instead"
                        ),
                        *span,
                        kryos_errors::codes::E0110,
                    );
                    return true;
                }
            }
        }
        false
    }

    /// The resolved type of an alias with a fresh capability-row var for every
    /// function type in it, collected into `pending_cap_var_ids` like the vars
    /// `resolve_type_expr` makes for a written `fn(..) -> ..`. The vars the alias
    /// made when it was declared are one location shared by every use: a
    /// parameter of the alias type was never one of its function's own row vars,
    /// so no call freshened it, and a store through it was bound to a var every
    /// caller saw instead of being recorded as the function's effect.
    fn freshen_alias_rows(&mut self, ty: &Type) -> Type {
        if !crate::infer::InferenceEngine::type_has_fn(ty) {
            return ty.clone();
        }
        match ty {
            Type::Function { params, ret, caps } => {
                let caps = if caps.is_unknown() {
                    crate::ty::CapRow::unknown()
                } else {
                    let v = self.engine.fresh_cap_var();
                    self.pending_cap_var_ids.push(v);
                    crate::ty::CapRow::var(v)
                };
                let params = params.iter().map(|p| self.freshen_alias_rows(p)).collect();
                let ret = Box::new(self.freshen_alias_rows(ret));
                Type::Function { params, ret, caps }
            }
            Type::Array { element, size } => Type::Array {
                element: Box::new(self.freshen_alias_rows(element)),
                size: *size,
            },
            Type::Set { element } => Type::Set {
                element: Box::new(self.freshen_alias_rows(element)),
            },
            Type::Tuple { elements } => Type::Tuple {
                elements: elements.iter().map(|e| self.freshen_alias_rows(e)).collect(),
            },
            Type::Map { key, value } => Type::Map {
                key: Box::new(self.freshen_alias_rows(key)),
                value: Box::new(self.freshen_alias_rows(value)),
            },
            Type::Option { inner } => Type::Option {
                inner: Box::new(self.freshen_alias_rows(inner)),
            },
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(self.freshen_alias_rows(ok)),
                err: Box::new(self.freshen_alias_rows(err)),
            },
            Type::Struct { name, generics } => Type::Struct {
                name: name.clone(),
                generics: generics.iter().map(|g| self.freshen_alias_rows(g)).collect(),
            },
            Type::Enum { name, generics } => Type::Enum {
                name: name.clone(),
                generics: generics.iter().map(|g| self.freshen_alias_rows(g)).collect(),
            },
            Type::Reference { inner, mutable } => Type::Reference {
                inner: Box::new(self.freshen_alias_rows(inner)),
                mutable: *mutable,
            },
            Type::Shared { inner } => Type::Shared {
                inner: Box::new(self.freshen_alias_rows(inner)),
            },
            Type::Weak { inner } => Type::Weak {
                inner: Box::new(self.freshen_alias_rows(inner)),
            },
            Type::Pointer { inner, mutable } => Type::Pointer {
                inner: Box::new(self.freshen_alias_rows(inner)),
                mutable: *mutable,
            },
            other => other.clone(),
        }
    }

    pub fn resolve_type_expr(&mut self, te: &TypeExpr) -> Type {
        match te {
            TypeExpr::Simple { name, span } => {
                // Resolve `Self` to the current impl/trait target type.
                if name == "Self" {
                    // G4 round 17: signatures of a generic impl have `Self`
                    // rewritten to `Target<params>` before checking, so a `Self`
                    // still seen here is in a method body, where lowering reads
                    // it as the erased target (a silent wrong value on LLVM).
                    if let Some(Type::Struct { name: tn, generics } | Type::Enum { name: tn, generics }) =
                        &self.current_self_type
                    {
                        if !generics.is_empty() {
                            let tn = tn.clone();
                            self.error_with_code(
                                format!("`Self` inside a method body of a generic impl is not supported; write `{tn}<..>` with the impl's type parameters"),
                                *span,
                                kryos_errors::codes::E0110,
                            );
                            return Type::Error;
                        }
                    }
                    return if let Some(ref self_ty) = self.current_self_type {
                        self_ty.clone()
                    } else {
                        self.error_with_code(
                            "`Self` used outside of impl or trait block",
                            *span,
                            kryos_errors::codes::E0109,
                        );
                        Type::Error
                    };
                }
                if name == "Map" || name == "map" {
                    // Bare `map`/`Map`: create a map with fresh type variables
                    Type::Map {
                        key: Box::new(self.engine.fresh_var()),
                        value: Box::new(self.engine.fresh_var()),
                    }
                } else if name == "f32" {
                    // f32 works as a SCALAR: `let a: f32 = 3.14` (literal
                    // inference), arithmetic, and `as f32` casts -- those two
                    // positions resolve f32 directly WITHOUT reaching here
                    // (see Stmt::Let and Expr::Cast). Every OTHER annotation
                    // position (struct fields, fn params/returns, array/tuple
                    // elements, generic args) is NOT wired through either
                    // code generator: both backends ICE on an f32 struct
                    // field store or an f32 call argument (invalid cast
                    // float->i64 on AOT, verifier error on JIT). Reject with
                    // a clear diagnostic instead of crashing; mirrors the
                    // i128/u128 arm below. Full f32 layout support is
                    // backlogged.
                    self.error_with_code(
                        format!(
                            "`f32` is currently supported only for scalar locals, arithmetic, and `as f32` casts -- use `f64` in this position (f32 struct fields, params, returns, and collection elements are not yet wired through the code generators)"
                        ),
                        *span,
                        kryos_errors::codes::E0110,
                    );
                    Type::Error
                } else if name == "i128" || name == "u128" {
                    // 128-bit integers are declared in the type system but the
                    // code generators do not implement them: the Cranelift JIT
                    // hits a verifier ICE (`entered unreachable code`) and the
                    // LLVM AOT backend fails (`i128 but expected ptr`) on even a
                    // trivial `let a: i128 = 100`. Reject at type-check with a
                    // clear diagnostic instead of crashing the compiler; nothing
                    // in the stdlib/tests uses them (full 128-bit codegen is
                    // backlogged).
                    self.error_with_code(
                        format!(
                            "`{name}` is not yet supported by the code generator -- use `i64`/`u64`"
                        ),
                        *span,
                        kryos_errors::codes::E0110,
                    );
                    Type::Error
                } else if let Some(ty) = Type::from_name(name) {
                    ty
                } else {
                    // An in-scope generic parameter (registered as a type
                    // variable) shadows a same-named struct/enum: `fn id<T>(x:
                    // T)` beside a user `enum T` resolved `x` to the enum, so
                    // `id(5)` failed -- and any program defining `T` could not
                    // call a generic stdlib fn (`assert_eq<T>`).
                    if let Some(ty @ Type::Var(_)) = self.env.lookup_var(name) {
                        return ty.clone();
                    }
                    // Check if it's a known struct or enum name.
                    if self.env.lookup_struct(name).is_some() {
                        Type::Struct {
                            name: name.clone(),
                            generics: vec![],
                        }
                    } else if self.env.lookup_enum(name).is_some() {
                        Type::Enum {
                            name: name.clone(),
                            generics: vec![],
                        }
                    } else if let Some(ty) = self.env.lookup_var(name).cloned() {
                        // Type alias or generic parameter registered as a variable.
                        // An alias is its expansion: every use gets row vars of its
                        // own, exactly as if the type had been written out there.
                        if self.type_alias_types.get(name) == Some(&ty) {
                            self.freshen_alias_rows(&ty)
                        } else {
                            ty
                        }
                    } else {
                        self.error_with_code(
                            format!("unknown type `{name}`"),
                            *span,
                            kryos_errors::codes::E0101,
                        );
                        let known = self.env.all_type_names();
                        if let Some(suggestion) =
                            crate::suggest::closest_match(name, known.iter().map(|s| s.as_str()))
                        {
                            if let Some(diag) = self.diagnostics.last_mut() {
                                diag.notes.push(format!("did you mean `{suggestion}`?"));
                            }
                        }
                        Type::Error
                    }
                }
            }
            TypeExpr::Generic { name, args, span } => {
                if self.reject_dyn_in_container(&format!("`{name}<..>`"), args.iter()) {
                    return Type::Error;
                }
                // A rejected GENERIC type alias is registered as `Type::Error`
                // at its definition (which already reported the clear
                // not-yet-supported diagnostic). Resolve its uses to `Error` too
                // so they do not cascade into phantom-struct / enum-vs-struct
                // errors.
                if matches!(self.env.lookup_var(name), Some(Type::Error)) {
                    return Type::Error;
                }
                let resolved_args: Vec<Type> =
                    args.iter().map(|a| self.resolve_type_expr(a)).collect();

                // Handle well-known generic types.
                match name.as_str() {
                    "Option" => {
                        if resolved_args.len() == 1 {
                            Type::Option {
                                inner: Box::new(resolved_args[0].clone()),
                            }
                        } else {
                            self.error("Option expects exactly 1 type argument", *span);
                            Type::Error
                        }
                    }
                    "Result" => {
                        if resolved_args.len() == 2 {
                            Type::Result {
                                ok: Box::new(resolved_args[0].clone()),
                                err: Box::new(resolved_args[1].clone()),
                            }
                        } else {
                            self.error("Result expects exactly 2 type arguments", *span);
                            Type::Error
                        }
                    }
                    // The builtin `Map`/`Set` type sugar only applies when no
                    // user-defined struct of that name is in scope. This lets
                    // std::collections ship real generic `Set<T>` / `Map<..>`
                    // structs that shadow the builtin sugar (the `_` arm below
                    // resolves them as ordinary user structs). Bare `map<K,V>`
                    // literals keep working because nobody defines a struct
                    // named `map`.
                    "Map" | "map" if self.env.lookup_struct(name).is_none() => {
                        if resolved_args.len() == 2 {
                            Type::Map {
                                key: Box::new(resolved_args[0].clone()),
                                value: Box::new(resolved_args[1].clone()),
                            }
                        } else {
                            self.error("map expects exactly 2 type arguments", *span);
                            Type::Error
                        }
                    }
                    // chan<T> - channels are opaque i64 handles at runtime.
                    "chan" => Type::I64,
                    "Set" | "set" if self.env.lookup_struct(name).is_none() => {
                        if resolved_args.len() == 1 {
                            Type::Set {
                                element: Box::new(resolved_args[0].clone()),
                            }
                        } else {
                            self.error("set expects exactly 1 type argument", *span);
                            Type::Error
                        }
                    }
                    _ => {
                        // User-defined generic struct or enum.
                        if self.env.lookup_struct(name).is_some() {
                            Type::Struct {
                                name: name.clone(),
                                generics: resolved_args,
                            }
                        } else if self.env.lookup_enum(name).is_some() {
                            Type::Enum {
                                name: name.clone(),
                                generics: resolved_args,
                            }
                        } else {
                            // Treat as struct by default (forward reference).
                            Type::Struct {
                                name: name.clone(),
                                generics: resolved_args,
                            }
                        }
                    }
                }
            }
            TypeExpr::Array {
                element,
                size,
                span: _,
            } => {
                if self.reject_dyn_in_container("an array", std::iter::once(element.as_ref())) {
                    return Type::Error;
                }
                Type::Array {
                    element: Box::new(self.resolve_type_expr(element)),
                    size: *size,
                }
            }
            TypeExpr::Tuple { elements, span: _ } => {
                if self.reject_dyn_in_container("a tuple", elements.iter()) {
                    return Type::Error;
                }
                Type::Tuple {
                    elements: elements.iter().map(|e| self.resolve_type_expr(e)).collect(),
                }
            }
            TypeExpr::Function {
                params,
                ret,
                span: _,
            } => {
                // No `@{...}` surface syntax yet (Stage 1: representation +
                // inference only) -- every fn-typed position is therefore
                // "unannotated" by construction, and gets a fresh
                // capability-row variable per spec §2.3/§2.4. Collected
                // into `pending_cap_var_ids` so the caller resolving a
                // DECLARATION's own signature (register_decl) can drain it
                // into that declaration's `generic_cap_var_ids`; harmless
                // (simply unused) for any other resolution context (a
                // struct field, a `let` annotation, ...).
                let cap_var = self.engine.fresh_cap_var();
                self.pending_cap_var_ids.push(cap_var);
                Type::Function {
                    params: params.iter().map(|p| self.resolve_type_expr(p)).collect(),
                    ret: Box::new(self.resolve_type_expr(ret)),
                    caps: crate::ty::CapRow::var(cap_var),
                }
            }
            TypeExpr::Optional { inner, span: _ } => Type::Option {
                inner: Box::new(self.resolve_type_expr(inner)),
            },
            TypeExpr::Reference {
                inner,
                mutable,
                span: _,
            } => Type::Reference {
                inner: Box::new(self.resolve_type_expr(inner)),
                mutable: *mutable,
            },
            TypeExpr::Shared { inner, span: _ } => Type::Shared {
                inner: Box::new(self.resolve_type_expr(inner)),
            },
            TypeExpr::Weak { inner, span: _ } => Type::Weak {
                inner: Box::new(self.resolve_type_expr(inner)),
            },
            TypeExpr::Pointer {
                inner,
                mutable,
                span: _,
            } => Type::Pointer {
                inner: Box::new(self.resolve_type_expr(inner)),
                mutable: *mutable,
            },
            TypeExpr::DynTrait { trait_name, span } => {
                // Verify the trait exists.
                if self.env.lookup_trait(trait_name).is_none() {
                    self.error_with_code(
                        format!("unknown trait `{trait_name}`"),
                        *span,
                        kryos_errors::codes::E0105,
                    );
                    return Type::Error;
                }
                // G4 round 19: `dyn G` cannot name `G`'s type arguments, so the
                // call's `U` was free and the caller chose it (a forged `[i64]`
                // out of an `i64`). Not supported until it can be written.
                if self.env.lookup_trait(trait_name).is_some_and(|t| !t.generic_params.is_empty()) {
                    self.error_with_code(
                        format!("`dyn {trait_name}`: a trait with type parameters cannot be used as `dyn`"),
                        *span,
                        kryos_errors::codes::E0110,
                    );
                    return Type::Error;
                }
                if let Some(m) = self.self_param_traits.get(trait_name).cloned() {
                    self.error_with_code(
                        format!(
                            "`dyn {trait_name}`: method `{m}` takes or returns `Self`, so `{trait_name}` cannot be used as `dyn` (the value could be a different type)"
                        ),
                        *span,
                        kryos_errors::codes::E0110,
                    );
                    return Type::Error;
                }
                Type::DynTrait {
                    trait_name: trait_name.clone(),
                }
            }
            TypeExpr::Inferred { span: _ } => {
                // Create a fresh type variable to be inferred.
                self.engine.fresh_var()
            }
        }
    }

    // ── Declaration checking ─────────────────────────────────────────

    /// Remember how much every per-pass record holds right now, to roll a pass
    /// back with `discard_pass`. The records are the diagnostics, the `deny!`
    /// blocks and references the engine filed, the effect log and the three
    /// vectors the end-of-check export reads (`exported_expr_types`,
    /// `unbindable_calls`, `bridge_open_vars`): a pass that is repeated must not
    /// leave a second record of the same span behind (two records of one span
    /// that resolve to different type vars are exported as neither).
    fn pass_marks(&self) -> PassMarks {
        PassMarks {
            diagnostics: self.diagnostics.len(),
            denies: self.engine.deny_marks(),
            log: self.cap_effects_log.len(),
            exported: self.exported_expr_types.len(),
            unbindable: self.unbindable_calls.len(),
            bridge: self.bridge_open_vars.len(),
            any: (
                self.any_events.len(),
                self.any_sites.len(),
                self.any_scopes.len(),
                self.any_witnesses.len(),
                self.any_dispatches.len(),
            ),
        }
    }

    /// Drop everything a pass filed since `marks`. What stays is what the pass
    /// was run for: the substitution (rows only widen), the declarations' own
    /// rows and the store effects they recorded.
    fn discard_pass(&mut self, marks: &PassMarks) {
        self.diagnostics.truncate(marks.diagnostics);
        self.engine.truncate_denies(marks.denies);
        self.cap_effects_log.truncate(marks.log);
        self.denies_reported.clear();
        self.exported_expr_types.truncate(marks.exported);
        self.unbindable_calls.truncate(marks.unbindable);
        self.bridge_open_vars.truncate(marks.bridge);
        self.any_events.truncate(marks.any.0);
        self.any_sites.truncate(marks.any.1);
        self.any_scopes.truncate(marks.any.2);
        self.any_witnesses.truncate(marks.any.3);
        self.any_dispatches.truncate(marks.any.4);
    }

    /// Type-check an entire module.
    pub fn check_module(&mut self, module: &Module) {
        // An ACTOR name colliding with a struct/enum of the same name is a
        // hard error: an actor registers itself in the struct table (so
        // `self.field` resolves in handlers), so a same-named struct/enum
        // silently OVERWRITES the actor's field table, producing incoherent
        // "no field X" errors pointing INTO the actor's own valid body. (A
        // struct+enum same-name pair is fine -- disambiguated by `Name{}` vs
        // `Name.Variant` syntax -- so only the actor collision is rejected.)
        {
            let mut actor_names = std::collections::HashSet::new();
            let mut structy_names = std::collections::HashSet::new();
            for decl in &module.declarations {
                match decl {
                    Decl::Actor { name, .. } => {
                        actor_names.insert(name.clone());
                    }
                    Decl::Struct { name, .. } | Decl::Enum { name, .. } => {
                        structy_names.insert(name.clone());
                    }
                    _ => {}
                }
            }
            // A struct stores its fields INLINE, so a cycle of plain
            // struct-typed fields describes a value of infinite size. Nothing
            // rejected it: `struct A { b: B }  struct B { a: A }` type-checked
            // clean and then made the COMPILER recurse forever computing the
            // layout, dying with "stack overflow (unbounded recursion?)" --
            // a crash on a plausible modelling mistake, with no diagnostic
            // pointing at the cause. Report the cycle instead.
            //
            // Only DIRECT embedding counts. `[S]`, `map<K, S>` and `Option<S>`
            // are handles, so a cycle through one of them is finite and stays
            // legal (self-referential trees and linked lists keep working).
            {
                use std::collections::HashMap;
                fn direct_fields(t: &kryos_ast::TypeExpr, out: &mut Vec<String>) {
                    match t {
                        kryos_ast::TypeExpr::Simple { name, .. } => out.push(name.clone()),
                        // A tuple is stored inline too, so it propagates the cycle.
                        kryos_ast::TypeExpr::Tuple { elements, .. } => {
                            for e in elements {
                                direct_fields(e, out);
                            }
                        }
                        _ => {}
                    }
                }
                let mut edges: HashMap<String, Vec<String>> = HashMap::new();
                let mut spans: HashMap<String, kryos_errors::Span> = HashMap::new();
                for decl in &module.declarations {
                    if let Decl::Struct { name, fields, span, .. } = decl {
                        let mut outs = Vec::new();
                        for f in fields {
                            direct_fields(&f.ty, &mut outs);
                        }
                        edges.insert(name.clone(), outs);
                        spans.insert(name.clone(), *span);
                    }
                }
                // Only a struct with both a struct successor and a struct
                // predecessor left can be on a cycle: peel the rest off first
                // (linear), so a long acyclic chain of nested structs is not
                // walked once per struct (cubic: 1600 levels took 23 s, G4
                // round 8).
                let mut live: std::collections::HashSet<String> = edges.keys().cloned().collect();
                loop {
                    let mut indeg: HashMap<&str, usize> = HashMap::new();
                    for n in &live {
                        for m in edges.get(n).into_iter().flatten() {
                            if live.contains(m) {
                                *indeg.entry(m.as_str()).or_default() += 1;
                            }
                        }
                    }
                    let dead: Vec<String> = live
                        .iter()
                        .filter(|n| {
                            let has_out = edges.get(*n).into_iter().flatten().any(|m| live.contains(m));
                            !has_out || indeg.get(n.as_str()).copied().unwrap_or(0) == 0
                        })
                        .cloned()
                        .collect();
                    if dead.is_empty() {
                        break;
                    }
                    for n in dead {
                        live.remove(&n);
                    }
                }
                // Report each cycle once, at the declaration that closes it.
                let mut reported: std::collections::HashSet<String> = Default::default();
                for start in edges.keys() {
                    if reported.contains(start) || !live.contains(start) {
                        continue;
                    }
                    // Depth-first walk back to `start`; `parent` records the route.
                    let mut stack = vec![start.clone()];
                    let mut parent: HashMap<String, String> = HashMap::new();
                    let mut seen: std::collections::HashSet<String> = Default::default();
                    while let Some(node) = stack.pop() {
                        for next in edges.get(&node).into_iter().flatten() {
                            if next == start {
                                let mut route = vec![node.clone()];
                                let mut cur = node.clone();
                                while let Some(p) = parent.get(&cur) {
                                    route.push(p.clone());
                                    cur = p.clone();
                                }
                                route.reverse();
                                route.push(next.clone());
                                for n in &route {
                                    reported.insert(n.clone());
                                }
                                let Some(span) = spans.get(start).copied() else {
                                    continue;
                                };
                                self.error(
                                    format!(
                                        "recursive struct `{start}` has infinite size: {} -- a struct stores its fields inline, so this cycle can never be laid out; put one field behind an indirection (`[{next}]`, `map<str, {next}>`, or `Option<{next}>`)",
                                        route.join(" -> ")
                                    ),
                                    span,
                                );
                                stack.clear();
                                break;
                            }
                            if live.contains(next) && seen.insert(next.clone()) {
                                parent.insert(next.clone(), node.clone());
                                stack.push(next.clone());
                            }
                        }
                    }
                }
            }
            for decl in &module.declarations {
                if let Decl::Actor { name, span, .. } = decl {
                    if structy_names.contains(name) {
                        self.error(
                            format!(
                                "actor `{name}` collides with a struct or enum of the same name -- rename one; an actor and a struct/enum cannot share a name"
                            ),
                            *span,
                        );
                    }
                }
                let _ = &actor_names;
            }
        }
        // Top-level const dependency CYCLES (`A = B + 1; B = A + 1`, or routed
        // THROUGH a function `A = f(); fn f() { return A + 1 }`). The const
        // evaluator inlines each immutable const's initializer at its use
        // sites, so a cycle recursed to a runtime STACK OVERFLOW (exit 253).
        // (A direct self-reference `X = X + 1` is caught per-const below with a
        // targeted message; this pass covers mutual, longer, and
        // function-indirected cycles.) The graph is INTERPROCEDURAL: a const's
        // dependencies include every const reachable through the functions its
        // initializer calls (transitively), so indirection through a helper is
        // visible. Reported at check time.
        {
            let consts: Vec<(&str, &Expr, Span)> = module
                .declarations
                .iter()
                .filter_map(|d| match d {
                    Decl::Const {
                        name, value, span, ..
                    } => Some((name.as_str(), value.as_ref(), *span)),
                    _ => None,
                })
                .collect();
            let const_set: std::collections::HashSet<&str> =
                consts.iter().map(|(n, _, _)| *n).collect();
            // Every function's body-referenced names.
            let fns: std::collections::HashMap<&str, std::collections::HashSet<String>> = module
                .declarations
                .iter()
                .filter_map(|d| match d {
                    Decl::Function {
                        name,
                        body: Some(b),
                        ..
                    } => {
                        let mut names = std::collections::HashSet::new();
                        collect_names_block(b, &mut names);
                        Some((name.as_str(), names))
                    }
                    _ => None,
                })
                .collect();
            // Fixpoint: fn_consts[f] = consts f references directly + consts
            // reachable through the functions f calls (transitively).
            let mut fn_consts: std::collections::HashMap<&str, std::collections::HashSet<String>> =
                fns.iter()
                    .map(|(f, names)| {
                        (
                            *f,
                            names
                                .iter()
                                .filter(|n| const_set.contains(n.as_str()))
                                .cloned()
                                .collect(),
                        )
                    })
                    .collect();
            loop {
                let mut changed = false;
                for (f, names) in &fns {
                    let mut add: Vec<String> = Vec::new();
                    for called in names {
                        if let Some(cc) = fn_consts.get(called.as_str()) {
                            for c in cc {
                                if !fn_consts[f].contains(c) {
                                    add.push(c.clone());
                                }
                            }
                        }
                    }
                    if !add.is_empty() {
                        changed = true;
                        let e = fn_consts.get_mut(f).unwrap();
                        for c in add {
                            e.insert(c);
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
            // Per const: names its initializer references, expanded through any
            // functions it calls.
            let idx_of: std::collections::HashMap<&str, usize> =
                consts.iter().enumerate().map(|(i, (n, _, _))| (*n, i)).collect();
            let deps: Vec<Vec<usize>> = consts
                .iter()
                .enumerate()
                .map(|(i, (_, val, _))| {
                    let mut refs = std::collections::HashSet::new();
                    collect_names_expr(val, &mut refs);
                    let mut dep_consts: std::collections::HashSet<&str> = std::collections::HashSet::new();
                    for r in &refs {
                        if const_set.contains(r.as_str()) {
                            dep_consts.insert(r.as_str());
                        }
                        if let Some(cc) = fn_consts.get(r.as_str()) {
                            for c in cc {
                                dep_consts.insert(c.as_str());
                            }
                        }
                    }
                    // Self-edges are KEPT: a const that depends on itself
                    // through a function (`let A = helper()` where helper reads
                    // A) is a real cycle with no other node, and the direct
                    // `A = A + 1` self-edge is a cycle too. Both are reported
                    // here (the per-const direct-self check was removed as
                    // redundant with this).
                    let _ = i;
                    dep_consts
                        .iter()
                        .filter_map(|c| idx_of.get(c).copied())
                        .collect()
                })
                .collect();
            // DFS cycle detection (0=unvisited, 1=in-stack, 2=done). A
            // self-edge (v == u) is detected because state[u] is already 1.
            let n = consts.len();
            let mut state = vec![0u8; n];
            fn dfs(u: usize, deps: &[Vec<usize>], state: &mut [u8]) -> bool {
                state[u] = 1;
                for &v in &deps[u] {
                    if state[v] == 1 {
                        return true;
                    }
                    if state[v] == 0 && dfs(v, deps, state) {
                        return true;
                    }
                }
                state[u] = 2;
                false
            }
            let mut reported = false;
            for i in 0..n {
                if state[i] == 0 && dfs(i, &deps, &mut state) && !reported {
                    reported = true;
                    self.error_with_code(
                        format!(
                            "circular dependency among top-level consts (including `{}`) -- their values depend on each other (directly or through a called function) and cannot be resolved",
                            consts[i].0
                        ),
                        consts[i].2,
                        kryos_errors::codes::E0102,
                    );
                }
            }
        }
        // Pass 0: pre-register all struct/enum NAMES so self-referential
        // types (e.g. `struct Expr { left: [Expr] }`) can resolve.
        for decl in &module.declarations {
            self.pre_register_type_name(decl);
        }
        // First pass: register all type and function declarations.
        for decl in &module.declarations {
            self.register_decl(decl);
            // Track annotated functions.
            if let Decl::Function {
                name, annotations, ..
            } = decl
            {
                for ann in annotations {
                    match ann.name.as_str() {
                        "deprecated" => {
                            self.deprecated_functions.insert(name.clone());
                        }
                        "pure" => {
                            self.pure_functions.insert(name.clone());
                        }
                        _ => {}
                    }
                }
            }
        }
        // Pre-pass: bind every actor handler's OWN capability row before any
        // body that may call it is checked.
        //
        // A handler's row is only known once its body has been walked, so a
        // caller declared EARLIER in the module (`actor Sender` before `actor
        // Receiver`) walks its own body while the callee's `own_cap_var` is
        // still unbound. The dispatch site then snapshots that bare var and
        // applies the callee's instantiation map to it -- but the map is keyed
        // on the callee's `generic_cap_var_ids`, and a bare unbound var is not
        // one of them, so the remap is a no-op and the row never gets expressed
        // in terms of anything the CALLER can bind. The chain terminates on a
        // var no call site will ever touch, and the call costs zero authority.
        // This is LEDGER item 33, and it is SILENT: enforcement runs, resolves
        // an open row, and passes.
        //
        // Measured: the identical program with `Receiver` declared FIRST is
        // correctly rejected -- only declaration order differed.
        //
        // Safe to run twice because `bind_cap_var` UNIONS rather than
        // overwrites (rows only widen), and diagnostics from this pass are
        // discarded so the real pass below is the only one that reports.
        let diag_mark = self.diagnostics.len();
        let deny_marks = self.engine.deny_marks();
        let any_marks = self.pass_marks().any;
        for decl in &module.declarations {
            if matches!(decl, Decl::Actor { .. }) {
                self.check_decl(decl);
            }
        }
        self.diagnostics.truncate(diag_mark);
        // The item-6 records of a pass whose diagnostics are discarded go with it.
        self.any_events.truncate(any_marks.0);
        self.any_sites.truncate(any_marks.1);
        self.any_scopes.truncate(any_marks.2);
        self.any_witnesses.truncate(any_marks.3);
        self.any_dispatches.truncate(any_marks.4);
        // The `deny!` blocks and references this pass filed belong to a pass whose
        // diagnostics are discarded; the real pass below files them again.
        self.engine.truncate_denies(deny_marks);
        self.denies_reported.clear();

        // Second pass: check function bodies and expressions.
        let marks2 = self.pass_marks();
        for (i, decl) in module.declarations.iter().enumerate() {
            self.engine.set_current_decl(Some(i));
            self.check_decl(decl);
        }
        self.engine.set_current_decl(None);
        // A reference that precedes the declaration it names reads the callee's
        // row, and the stores the callee's body makes, before the callee's body
        // was checked: nothing of the callee reaches the caller's own parameters
        // and a helper that only hands a parameter on (`reg1(f)` calling
        // `reg2(f)`, which stores it) leaves no effect of its own for the code
        // above it. So a `deny!` verdict depended on declaration order (LEDGER
        // items 124 and 125, and every shape that only reorders them: a chain of
        // forward helpers, a recursion that swaps its parameters, a long cycle).
        //
        // When the module holds a `deny!` whose row can still change, check every
        // body once more in call-graph order (callee before caller, a cycle
        // re-checked until a round settles nothing new) with the results thrown
        // away, so the pass that reports sees every callee's summary built.
        // Rows only widen (`bind_cap_var` unions), so the extra pass is safe in
        // the same way the actor pre-pass above is, and it has no output of its
        // own: it cannot accept anything the textual pass rejected.
        let order = if self.engine.deny_marks().0 > marks2.denies.0 {
            self.engine.callee_first_order(module.declarations.len())
        } else {
            None
        };
        if let Some(order) = order {
            self.discard_pass(&marks2);
            let watermark = self.engine.cap_var_watermark();
            let mut unsettled: Option<Span> = None;
            for group in &order {
                let mut prev = if group.cyclic {
                    Some(self.engine.convergence_stamp(&group.owners, watermark))
                } else {
                    None
                };
                let mut rounds = 0usize;
                // The stamp is a finite lattice and rows only widen, so the loop
                // always converges; the bound is a runaway stop sized by the
                // number of cap vars that exist (a rotation of K parameters
                // between two functions needs about K rounds). Hitting it is a
                // program whose rows this pass could not settle: it is rejected
                // below, never accepted unjudged.
                let limit = 2 * (watermark as usize) + 64;
                loop {
                    for &i in &group.members {
                        self.engine.set_current_decl(Some(i));
                        self.check_decl(&module.declarations[i]);
                    }
                    if !group.cyclic {
                        break;
                    }
                    let now = self.engine.convergence_stamp(&group.owners, watermark);
                    rounds += 1;
                    if prev.as_ref() == Some(&now) {
                        break;
                    }
                    if rounds >= limit {
                        unsettled.get_or_insert(module.declarations[group.members[0]].span());
                        break;
                    }
                    prev = Some(now);
                }
            }
            self.engine.set_current_decl(None);
            self.discard_pass(&marks2);
            for (i, decl) in module.declarations.iter().enumerate() {
                self.engine.set_current_decl(Some(i));
                self.check_decl(decl);
            }
            self.engine.set_current_decl(None);
            if let Some(span) = unsettled {
                self.error_with_code(
                    "the capability rows of this group of mutually recursive functions did not settle, so no `deny!` verdict can be trusted here; split the cycle or reduce the number of function-typed parameters passed around it",
                    span,
                    kryos_errors::codes::E0110,
                );
            }
        }

        // A constant operation no typed context consumed is an i64 operation.
        self.resolve_pending_konsts();
        self.check_map_key_types();
        self.derive_dispatch_reqs();
        self.check_generic_instantiations();
        self.check_deferred_indexes();
        self.export_lambda_param_types();

        // Every `deny!` block is judged on the row its body was charged, and the
        // row mentions vars that only a later declaration, a later store or a
        // reference binds. Now nothing can bind any more: take the verdict
        // (LEDGER root R3). A violation the block already reported when it was
        // checked is not reported twice.
        for v in self.engine.settle_denies() {
            if !self.denies_reported.insert((v.span, v.denied.clone())) {
                continue;
            }
            let mut diag = Diagnostic::error(format!(
                "capability `{}` is denied in this block, but the block uses it",
                v.denied
            ))
            .with_label(v.span, "here")
            .with_code(kryos_errors::codes::E0110);
            if let Some(via) = v.via {
                diag = diag.with_label(
                    via,
                    "the authority reaches the block through this reference",
                );
            }
            self.diagnostics.push(diag);
        }
    }

    /// Pre-register struct/enum names with empty fields so self-referential
    /// types resolve during the full registration pass.
    fn pre_register_type_name(&mut self, decl: &Decl) {
        match decl {
            Decl::Struct { name, generics, .. } => {
                self.env.define_struct(StructDef {
                    name: name.clone(),
                    generic_params: generics.iter().map(|g| g.name.clone()).collect(),
                    generic_var_ids: vec![],
                    fields: vec![],
                });
            }
            Decl::Enum { name, generics, .. } => {
                self.env.define_enum(EnumDef {
                    name: name.clone(),
                    generic_params: generics.iter().map(|g| g.name.clone()).collect(),
                    generic_var_ids: vec![],
                    variants: vec![],
                });
            }
            // An actor is, to the type system, a struct-like handle: its name is
            // a type and a zero-arg constructor (`Counter()` spawns it). Register
            // the name here so it resolves during the full pass.
            Decl::Actor { name, .. } => {
                self.actor_names.insert(name.clone());
                self.env.define_struct(StructDef {
                    name: name.clone(),
                    generic_params: vec![],
                    generic_var_ids: vec![],
                    fields: vec![],
                });
            }
            _ => {}
        }
    }

    /// Note which top-level declaration is being registered or checked: the
    /// OUTERMOST one only, since a nested call (an impl's methods, an extern
    /// block's items) belongs to the top-level declaration that holds it. Returns
    /// whether this call is the outermost, for `leave_decl`.
    fn enter_decl(&mut self, decl: &Decl) -> bool {
        if self.cur_decl_addr != 0 {
            return false;
        }
        self.cur_decl_addr = decl as *const Decl as usize;
        self.cur_decl_file = Some(decl.span().file_id);
        true
    }

    fn leave_decl(&mut self, outermost: bool) {
        if outermost {
            self.cur_decl_addr = 0;
            self.cur_decl_file = None;
        }
    }

    /// B9: a field of a stdlib `@opaque` struct (a raw heap address, a file or
    /// socket descriptor, a native handle) read, written, destructured or set
    /// by a struct literal outside the stdlib's own code. Built from a plain
    /// integer, such a struct makes the stdlib dereference any address or
    /// reach any descriptor with no capability declared.
    fn check_opaque_access(&mut self, struct_name: &str, what: &str, span: Span) {
        if !self.opaque_structs.contains(struct_name) {
            return;
        }
        if self.cur_decl_file.is_some_and(is_stdlib_file) {
            return;
        }
        self.error_with_code(
            format!(
                "`{struct_name}` is an opaque stdlib runtime handle: {what} is allowed only inside the stdlib (use its functions and methods)"
            ),
            span,
            kryos_errors::codes::E0505,
        );
    }

    /// Register a declaration in the environment (forward declaration pass).
    fn register_decl(&mut self, decl: &Decl) {
        let outermost = self.enter_decl(decl);
        self.register_decl_inner(decl);
        self.leave_decl(outermost);
    }

    fn register_decl_inner(&mut self, decl: &Decl) {
        match decl {
            Decl::Function {
                name,
                generics,
                params,
                ret_ty,
                body,
                span,
                ..
            } => {
                // Duplicate top-level function: two DEFINED user fns with the
                // same name, or a defined local fn colliding with an IMPORTED
                // one -- previously passed `kryos check` silently and died in
                // codegen with a raw internal "Duplicate definition of
                // identifier" dump. Only a BODIED definition reserves the
                // name: a bodyless forward declaration (`fn f(..) -> T` with no
                // block, used for mutual recursion / prototypes) followed by
                // its definition is legal and must NOT be flagged. (Import-vs-
                // import collisions are already caught by the resolver.)
                if body.is_some() && !self.seen_fn_names.insert(name.clone()) {
                    self.error(
                        format!(
                            "duplicate definition of function `{name}` -- a function with this name is already defined (or imported) in this program"
                        ),
                        *span,
                    );
                }
                self.check_duplicate_params(params, &format!("function `{name}`"));
                self.check_duplicate_generics(generics, &format!("function `{name}`"), *span);
                // Temporarily bind generic params so they resolve in param/return types.
                // Capture the type variable IDs so we can instantiate fresh copies
                // at each call site (prevents generic pinning bug).
                // Also register trait bounds keyed by the *sig* var IDs - these
                // are the IDs that show up in parameter types when the function
                // body is checked, so MethodCall bound-resolution must see them.
                let mut generic_var_ids = Vec::new();
                if !generics.is_empty() {
                    self.env.push_scope();
                    for gp in generics {
                        let tv = self.engine.fresh_var();
                        if let Type::Var(id) = &tv {
                            generic_var_ids.push(*id);
                            if !gp.bounds.is_empty() {
                                self.generic_var_bounds
                                    .insert(*id, gp.bounds.clone());
                            }
                        }
                        self.env.define_var(gp.name.clone(), tv);
                    }
                }

                // Capability-row inference (Stage 1): every unannotated
                // fn-typed param/return position resolved below gets a
                // fresh row var (`resolve_type_expr`'s `TypeExpr::Function`
                // arm), collected into `pending_cap_var_ids`. Clear first
                // so only THIS declaration's own positions are drained.
                self.pending_cap_var_ids.clear();
                let param_types: Vec<(String, Type)> = params
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        let ty =
                            p.ty.as_ref()
                                .map(|t| self.resolve_type_expr(t))
                                .unwrap_or_else(|| self.engine.fresh_var());
                        // Record which params were rejected specifically as a
                        // dyn-in-container annotation (see
                        // `dyn_container_reject_params`) so a call-site array
                        // literal passed for this exact param can skip its
                        // own pairwise element-unify without touching the
                        // general Type::Error unify-anything path.
                        if ty == Type::Error
                            && matches!(
                                p.ty.as_ref(),
                                Some(TypeExpr::Array { element, .. })
                                    if matches!(element.as_ref(), TypeExpr::DynTrait { .. })
                            )
                        {
                            self.dyn_container_reject_params
                                .insert((name.clone(), i));
                        }
                        // LEDGER item 6: an `any` parameter the body uses only as
                        // the haystack of `contains(p, ..)` takes a `str` correctly.
                        if matches!(
                            p.ty.as_ref(),
                            Some(TypeExpr::Simple { name: tn, .. }) if tn == "any" || tn == "Any"
                        ) {
                            if let Some(b) = body.as_ref() {
                                if Self::param_used_only_as_contains_haystack(
                                    &format!("{b:?}"),
                                    &p.name,
                                ) {
                                    self.any_str_safe_params.insert((name.clone(), i));
                                }
                            }
                        }
                        (p.name.clone(), ty)
                    })
                    .collect();

                let ret = ret_ty
                    .as_ref()
                    .map(|t| self.resolve_type_expr(t))
                    .unwrap_or(Type::Void);

                if !generics.is_empty() {
                    self.env.pop_scope();
                }

                let generic_cap_var_ids = std::mem::take(&mut self.pending_cap_var_ids);
                // This declaration's OWN total capability requirement --
                // bound once the body is actually walked (`check_decl`);
                // see `FunctionSig::own_cap_var`'s doc comment.
                let own_cap_var = self.engine.fresh_cap_var();
                let sig = FunctionSig {
                    name: name.clone(),
                    generic_params: generics.iter().map(|g| g.name.clone()).collect(),
                    generic_var_ids,
                    generic_cap_var_ids,
                    own_cap_var,
                    params: param_types,
                    ret,
                };
                self.env.define_function(sig);
            }
            Decl::Struct {
                name,
                generics,
                fields,
                span,
                annotations,
                ..
            } => {
                if annotations.iter().any(|a| a.name == "opaque") && is_stdlib_file(span.file_id) {
                    self.opaque_structs.insert(name.clone());
                }
                // Duplicate field names in the DECLARATION. Fields are stored
                // positionally in a Vec with no uniqueness check, so which of
                // two same-named fields a literal/access resolved to was
                // implementation-defined -- silent wrong data. Mirrors the
                // duplicate-function check above.
                {
                    let mut seen_fields = std::collections::HashSet::new();
                    for f in fields {
                        if !seen_fields.insert(f.name.as_str()) {
                            self.error(
                                format!(
                                    "duplicate field `{}` in struct `{name}` -- each field name may appear only once",
                                    f.name
                                ),
                                *span,
                            );
                        }
                    }
                }
                self.check_duplicate_generics(generics, &format!("struct `{name}`"), *span);
                // Bind generic params so they resolve in field types.
                let mut generic_var_ids = Vec::new();
                if !generics.is_empty() {
                    self.env.push_scope();
                    for gp in generics {
                        let tv = self.engine.fresh_var();
                        if let Type::Var(id) = &tv {
                            generic_var_ids.push(*id);
                        }
                        self.env.define_var(gp.name.clone(), tv);
                    }
                }
                let field_types: Vec<(String, Type)> = fields
                    .iter()
                    .map(|f| (f.name.clone(), self.resolve_type_expr(&f.ty)))
                    .collect();
                // A struct field is storage shared by every value of the struct
                // (the declaration owns ONE row var per fn-typed field), so a
                // closure stored into it must widen that row (LEDGER root R2).
                for (_, t) in &field_types {
                    self.engine.mark_slot_rows(t, true);
                }
                if !generics.is_empty() {
                    self.env.pop_scope();
                }
                self.env.define_struct(StructDef {
                    name: name.clone(),
                    generic_params: generics.iter().map(|g| g.name.clone()).collect(),
                    generic_var_ids,
                    fields: field_types,
                });
            }
            Decl::Enum {
                name,
                generics,
                variants,
                span,
                ..
            } => {
                // Duplicate variant names. Variants are tag-indexed by
                // POSITION, so two same-named variants gave the constructor
                // and every match arm an ambiguous tag -- which one won was
                // implementation-defined (silent wrong dispatch).
                {
                    let mut seen_variants = std::collections::HashSet::new();
                    for v in variants {
                        if !seen_variants.insert(v.name.as_str()) {
                            self.error(
                                format!(
                                    "duplicate variant `{}` in enum `{name}` -- each variant name may appear only once",
                                    v.name
                                ),
                                *span,
                            );
                        }
                    }
                }
                self.check_duplicate_generics(generics, &format!("enum `{name}`"), *span);
                // Bind generic params so they resolve in variant field types.
                let mut generic_var_ids = Vec::new();
                if !generics.is_empty() {
                    self.env.push_scope();
                    for gp in generics {
                        let tv = self.engine.fresh_var();
                        if let Type::Var(id) = &tv {
                            generic_var_ids.push(*id);
                        }
                        self.env.define_var(gp.name.clone(), tv);
                    }
                }
                let variant_types: Vec<(String, Vec<Type>)> = variants
                    .iter()
                    .map(|v| {
                        let tys = v.fields.iter().map(|t| self.resolve_type_expr(t)).collect();
                        (v.name.clone(), tys)
                    })
                    .collect();
                // G4 round 10: an actor payload was copied, printed and freed
                // as a struct pointer (the actor id dereferenced, rc 139), as
                // in an array / tuple / map (rejected the same way).
                for v in variants {
                    for t in &v.fields {
                        if let TypeExpr::Simple { name: an, span: tspan } = t {
                            if self.actor_names.contains(an) {
                                self.error_with_code(
                                    format!(
                                        "actor `{an}` cannot be stored in an enum payload yet -- it would be copied and freed as a struct; hold it in a plain local instead"
                                    ),
                                    *tspan,
                                    kryos_errors::codes::E0110,
                                );
                            }
                        }
                    }
                }
                // An enum payload is storage like a struct field (R2).
                for (_, tys) in &variant_types {
                    for t in tys {
                        self.engine.mark_slot_rows(t, true);
                    }
                }
                if !generics.is_empty() {
                    self.env.pop_scope();
                }
                self.env.define_enum(EnumDef {
                    name: name.clone(),
                    generic_params: generics.iter().map(|g| g.name.clone()).collect(),
                    generic_var_ids,
                    variants: variant_types,
                });
            }
            Decl::Impl {
                target,
                trait_name,
                methods,
                generics: impl_generics,
                span: impl_span,
                ..
            } => {
                // Set Self type for the duration of this impl block registration.
                let prev_self = self.current_self_type.take();
                // G4 round 15: a bare `impl Bx` of a generic `Bx<T>` is checked as
                // `impl<T> Bx<T>`, so what its body does with `T` holds for every
                // receiver (it was inferred from use and ran on any instantiation).
                let implicit_generics = self.implicit_impl_generics(target, impl_generics, *impl_span);
                let impl_generics: &Vec<kryos_ast::GenericParam> =
                    implicit_generics.as_ref().unwrap_or(impl_generics);

                self.check_duplicate_generics(
                    impl_generics,
                    &format!("impl `{target}`"),
                    *impl_span,
                );

                // Detect a method-name collision with a method already registered
                // on this type from ANOTHER impl block (two same-named methods --
                // from two traits, or a trait impl + an inherent impl -- mangle to
                // the same symbol `Type__method` and fail at codegen with an
                // internal DuplicateDefinition). Report it cleanly at check time.
                // (No prior impl's methods for THIS block are registered yet, so
                // lookup_method only sees earlier impls -- the same-BLOCK set
                // below covers sibling duplicates, which previously escaped to
                // the same internal codegen dump.)
                let mut block_methods = std::collections::HashSet::new();
                for m in methods {
                    if let Decl::Function {
                        name: mname,
                        params: mparams,
                        generics: mgenerics,
                        span: mspan,
                        ..
                    } = m
                    {
                        if self.env.lookup_method(target, mname).is_some() {
                            self.error(
                                format!(
                                    "type `{target}` already has a method named `{mname}` from another impl block; a type cannot define the same method name twice (both mangle to the same symbol). Rename one, or merge the impls"
                                ),
                                *mspan,
                            );
                        }
                        if !block_methods.insert(mname.as_str()) {
                            self.error(
                                format!(
                                    "type `{target}` defines method `{mname}` twice in the same impl block -- both mangle to the same symbol; rename one"
                                ),
                                *mspan,
                            );
                        }
                        self.check_duplicate_params(mparams, &format!("method `{mname}`"));
                        self.check_duplicate_generics(
                            mgenerics,
                            &format!("method `{mname}`"),
                            *mspan,
                        );
                    }
                }

                // Bring the impl's own type parameters (`impl<T> Box<T>`) into
                // scope as fresh type vars so method signatures that mention
                // them (`self: Box<T>`, `-> T`) resolve instead of raising
                // E0101. Concrete impls (`impl Box<i64>`) have no generics, so
                // this is a no-op for them.
                let scoped_impl_generics = !impl_generics.is_empty();
                // Capture the impl's generic var ids so each method signature
                // can record them. Without this the sigs carry
                // `generic_var_ids: vec![]` and are treated as non-generic:
                // `instantiate_sig` skips freshening, so the impl's return-type
                // var is SHARED across every call site. Calling `.get()` on
                // Box<str> then `let x: f64 = box_f64.get()` then failed with
                // "expected f64, found str" -- cross-instantiation
                // contamination through the shared var.
                let mut impl_generic_var_ids: Vec<u32> = Vec::new();
                if scoped_impl_generics {
                    self.env.push_scope();
                    for gp in impl_generics {
                        let tv = self.engine.fresh_var();
                        if let Type::Var(id) = &tv {
                            impl_generic_var_ids.push(*id);
                            if !gp.bounds.is_empty() {
                                self.generic_var_bounds.insert(*id, gp.bounds.clone());
                            }
                        }
                        self.env.define_var(gp.name.clone(), tv);
                    }
                }

                // Resolve the impl target type once for binding `self` params.
                // G4 round 17: in a generic impl `Self` is the target applied to
                // the impl's own parameters (the R15 target rule makes them
                // positional), so `fn cp(self) -> Self { B { v: self.v } }`
                // unifies instead of comparing `B` with `B<?T>`.
                let target_arity = self
                    .env
                    .lookup_struct(target)
                    .map(|d| d.generic_params.len())
                    .or_else(|| self.env.lookup_enum(target).map(|d| d.generic_params.len()))
                    .unwrap_or(0);
                let self_generics: Vec<Type> = if target_arity > 0 && impl_generic_var_ids.len() >= target_arity {
                    impl_generic_var_ids[..target_arity].iter().map(|id| Type::Var(*id)).collect()
                } else {
                    vec![]
                };
                let impl_target_ty = if self.env.lookup_struct(target).is_some() {
                    Some(Type::Struct {
                        name: target.clone(),
                        generics: self_generics,
                    })
                } else if self.env.lookup_enum(target).is_some() {
                    Some(Type::Enum {
                        name: target.clone(),
                        generics: self_generics,
                    })
                } else {
                    None
                };

                self.current_self_type = impl_target_ty.clone();

                let method_sigs: Vec<FunctionSig> = methods
                    .iter()
                    .filter_map(|m| {
                        if let Decl::Function {
                            name,
                            generics,
                            params,
                            ret_ty,
                            ..
                        } = m
                        {
                            self.pending_cap_var_ids.clear();
                            let param_types: Vec<(String, Type)> = params
                                .iter()
                                .map(|p| {
                                    let ty = if p.name == "self" && p.ty.is_none() {
                                        // `self` with no annotation gets the impl target type.
                                        impl_target_ty
                                            .clone()
                                            .unwrap_or_else(|| self.engine.fresh_var())
                                    } else {
                                        p.ty.as_ref()
                                            .map(|t| self.resolve_type_expr(t))
                                            .unwrap_or_else(|| self.engine.fresh_var())
                                    };
                                    (p.name.clone(), ty)
                                })
                                .collect();
                            let ret = ret_ty
                                .as_ref()
                                .map(|t| self.resolve_type_expr(t))
                                .unwrap_or(Type::Void);
                            // NOTE (Stage 1 scope): impl-method own_cap_var is
                            // allocated fresh but left UNBOUND here -- a
                            // method's body-accumulated row is not wired
                            // back into it in this stage (only top-level
                            // functions, lambdas, and actor handlers are).
                            // An unbound var resolves to itself (stays
                            // open) in the debug dump, never to a silently
                            // wrong empty set -- a disclosed limitation,
                            // not a soundness gap, since nothing enforces
                            // on this yet.
                            let method_generic_cap_var_ids =
                                std::mem::take(&mut self.pending_cap_var_ids);
                            let method_own_cap_var = self.engine.fresh_cap_var();
                            Some(FunctionSig {
                                name: name.clone(),
                                generic_params: generics.iter().map(|g| g.name.clone()).collect(),
                                // Record the impl's generic vars so per-call
                                // instantiation freshens them (fixes the shared-
                                // var contamination). Vars the method does not
                                // mention are a no-op during instantiation.
                                generic_var_ids: impl_generic_var_ids.clone(),
                                generic_cap_var_ids: method_generic_cap_var_ids,
                                own_cap_var: method_own_cap_var,
                                params: param_types,
                                ret,
                            })
                        } else {
                            None
                        }
                    })
                    .collect();
                // Impl methods are NOT registered as global functions.
                // They live only in the `impls` map and are looked up via
                // `lookup_method`. The per-impl-method check site below
                // pushes a scope and defines the method signature there,
                // so `check_decl(Function)` can find the right param types
                // (including `self`) while checking the method body.
                //
                // This avoids polluting the global namespace: a stdlib impl
                // method named `push` no longer shadows the `push` builtin
                // for unrelated call sites - including call sites inside
                // sibling impl method bodies.
                let _ = &method_sigs;

                // Pop the impl-generic scope NOW: the method signatures are
                // fully resolved (their Var ids persist in the type engine),
                // and `define_impl` below registers into the *current* scope.
                // If we popped after define_impl, the registration would land
                // in this temporary scope and be discarded -- the method would
                // then be "not found" at every call site.
                if scoped_impl_generics {
                    self.env.pop_scope();
                }

                // If this is a trait impl, inherit default methods from the
                // trait that are not explicitly overridden in this impl block.
                let mut all_method_sigs = method_sigs.clone();
                if let Some(ref tname) = trait_name {
                    if let Some(trait_def) = self.env.lookup_trait(tname).cloned() {
                        let explicit_names: std::collections::HashSet<&str> =
                            method_sigs.iter().map(|s| s.name.as_str()).collect();
                        for trait_method in &trait_def.methods {
                            if !explicit_names.contains(trait_method.name.as_str()) {
                                // Rewrite the `self` parameter type to the concrete
                                // impl target type.
                                let rewritten_params: Vec<(String, Type)> = trait_method
                                    .params
                                    .iter()
                                    .map(|(pname, pty)| {
                                        if pname == "self" {
                                            (
                                                pname.clone(),
                                                impl_target_ty
                                                    .clone()
                                                    .unwrap_or_else(|| pty.clone()),
                                            )
                                        } else {
                                            (pname.clone(), pty.clone())
                                        }
                                    })
                                    .collect();
                                let default_sig = FunctionSig {
                                    name: trait_method.name.clone(),
                                    generic_params: trait_method.generic_params.clone(),
                                    generic_var_ids: trait_method.generic_var_ids.clone(),
                                    // Inherits the trait's own (unbound --
                                    // see the impl-method site above)
                                    // capability-row vars verbatim; a
                                    // default method's body is the TRAIT's
                                    // body, not re-walked per impl.
                                    generic_cap_var_ids: trait_method.generic_cap_var_ids.clone(),
                                    own_cap_var: trait_method.own_cap_var,
                                    params: rewritten_params,
                                    ret: trait_method.ret.clone(),
                                };
                                // Inherited trait defaults: also kept out of
                                // the global function table; available via
                                // method/static-method lookup only.
                                all_method_sigs.push(default_sig);
                            }
                        }
                    }
                }

                self.env
                    .define_impl(target.clone(), trait_name.clone(), all_method_sigs);
                // Record the (type, trait) pair for `dyn Trait` coercion
                // verification in unify (backlog #18/#34).
                if let Some(ref tname) = trait_name {
                    self.engine
                        .register_trait_impl(target.clone(), tname.clone());
                }

                // (impl-generic scope already popped above, before define_impl)
                self.current_self_type = prev_self;
            }
            Decl::Trait {
                name,
                generics,
                methods,
                span: trait_span,
                ..
            } => {
                // Duplicate method declarations in one trait -- the second
                // silently shadowed the first in the method table.
                {
                    let mut trait_methods = std::collections::HashSet::new();
                    for m in methods {
                        if let Decl::Function {
                            name: mname,
                            params: mparams,
                            generics: mgenerics,
                            span: mspan,
                            ..
                        } = m
                        {
                            if !trait_methods.insert(mname.as_str()) {
                                self.error(
                                    format!(
                                        "trait `{name}` declares method `{mname}` twice -- each method name may appear only once"
                                    ),
                                    *mspan,
                                );
                            }
                            self.check_duplicate_params(mparams, &format!("method `{mname}`"));
                            self.check_duplicate_generics(
                                mgenerics,
                                &format!("method `{mname}`"),
                                *mspan,
                            );
                        }
                    }
                }
                self.check_duplicate_generics(generics, &format!("trait `{name}`"), *trait_span);
                // Set Self to DynTrait so `self: Self` in trait method
                // signatures resolves correctly.
                let prev_self = self.current_self_type.take();
                self.current_self_type = Some(Type::DynTrait {
                    trait_name: name.clone(),
                });

                // Pre-register the trait NAME (empty methods) before resolving
                // its method signatures, so a method mentioning `dyn <this
                // trait>` -- e.g. a default method comparing two values of the
                // trait, `fn bigger(self, o: dyn Areo) -> bool` -- resolves
                // instead of a false E0105 unknown-trait. The complete def
                // (with methods) overwrites this stub below.
                self.env.define_trait(crate::env::TraitDef {
                    name: name.clone(),
                    generic_params: generics.iter().map(|g| g.name.clone()).collect(),
                    methods: vec![],
                });

                // Bring the trait's own declared type parameters
                // (`trait Foo<T>`) into scope as fresh type vars so method
                // signatures that mention them (`fn convert(self: Self) -> T`)
                // resolve instead of raising E0101 -- mirrors the same
                // push_scope/define_var/pop_scope pattern already used for
                // Decl::Struct, Decl::Enum, Decl::Function, and the impl's own
                // generics in Decl::Impl above. Previously this scope was
                // never pushed, so a generic trait's `T` resolved as an
                // unknown concrete type name.
                let scoped_trait_generics = !generics.is_empty();
                if scoped_trait_generics {
                    self.env.push_scope();
                    for gp in generics {
                        let tv = self.engine.fresh_var();
                        self.env.define_var(gp.name.clone(), tv);
                    }
                }

                let method_sigs: Vec<FunctionSig> = methods
                    .iter()
                    .filter_map(|m| {
                        if let Decl::Function {
                            name,
                            generics,
                            params,
                            ret_ty,
                            ..
                        } = m
                        {
                            self.pending_cap_var_ids.clear();
                            let param_types: Vec<(String, Type)> = params
                                .iter()
                                .map(|p| {
                                    let ty =
                                        p.ty.as_ref()
                                            .map(|t| self.resolve_type_expr(t))
                                            .unwrap_or_else(|| self.engine.fresh_var());
                                    (p.name.clone(), ty)
                                })
                                .collect();
                            let ret = ret_ty
                                .as_ref()
                                .map(|t| self.resolve_type_expr(t))
                                .unwrap_or(Type::Void);
                            let trait_method_generic_cap_var_ids =
                                std::mem::take(&mut self.pending_cap_var_ids);
                            Some(FunctionSig {
                                name: name.clone(),
                                generic_params: generics.iter().map(|g| g.name.clone()).collect(),
                                generic_var_ids: vec![],
                                generic_cap_var_ids: trait_method_generic_cap_var_ids,
                                // A trait method DECLARATION (no body here --
                                // bodies live in each `impl`) has no
                                // meaningful own-row to bind; fresh + unbound.
                                own_cap_var: self.engine.fresh_cap_var(),
                                params: param_types,
                                ret,
                            })
                        } else {
                            None
                        }
                    })
                    .collect();

                if scoped_trait_generics {
                    self.env.pop_scope();
                }

                self.env.define_trait(crate::env::TraitDef {
                    name: name.clone(),
                    generic_params: generics.iter().map(|g| g.name.clone()).collect(),
                    methods: method_sigs,
                });

                self.current_self_type = prev_self;
            }
            Decl::TypeAlias {
                name,
                generics,
                ty,
                span,
                ..
            } => {
                if !generics.is_empty() {
                    // A GENERIC type alias (`type Pair<T> = Result<T, str>`)
                    // parses, but is not yet fully lowered: expanding it per use
                    // works for a concrete instantiation but leaks an unsized
                    // `%T` into the LLVM IR when the alias is used inside a
                    // generic function (`fn f<T>() -> Pair<T>`), an AOT build
                    // failure. Reject it up front with a clear, actionable
                    // message instead of the old cascade (the alias's own `T`
                    // was reported as an unknown type at the definition, then
                    // every use of the alias cascaded). Register the name as an
                    // error type so uses do not additionally report "unknown
                    // type". (Non-generic aliases are fully supported.)
                    self.error_with_code(
                        format!(
                            "generic type alias `{name}` is not yet supported -- use the \
                             underlying generic type directly (e.g. `Result<T, str>` in \
                             place of `{name}<T>`)"
                        ),
                        *span,
                        kryos_errors::codes::E0110,
                    );
                    self.env.define_var(name.clone(), Type::Error);
                } else if type_expr_names_pointer(ty) {
                    // G4 round 2: the ffi gate on `as *T` reads the type as
                    // WRITTEN, so `type P = *i64` then `r as P` reached an
                    // arbitrary read/write with no capability. No alias may
                    // name a raw pointer; write `*T` where it is used.
                    self.error_with_code(
                        format!(
                            "type alias `{name}` names a raw pointer type; write the pointer type where it is used (a raw pointer cast needs `@capabilities(ffi)`)"
                        ),
                        *span,
                        kryos_errors::codes::E0505,
                    );
                    self.env.define_var(name.clone(), Type::Error);
                } else {
                    let resolved = self.resolve_type_expr(ty);
                    self.type_alias_types.insert(name.clone(), resolved.clone());
                    // Register as a variable in the type namespace for lookup.
                    self.env.define_var(name.clone(), resolved);
                }
            }
            Decl::Const {
                name,
                ty,
                value,
                mutable,
                span,
                ..
            } => {
                if *mutable {
                    self.sh_mut_globals.insert(name.clone());
                }
                // (Self-referential and mutual/function-indirected const
                // cycles are detected up front by the interprocedural cycle
                // pass in check_module; no per-const check needed here.)
                let resolved_ty = if let Some(t) = ty {
                    let decl_ty = self.resolve_type_expr(t);
                    self.engine.mark_slot_rows(&decl_ty, true);
                    // Check the value against the annotation (mirrors the
                    // local Stmt::Let path). Previously skipped entirely, so
                    // `let X: str = 42` passed the checker and produced a
                    // garbage value at runtime. Forward-ref guard: a value
                    // calling a function declared LATER in the file infers
                    // Error (with a spurious E0102) because registration is
                    // sequential - suppress those diagnostics and skip the
                    // unify, preserving the previously-accepted pattern (the
                    // unannotated branch has the same limitation).
                    let diags_before = self.diagnostics.len();
                    let inferred_ty = self.infer_expr_in(value, &decl_ty);
                    let forward_ref = matches!(self.engine.resolve(&inferred_ty), Type::Error)
                        && self.diagnostics.len() > diags_before;
                    if matches!(self.engine.resolve(&inferred_ty), Type::Error) {
                        self.diagnostics.truncate(diags_before);
                    } else if let Err(diag) = self.engine.unify(&decl_ty, &inferred_ty, *span) {
                        self.diagnostics.push(diag);
                    }
                    // LEDGER item 6: a module-level `let X: any = <str>` is a
                    // store like any other (a global cannot refine: it is
                    // lowered once, erased).
                    let any_annot = matches!(self.engine.resolve(&decl_ty), Type::Error);
                    let kind = if any_annot { AnyStore::LetAny } else { AnyStore::LetAnn };
                    if forward_ref {
                        self.deferred_global_any.push((decl_ty.clone(), (**value).clone(), *span, kind));
                    } else {
                        self.note_any_store(&decl_ty, &inferred_ty, *span, kind);
                    }
                    self.check_int_literal_range(&decl_ty, value, *span);
                    decl_ty
                } else {
                    let t = self.infer_expr(value);
                    // Follow-up 15: the MIR takes the checker's type for a module-level `let`, as for a local one.
                    if let Some((prev, _)) = self.resolved_result_lets.insert(*span, (t.clone(), false)) {
                        self.let_collisions.push((*span, prev));
                    }
                    t
                };
                // G4 round 23: a module-level value is lowered once, with no
                // boxing: `let G: dyn Sh = B { .. }` (or a later `G = ..`) left
                // a raw struct typed `dyn` (segfault on the first call).
                if type_has_dyn(&self.engine.resolve(&resolved_ty)) {
                    self.error_with_code(
                        format!("module-level `{name}` cannot hold a `dyn` value; make it a function returning `dyn`, or a local"),
                        *span,
                        kryos_errors::codes::E0110,
                    );
                }
                self.global_konsts.remove(name);
                self.global_narrow_konsts.remove(name);
                if !*mutable {
                    let nt = self.engine.resolve(&resolved_ty);
                    if let (true, Some(RVal::Int(iv)), Some(tr)) =
                        (range::is_narrow(&nt), self.ranges.get(&value.span()), range::int_range(&nt))
                    {
                        if let Some(v) = iv.konst().filter(|v| range::fits(tr, (*v, *v))) {
                            self.global_narrow_konsts.insert(name.clone(), (v, nt));
                        }
                    }
                    if let Some(kv) = self.global_konst_value(&resolved_ty, value.span()) {
                        self.global_konsts.insert(name.clone(), kv);
                    }
                }
                if *mutable {
                    self.env.define_var_mut(name.clone(), resolved_ty);
                } else {
                    self.env.define_var(name.clone(), resolved_ty);
                }
            }
            Decl::Actor {
                name,
                state_fields,
                handlers,
                span,
                ..
            } => {
                self.actor_names.insert(name.clone());
                // Duplicate state field names -- an actor's state uses the same
                // positional field storage as a struct, so a repeated name made
                // `self.v` resolve to an implementation-defined occurrence
                // (mirror of the Pass-45 struct-field fix).
                {
                    let mut seen = std::collections::HashSet::new();
                    for f in state_fields {
                        if !seen.insert(f.name.as_str()) {
                            self.error(
                                format!(
                                    "duplicate state field `{}` in actor `{name}` -- each field name may appear only once",
                                    f.name
                                ),
                                *span,
                            );
                        }
                    }
                }
                // Duplicate handler names -- two same-named handlers mangle to
                // the same symbol `Actor__handler` and previously died at
                // codegen with a raw internal Cranelift ABI dump instead of a
                // clean diagnostic (mirror of dup_method_same_impl).
                {
                    let mut seen = std::collections::HashSet::new();
                    for h in handlers {
                        if !seen.insert(h.name.as_str()) {
                            self.error(
                                format!(
                                    "duplicate handler `{}` in actor `{name}` -- an actor cannot define the same handler name twice",
                                    h.name
                                ),
                                *span,
                            );
                        }
                    }
                }
                // Register the actor as a struct-like type with its state fields
                // (so `self.field` in handlers type-checks).
                let field_types: Vec<(String, Type)> = state_fields
                    .iter()
                    .map(|f| (f.name.clone(), self.resolve_type_expr(&f.ty)))
                    .collect();
                self.env.define_struct(StructDef {
                    name: name.clone(),
                    generic_params: vec![],
                    generic_var_ids: vec![],
                    fields: field_types,
                });
                let actor_ty = Type::Struct {
                    name: name.clone(),
                    generics: vec![],
                };
                // `Counter()` -- zero-arg constructor spawning the actor.
                // Constructing (not yet invoking any handler) requires no
                // authority of its own -- bind its own_cap_var to empty
                // immediately rather than leaving it open.
                let ctor_cap_var = self.engine.fresh_cap_var();
                self.engine.bind_cap_var(ctor_cap_var, crate::ty::CapRow::empty());
                self.env.define_function(FunctionSig {
                    name: name.clone(),
                    generic_params: vec![],
                    generic_var_ids: vec![],
                    generic_cap_var_ids: vec![],
                    own_cap_var: ctor_cap_var,
                    params: vec![],
                    ret: actor_ty.clone(),
                });
                // Handlers become methods `c.handler(msg_args)`; sends are
                // fire-and-forget so the observable return is unit.
                let method_sigs: Vec<FunctionSig> = handlers
                    .iter()
                    .map(|h| {
                        // Resolving a fn-typed param mints a fresh capability-row
                        // var into `pending_cap_var_ids`. Clear first so this
                        // handler's signature drains ONLY its own.
                        self.pending_cap_var_ids.clear();
                        let params: Vec<(String, Type)> = h
                            .params
                            .iter()
                            .map(|p| {
                                if p.name == "self" {
                                    (p.name.clone(), actor_ty.clone())
                                } else {
                                    let ty = p
                                        .ty
                                        .as_ref()
                                        .map(|t| self.resolve_type_expr(t))
                                        .unwrap_or_else(|| self.engine.fresh_var());
                                    (p.name.clone(), ty)
                                }
                            })
                            .collect();
                        // Call-site return type is ALWAYS Void: actor dispatch is
                        // genuinely asynchronous (each actor runs on its own OS
                        // thread; `kryos_actor_send` just enqueues a message into
                        // a mailbox -- there is no reply channel in the runtime),
                        // so a handler's return value can never reach the call
                        // site. A declared non-void return (`-> i64`, `-> f64`,
                        // ...) is recorded in `actor_nonvoid_handlers` so a call
                        // to it is rejected with a loud, precise error instead of
                        // silently threading back 0 (or crashing for f64).
                        if let Some(t) = h.ret_ty.as_ref() {
                            let declared = self.resolve_type_expr(t);
                            if declared != Type::Void {
                                self.actor_nonvoid_handlers
                                    .insert((name.clone(), h.name.clone()), declared);
                            }
                        }
                        FunctionSig {
                            name: h.name.clone(),
                            generic_params: vec![],
                            generic_var_ids: vec![],
                            // A handler's fn-typed PARAMETER row vars belong to
                            // this signature and must be freshened per call site,
                            // exactly as `register_decl` does for a plain function
                            // (line ~1243). Hardcoding this to `vec![]` meant a
                            // handler that is row-polymorphic in a closure param
                            // never had that var freshened, so the concrete
                            // argument bound a different var and the row charged
                            // at the call site stayed permanently open -- a
                            // closure passed actor-to-actor cost zero
                            // (LEDGER item 33).
                            generic_cap_var_ids: std::mem::take(
                                &mut self.pending_cap_var_ids,
                            ),
                            // Bound for real once the handler BODY is walked
                            // -- see the `Decl::Actor` arm of `check_decl`,
                            // which looks this same var back up via
                            // `lookup_method` and binds it there.
                            own_cap_var: self.engine.fresh_cap_var(),
                            params,
                            ret: Type::Void,
                        }
                    })
                    .collect();
                self.env.define_impl(name.clone(), None, method_sigs);
            }
            Decl::Import { .. } => {}
            Decl::Extern { items, .. } => {
                // Register extern function declarations so they're callable.
                // Validate the shape FIRST (E0508) -- declaring an unsupported
                // extern is rejected at check time rather than left to fail
                // later at link time or crash at runtime; see
                // `check_extern_item_shape`.
                for item in items {
                    self.check_extern_item_shape(item);
                    self.register_decl(item);
                }
            }
        }
    }

    /// `kryos_*` runtime symbols this compiler is verified to marshal
    /// correctly when hand-declared with a `str`-typed parameter or return.
    /// Every OTHER `kryos_*` name must stick to raw i64/i32/f64/ptr types --
    /// the real native ABI for a symbol lives in kryos-rt/kryos-stdlib-native
    /// and is not otherwise visible from this crate, so this is kept as an
    /// explicit, small, reviewable allowlist rather than inferred. Sourced
    /// from a repo-wide grep of every `kryos_*` extern signature that
    /// actually uses `str` (`compiler/stdlib/{ffi,strext,string}.kry` +
    /// the `examples/*.kry` files that redeclare the same `kryos_ffi_*`
    /// helpers locally) -- see LEDGER.md's FFI wave for how this was built.
    const EXTERN_STR_SAFE_KRYOS_NAMES: &[&str] = &[
        "kryos_builtin_to_upper",
        "kryos_builtin_to_lower",
        "kryos_ffi_dlopen",
        "kryos_ffi_dlsym",
        "kryos_ffi_cstr",
        "kryos_ffi_strlen",
        "kryos_ffi_string_from_ptr",
    ];

    /// A type an `extern` signature may use to describe a raw C-ABI-
    /// compatible value: plain scalars, the opaque `ptr` type, and `*T` raw
    /// pointers. Every other Kryos type (`str`, array, map, struct/enum,
    /// tuple, `fn`, `dyn Trait`, `Optional`/`Shared`/`Weak`) is heap/handle-
    /// managed and is NOT the bit pattern a real C ABI (or this compiler's
    /// own raw-pointer runtime symbols) expects.
    fn is_ffi_scalar_type(ty: &TypeExpr) -> bool {
        match ty {
            TypeExpr::Simple { name, .. } => matches!(
                name.as_str(),
                "i8" | "i16"
                    | "i32"
                    | "i64"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "f32"
                    | "f64"
                    | "bool"
                    | "ptr"
                    | "never"
                    | "void"
            ),
            TypeExpr::Pointer { .. } => true,
            _ => false,
        }
    }

    /// Reject an `extern` function declaration whose signature this compiler
    /// cannot safely emit a call for (E0508 -- `kryos explain E0508` has the
    /// full rationale). Two shapes are rejected:
    ///
    /// 1. A non-`kryos_*` name: arbitrary C-library FFI is not implemented
    ///    (the extern's param/symbol info is not threaded to codegen), so
    ///    such a declaration either fails to link, fails with a confusing
    ///    type mismatch, or "succeeds" only via an unrelated builtin-name
    ///    collision -- verified live: `extern "C" { fn getpid() -> i32 }`
    ///    fails AOT codegen with "use of undefined value '@getpid'";
    ///    `extern "C" { fn abs(x: i32) -> i32 }` fails AOT with a type
    ///    mismatch and only "works" on `kryos run` because `abs` collides
    ///    with the ambient builtin; `extern "C" { fn puts(s: str) -> i32 }`
    ///    builds and runs but silently prints nothing at all.
    /// 2. A `kryos_*`-prefixed name with a str/array/map/struct/tuple/enum/fn
    ///    -typed parameter or return, outside `EXTERN_STR_SAFE_KRYOS_NAMES`:
    ///    the real native symbols behind these names expect raw pointer/
    ///    length pairs (e.g. `kryos_env_get(key_ptr: i64, key_len: i64,
    ///    val_buf: i64, val_buf_len: i64) -> i64`, per `std::os`), not a
    ///    Kryos `str` handle -- hand-declaring `kryos_env_get(key: str) ->
    ///    str` compiles clean and SEGFAULTS both backends at runtime
    ///    (verified live).
    ///
    /// This fires on the DECLARATION itself, not the call site: the defect
    /// is in the signature's shape, independent of whether or how it's ever
    /// called (mirrors the capability model's "declaring is free, but here
    /// the shape itself -- not authority -- is the problem").
    fn check_extern_item_shape(&mut self, item: &Decl) {
        let Decl::Function {
            name,
            params,
            ret_ty,
            span,
            ..
        } = item
        else {
            return;
        };

        if !name.starts_with("kryos_") {
            self.error_with_code(
                format!(
                    "extern function `{name}` is not a `kryos_*` runtime symbol -- arbitrary C-library FFI is not implemented by this compiler (declaring it is accepted, but calling it will not reliably link, marshal, or execute correctly; see docs/13-ffi.md, `kryos explain E0508`)"
                ),
                *span,
                kryos_errors::codes::E0508,
            );
            return;
        }

        if Self::EXTERN_STR_SAFE_KRYOS_NAMES.contains(&name.as_str()) {
            return;
        }

        let has_unsafe_param = params
            .iter()
            .any(|p| p.ty.as_ref().is_some_and(|t| !Self::is_ffi_scalar_type(t)));
        let has_unsafe_ret = ret_ty
            .as_ref()
            .is_some_and(|t| !Self::is_ffi_scalar_type(t));

        if has_unsafe_param || has_unsafe_ret {
            self.error_with_code(
                format!(
                    "extern function `{name}` hand-declares a runtime symbol with a str/array/map/struct-typed parameter or return -- this bypasses the runtime's internal marshalling and segfaults at runtime (call the safe builtin/stdlib wrapper instead; see `kryos explain E0508`)"
                ),
                *span,
                kryos_errors::codes::E0508,
            );
        }
    }

    /// A generic body must hold for EVERY instantiation, so after it is checked
    /// each type parameter must still be an unbound variable of its own: a body
    /// that bound `T` to `u8` (`return b`, `[x, b]`) or merged `T` with `U`
    /// (`fn f<T, U>(x: T) -> U { x }`) would be monomorphized with a value of
    /// the wrong type in a `T`-typed slot. E0100 at the declaration.
    fn is_rigid_generic(&self, t: &Type) -> bool {
        match self.engine.resolve(t) {
            Type::Var(root) => {
                self.rigid_generic_ids
                    .iter()
                    .any(|id| self.engine.resolve(&Type::Var(*id)) == Type::Var(root))
                    // G4 round 13: a `self.v` read in an `impl<T>` method carries the
                    // target definition's var, the same type parameter.
                    || self
                        .req_alias_groups
                        .iter()
                        .flatten()
                        .any(|id| self.engine.resolve(&Type::Var(*id)) == Type::Var(root))
            }
            _ => false,
        }
    }

    /// The type parameters an impl of a generic struct / enum is checked with when
    /// it declares fewer than the target has: a bare `impl Bx` for `struct Bx<T>`, or
    /// `impl<A> P<A>` for `struct P<A, B>` (G4 round 16), gets one more per missing
    /// parameter, so what its body does with each holds for every receiver. Counted
    /// by parameter NAMES, which the pre-pass records before any impl is registered
    /// (an impl written above its struct saw no ids, and ran on any instantiation).
    fn implicit_impl_generics(
        &self,
        target: &str,
        impl_generics: &[kryos_ast::GenericParam],
        span: Span,
    ) -> Option<Vec<kryos_ast::GenericParam>> {
        let n = self
            .env
            .lookup_struct(target)
            .map(|d| d.generic_params.len())
            .or_else(|| self.env.lookup_enum(target).map(|d| d.generic_params.len()))?;
        if impl_generics.len() >= n {
            return None;
        }
        let mut out = impl_generics.to_vec();
        for i in impl_generics.len()..n {
            out.push(kryos_ast::GenericParam {
                name: format!("__impl_T{i}"),
                bounds: Vec::new(),
                span,
            });
        }
        Some(out)
    }

    /// Record that the generic body being checked uses its type parameter `t`
    /// in a way only some instantiations support (G3-N5/N6).
    fn note_generic_req(&mut self, t: &Type, kind: GenReqKind, op_span: Span) {
        let Type::Var(root) = self.engine.resolve(t) else { return };
        let fn_name = self.current_function_name.clone().unwrap_or_default();
        let mut ids: Vec<u32> = self
            .rigid_generic_ids
            .iter()
            .copied()
            .filter(|id| self.engine.resolve(&Type::Var(*id)) == Type::Var(root))
            .collect();
        for group in &self.req_alias_groups {
            if group.iter().any(|g| self.engine.resolve(&Type::Var(*g)) == Type::Var(root)) {
                for g in group {
                    if !ids.contains(g) {
                        ids.push(*g);
                    }
                }
            }
        }
        if ids.is_empty() {
            if self.rigid_generic_ids.is_empty() || self.flushing_reqs {
                self.late_reqs.push((Type::Var(root), kind, op_span));
            } else {
                self.deferred_generic_reqs.push((Type::Var(root), kind, op_span));
            }
            return;
        }
        let req = GenReq { kind, op_span, fn_name };
        if !ids.is_empty() && self.current_any_scope.is_some() {
            // The dispatch walk maps an impl's parameter by its definition var (the
            // last of its group), a free function's by its signature var.
            let named = self
                .req_alias_groups
                .iter()
                .find(|g| g.iter().any(|x| self.engine.resolve(&Type::Var(*x)) == Type::Var(root)))
                .and_then(|g| g.last().copied())
                .unwrap_or(root);
            self.req_events.push((Type::Var(named), req.clone(), self.current_any_scope));
        }
        for id in ids {
            let v = self.generic_reqs.entry(id).or_default();
            if !v.contains(&req) {
                v.push(req.clone());
            }
        }
    }

    /// G4 round 27: re-note the requirements deferred while the body was
    /// checked, now that its closures' parameters are joined to `T`. One that
    /// still names no generic parameter is dropped (it never reaches `T`).
    fn flush_deferred_generic_reqs(&mut self) {
        let items = std::mem::take(&mut self.deferred_generic_reqs);
        let prev = std::mem::replace(&mut self.flushing_reqs, true);
        for (t, kind, sp) in items {
            self.note_generic_req(&t, kind, sp);
        }
        self.flushing_reqs = prev;
        self.deferred_generic_reqs.clear();
    }

    /// Every requirement recorded on a variable that resolves to the same root
    /// as `id`. A requirement is keyed by the variable it was noted on, which
    /// may be a body variable unified with the signature's only later
    /// (`return n as T` notes `T`'s body variable before the `return` joins
    /// it to the signature's result), so a lookup by raw id would miss it.
    fn reqs_for_var(&self, id: u32) -> Option<Vec<GenReq>> {
        let root = self.engine.resolve(&Type::Var(id));
        let mut out: Vec<GenReq> = Vec::new();
        let mut keys: Vec<u32> = self.generic_reqs.keys().copied().collect();
        keys.sort_unstable();
        // `id` first, so its own requirements keep their recorded order.
        keys.retain(|k| *k != id);
        keys.insert(0, id);
        for k in keys {
            let Some(reqs) = self.generic_reqs.get(&k) else { continue };
            if k == id || self.engine.resolve(&Type::Var(k)) == root {
                for r in reqs {
                    if !out.contains(r) {
                        out.push(r.clone());
                    }
                }
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }

    /// `instantiate_sig`, recording the instantiation for the post-pass check
    /// of the generic body's requirements (G3-N5/N6).
    fn inst_sig_at(
        &mut self,
        sig: &crate::env::FunctionSig,
        span: Span,
    ) -> (Vec<Type>, Type, std::collections::HashMap<u32, u32>, std::collections::HashMap<crate::ty::CapVarId, crate::ty::CapVarId>) {
        let out = self.engine.instantiate_sig(sig);
        if !out.2.is_empty() {
            let mut groups: Vec<Vec<u32>> =
                self.rigid_generic_ids.iter().map(|id| vec![*id]).collect();
            groups.extend(self.req_alias_groups.iter().cloned());
            self.generic_insts.push((out.2.clone(), span, groups));
        }
        out
    }

    /// G4 round 14: a requirement of a body reached only through a dispatch (a
    /// method called on a bounded `S`, through a `dyn` value, or from a trait's
    /// default method) has no instantiation `check_generic_instantiations` sees:
    /// `go<S: L>(b)` with `b: Box<i64>` ran `impl<T> L for Box<T>`'s `len(self.v)`
    /// on an integer. Follow the item-6 records to it: a concrete type is judged at
    /// the call that started the chain; a type parameter of the generic body that
    /// made the call becomes that body's requirement, judged at ITS callers.
    fn derive_dispatch_reqs(&mut self) {
        // A call of an inherited default method on a generic struct / enum value
        // dispatches into the receiver's own methods from the default's body.
        for (cap, method, recv, scope, span) in std::mem::take(&mut self.recv_method_calls) {
            if self.default_self_calls.contains_key(&cap) {
                self.any_dispatches.push(AnyDispatch { method, recv, scope, span });
            }
        }
        if self.req_events.is_empty() || self.any_dispatches.is_empty() {
            return;
        }
        let mut found: Vec<(usize, Type, Span, Option<usize>)> = Vec::new();
        {
            let mut judge = AnyJudge::new(
                &self.engine,
                &self.env,
                &self.any_scopes,
                &self.any_sites,
                &self.any_events,
                &self.any_dispatches,
            );
            judge.default_calls = self.default_self_calls.clone();
            let mut reqs_by_scope: std::collections::HashMap<usize, Vec<usize>> =
                std::collections::HashMap::new();
            for (i, (_, _, sc)) in self.req_events.iter().enumerate() {
                if let Some(sc) = sc {
                    reqs_by_scope.entry(*sc).or_default().push(i);
                }
            }
            for site in &self.any_sites {
                let Some(&k) = judge.scope_by_key.get(&site.callee) else {
                    continue;
                };
                let map: std::collections::HashMap<u32, Type> = site
                    .map
                    .iter()
                    .map(|(old, img)| (*old, judge.canon(img, site.scope)))
                    .collect();
                let mut seen = std::collections::HashSet::new();
                let mut hits = Vec::new();
                judge.req_walk(k, &map, site.span, false, 0, &reqs_by_scope, &self.req_events, &mut seen, &mut hits);
                found.extend(hits.into_iter().map(|(ri, t)| (ri, t, site.span, site.scope)));
            }
            for d in &self.any_dispatches {
                if d.scope.is_some() {
                    continue;
                }
                let recv = judge.canon(&d.recv, None);
                for (m, map_m) in judge.method_targets(&recv, &d.method) {
                    let mut seen = std::collections::HashSet::new();
                    let mut hits = Vec::new();
                    judge.req_walk(m, &map_m, d.span, true, 0, &reqs_by_scope, &self.req_events, &mut seen, &mut hits);
                    found.extend(hits.into_iter().map(|(ri, t)| (ri, t, d.span, None)));
                }
            }
            for f in found.iter_mut() {
                // A template var of the body that made the call: keep it for that body.
                if let (Type::Var(v), Some(o)) = (&f.1, f.3) {
                    if !judge.tvs[o].contains(v) {
                        f.1 = Type::I64; // an unbound parameter is lowered as i64
                    }
                } else if let Type::Var(_) = f.1 {
                    f.1 = Type::I64;
                }
            }
        }
        let mut reported: std::collections::HashSet<(Span, Span)> = std::collections::HashSet::new();
        for (ri, t, at, _) in found {
            if ri == usize::MAX {
                if reported.insert((at, at)) {
                    self.diagnostics.push(
                        Diagnostic::error(format!(
                            "cannot tell whether the generic bodies this call reaches accept their type arguments -- the chain of instantiations behind it is more than {ANY_DEPTH_LIMIT} deep; a chain that cannot be judged is rejected. Flatten the chain."
                        ))
                        .with_label(at, "instantiation chain too deep to judge")
                        .with_code(kryos_errors::codes::E0110),
                    );
                }
                continue;
            }
            let req = self.req_events[ri].1.clone();
            if let Type::Var(v) = t {
                let mut ids = vec![v];
                for g in &self.all_alias_groups {
                    if g.contains(&v) {
                        ids.extend(g.iter().copied());
                    }
                }
                for id in ids {
                    let e = self.generic_reqs.entry(id).or_default();
                    if !e.contains(&req) {
                        e.push(req.clone());
                    }
                }
                continue;
            }
            if t.is_error() {
                continue;
            }
            let (ok, code, need) = gen_req_verdict(&req.kind, t.clone());
            // TextKey also sees a `dyn` inside a struct / enum field.
            let ok = ok && !(matches!(req.kind, GenReqKind::TextKey) && self.holds_dyn(&t, 0));
            if ok || !reported.insert((at, req.op_span)) {
                continue;
            }
            self.diagnostics.push(
                Diagnostic::error(format!(
                    "type mismatch: this call instantiates a type parameter of `{}` with `{t}`, but {need}",
                    req.fn_name
                ))
                .with_label(at, format!("type parameter is `{t}` here"))
                .with_label(req.op_span, "the generic body's operation")
                .with_code(code),
            );
        }
    }

    /// G3-N5/N6: every instantiation of a generic function must give each type
    /// parameter a type its body's operations support. A generic call inside
    /// another generic body passes the requirement on to that body's own
    /// parameter, so this runs to a fixpoint before judging concrete types.
    fn check_generic_instantiations(&mut self) {
        let insts = std::mem::take(&mut self.generic_insts);
        loop {
            let mut changed = false;
            for (var_map, _, caller_rigid) in &insts {
                for (old, new) in var_map {
                    let Some(reqs) = self.reqs_for_var(*old) else { continue };
                    let Type::Var(root) = self.engine.resolve(&Type::Var(*new)) else { continue };
                    let targets: Vec<u32> = caller_rigid
                        .iter()
                        .filter(|g| {
                            g.iter().any(|id| self.engine.resolve(&Type::Var(*id)) == Type::Var(root))
                        })
                        .flatten()
                        .copied()
                        .collect();
                    for id in targets {
                        let v = self.generic_reqs.entry(id).or_default();
                        for r in &reqs {
                            if !v.contains(r) {
                                v.push(r.clone());
                                changed = true;
                            }
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
        let mut reported: std::collections::HashSet<(Span, Span)> = std::collections::HashSet::new();
        for (var_map, call_span, caller_rigid) in &insts {
            for (old, new) in var_map {
                let Some(reqs) = self.reqs_for_var(*old) else { continue };
                let mut t = self.engine.resolve(&Type::Var(*new));
                if let Type::Var(root) = t {
                    if caller_rigid
                        .iter()
                        .flatten()
                        .any(|id| self.engine.resolve(&Type::Var(*id)) == Type::Var(root))
                    {
                        continue; // passed on to the caller's own parameter above
                    }
                    t = Type::I64; // an unbound parameter is lowered as i64
                }
                if t.is_error() {
                    continue;
                }
                for r in reqs {
                    let (ok, code, need) = gen_req_verdict(&r.kind, t.clone());
                    let ok = ok && !(matches!(r.kind, GenReqKind::TextKey) && self.holds_dyn(&t, 0));
                    if ok || !reported.insert((*call_span, r.op_span)) {
                        continue;
                    }
                    self.diagnostics.push(
                        Diagnostic::error(format!(
                            "type mismatch: this call instantiates a type parameter of `{}` with `{t}`, but {need}",
                            r.fn_name
                        ))
                        .with_label(*call_span, format!("type parameter is `{t}` here"))
                        .with_label(r.op_span, "the generic body's operation")
                        .with_code(code),
                    );
                }
            }
        }
    }

    /// G4-N1: an index into a container whose type was unknown when it was
    /// checked is judged now, by the same rules as the concrete arms: an array
    /// or string takes an integer index, a map its key type, and the result is
    /// the element / value type. `|xs| xs[0]` called with a `map<str, i64>` was
    /// accepted and looked up key 0 in a str-keyed map (segfault).
    fn check_deferred_indexes(&mut self) {
        let pending = std::mem::take(&mut self.deferred_indexes);
        let mut seen: std::collections::HashSet<Span> = std::collections::HashSet::new();
        for (obj, idx, res, span) in pending {
            if !seen.insert(span) {
                continue;
            }
            let o = self.engine.resolve(&obj);
            let r = match &o {
                Type::Array { element, .. } => {
                    let it = self.engine.resolve(&idx);
                    if !it.is_integer() && !matches!(it, Type::Var(_) | Type::Error) {
                        self.error_with_code(format!("type mismatch: an array is indexed by an integer, found `{it}`"), span, kryos_errors::codes::E0100);
                        continue;
                    }
                    if matches!(it, Type::Var(_)) {
                        let _ = self.engine.unify(&Type::I64, &idx, span);
                    }
                    self.engine.unify(element, &res, span)
                }
                Type::Map { key, value } => self.engine.unify(key, &idx, span).and_then(|_| self.engine.unify(value, &res, span)),
                Type::Var(_) if self.is_rigid_var(&o) => {
                    self.rigid_container_diag(&o, span, "index");
                    Ok(())
                }
                Type::Var(_) | Type::Error => Ok(()),
                Type::Str => {
                    let it = self.engine.resolve(&idx);
                    if !it.is_integer() && !matches!(it, Type::Var(_) | Type::Error) {
                        self.error_with_code(format!("type mismatch: a string is indexed by an integer, found `{it}`"), span, kryos_errors::codes::E0100);
                    }
                    Ok(())
                }
                other => {
                    self.error_with_code(format!("type `{other}` cannot be indexed"), span, kryos_errors::codes::E0100);
                    Ok(())
                }
            };
            if let Err(diag) = r {
                self.diagnostics.push(diag);
            }
        }
    }

    /// G4-N1: record the resolved types of un-annotated lambda parameters so
    /// MIR can type the closure's params instead of defaulting them to i64.
    /// G4 round 31: a call in a threaded `parallel for` body that hands an outer variable to a
    /// parameter the callee writes (directly or through further calls), or calls an outer
    /// closure that writes what it captured, wrote the worker's copy: the write was lost (E0110).
    fn check_parallel_indirect_writes(&mut self) {
        let mut written = std::mem::take(&mut self.pw_facts);
        let edges = std::mem::take(&mut self.pw_edges);
        loop {
            let before = written.len();
            for (from, to) in &edges {
                if written.contains(to) && !written.contains(from) {
                    written.insert(from.clone());
                }
            }
            if written.len() == before {
                break;
            }
        }
        let mut closures = std::mem::take(&mut self.pw_closures);
        for (c, to) in std::mem::take(&mut self.pw_closure_edges) {
            if written.contains(&to) {
                closures.insert(c);
            }
        }
        let calls = std::mem::take(&mut self.pw_closure_calls);
        loop {
            let before = closures.len();
            for (c, callee) in &calls {
                if closures.contains(callee) && !closures.contains(c) {
                    closures.insert(c.clone());
                }
            }
            if closures.len() == before {
                break;
            }
        }
        for (callee, pname, span, var) in std::mem::take(&mut self.pw_checks) {
            if written.contains(&(callee.clone(), pname)) {
                self.error_with_code(
                    format!("`{callee}` writes the `{var}` passed to it, but `{var}` is declared outside this `parallel for`, whose body runs on worker threads over copies of the variables it uses, so the write would be lost; collect the results through a channel, an atomic or an actor, or use a plain `for`"),
                    span,
                    kryos_errors::codes::E0110,
                );
            }
        }
        self.check_shared_closures(&written);
        for (key, span) in std::mem::take(&mut self.pw_closure_checks) {
            if closures.contains(&key) {
                let name = key.split('|').nth(2).unwrap_or("").to_string();
                self.error_with_code(
                    format!("the closure `{name}` writes a variable it captured, but it is called inside a `parallel for`, whose body runs on worker threads over copies of the variables it uses, so the write would be lost; collect the results through a channel, an atomic or an actor, or use a plain `for`"),
                    span,
                    kryos_errors::codes::E0110,
                );
            }
        }
    }

    /// G4 round 34: a closure referenced inside a thread body (`spawn`, threaded `parallel for`)
    /// runs on that thread against the variables it captured by reference, which the creating
    /// function still holds: a map written by key on both sides segfaulted, and two closures over
    /// one map lost updates (each takes only its own lock). Rejected when the closure writes such
    /// a capture in place and the variable is used again after the thread starts (or by another
    /// closure), or the closure reads it and it is written there.
    fn check_shared_closures(&mut self, written: &std::collections::HashSet<(String, String)>) {
        let mut marks = std::mem::take(&mut self.sh_marks);
        self.sh_flow_log = self.sh_argflows.clone();
        for (k, to) in std::mem::take(&mut self.sh_argflows) {
            if written.contains(&to) {
                let e = marks.entry(k).or_insert(0);
                if *e == 0 {
                    *e = 1;
                }
            }
        }
        let refs = std::mem::take(&mut self.sh_refs);
        let lams = std::mem::take(&mut self.sh_lams);
        let threads = std::mem::take(&mut self.sh_threads);
        let binds = std::mem::take(&mut self.sh_binds);
        let loops = std::mem::take(&mut self.sh_loops);
        let lets = std::mem::take(&mut self.sh_lets);
        let callees = std::mem::take(&mut self.sh_callees);
        let inside = |s: &Span, o: &Span| s.file_id == o.file_id && s.start >= o.start && s.end <= o.end;
        let mark = |s: &Span| marks.get(&(s.file_id, s.start)).copied().unwrap_or(0);
        let is_callee = |s: &Span| callees.contains(&(s.file_id, s.start));
        // A closure can reach a thread through a parameter: `reach` holds the (function,
        // variable) pairs whose value ends up in a thread body - referenced there, stored into
        // or captured by one that is, or passed to a parameter that is (a fixpoint).
        let mut reach: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
        reach.extend(std::mem::take(&mut self.sh_actor_params));
        for (tf, tsp, touter) in &threads {
            for (rf, rv, rd, rsp) in &refs {
                if rf == tf && *rd < *touter && inside(rsp, tsp) {
                    reach.insert((rf.clone(), rv.clone()));
                }
            }
        }
        let mut flows: Vec<((String, String, usize, Span), (String, String))> = Vec::new();
        for (k, to) in &self.sh_flow_log {
            if let Some(r) = refs.iter().find(|(_, _, _, sp)| (sp.file_id, sp.start) == *k) {
                flows.push((r.clone(), to.clone()));
            }
        }
        loop {
            let before = reach.len();
            for (lf, lv, _, vsp) in &lets {
                if reach.contains(&(lf.clone(), lv.clone())) {
                    for (rf, rv, _, rsp) in &refs {
                        if rf == lf && inside(rsp, vsp) && !is_callee(rsp) {
                            reach.insert((rf.clone(), rv.clone()));
                        }
                    }
                }
            }
            for (bf, bv, _, lsp) in &binds {
                if reach.contains(&(bf.clone(), bv.clone())) {
                    if let Some((_, _, ld)) = lams.iter().find(|(lf, s, _)| lf == bf && s == lsp) {
                        for (rf, rv, rd, rsp) in &refs {
                            if rf == bf && *rd < *ld && inside(rsp, lsp) {
                                reach.insert((rf.clone(), rv.clone()));
                            }
                        }
                    }
                }
            }
            for ((rf, rv, _, _), to) in &flows {
                if reach.contains(to) {
                    reach.insert((rf.clone(), rv.clone()));
                }
            }
            if reach.len() == before {
                break;
            }
        }
        // Each argument handed to such a parameter starts a thread at the call.
        let mut starts = threads.clone();
        for ((rf, _, rd, rsp), to) in &flows {
            if reach.contains(to) {
                starts.push((rf.clone(), *rsp, rd + 1));
            }
        }
        let mut reported: std::collections::HashSet<(u32, u32, String)> = std::collections::HashSet::new();
        let mut errs: Vec<(String, String, u8, Span)> = Vec::new();
        for (tf, tsp, touter) in &starts {
            // Closures that cross into this thread, directly or captured by one that does.
            let mut work: Vec<(String, usize, Span)> = Vec::new();
            for (rf, rv, rd, rsp) in &refs {
                if rf == tf && *rd < *touter && inside(rsp, tsp) {
                    work.push((rv.clone(), *rd, *rsp));
                }
            }
            let mut seen: std::collections::HashSet<(String, usize)> = std::collections::HashSet::new();
            while let Some((cv, cd, at)) = work.pop() {
                if !seen.insert((cv.clone(), cd)) {
                    continue;
                }
                // A value stored into the variable crosses with it (`h.f(1)` for `h = H { f: a }`).
                for (lf, lv, ld, vsp) in &lets {
                    if lf == tf && *lv == cv && *ld == cd {
                        for (rf, rv, rd, rsp) in &refs {
                            if rf == tf && inside(rsp, vsp) && !is_callee(rsp) {
                                work.push((rv.clone(), *rd, at));
                            }
                        }
                    }
                }
                for (bf, bv, bd, lsp) in &binds {
                    if bf != tf || *bv != cv || *bd != cd {
                        continue;
                    }
                    let Some((_, _, ldepth)) = lams.iter().find(|(lf, s, _)| lf == tf && s == lsp) else { continue };
                    let mut caps: std::collections::HashMap<(String, usize), u8> = std::collections::HashMap::new();
                    for (cf, v, d, csp) in &refs {
                        if cf == tf && *d < *ldepth && inside(csp, lsp) {
                            let e = caps.entry((v.clone(), *d)).or_insert(0);
                            *e = (*e).max(mark(csp));
                            work.push((v.clone(), *d, at));
                        }
                    }
                    for ((v, d), k) in caps {
                        if k == 2 || binds.iter().any(|(f2, n2, d2, _)| f2 == tf && *n2 == v && *d2 == d) {
                            continue;
                        }
                        for (of, ov, od, osp) in &refs {
                            if of != tf || *ov != v || *od != d || inside(osp, lsp) {
                                continue;
                            }
                            // A direct use in a thread body works on that thread's own copy.
                            if threads.iter().any(|(f2, s2, o2)| f2 == tf && d < *o2 && inside(osp, s2)) {
                                continue;
                            }
                            let in_other = lams.iter().any(|(f2, s2, ld2)| f2 == tf && d < *ld2 && inside(osp, s2));
                            let m = mark(osp);
                            if in_other && m == 2 {
                                continue;
                            }
                            let after = in_other
                                || (osp.file_id == tsp.file_id && osp.start > tsp.start)
                                || loops.iter().any(|(f2, s2)| f2 == tf && inside(tsp, s2) && inside(osp, s2));
                            if after && (k >= 1 || m >= 1) {
                                if reported.insert((tsp.file_id, tsp.start, v.clone())) {
                                    errs.push((v.clone(), cv.clone(), k, at));
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }
        // G4 round 35: the same race reached by routes a name cannot follow (a closure returned by
        // a factory, an alias of the captured map, a struct argument, an actor message). Judged by
        // type instead: a closure that holds state shared with its creator (a capture it does not
        // own - an array / map / struct, or a `let mut` - that it does not rebind) may not be used
        // in a thread body, nor be used as a value at all in a program that hands function values
        // to other threads.
        let info = std::mem::take(&mut self.sh_ref_info);
        let calls = std::mem::take(&mut self.sh_calls);
        let valcalls = std::mem::take(&mut self.sh_valcalls);
        let fnvals = std::mem::take(&mut self.sh_fnvals);
        let handlers = std::mem::take(&mut self.sh_actor_fns);
        let mut cross = std::mem::take(&mut self.sh_fn_cross);
        let mut_globals = std::mem::take(&mut self.sh_mut_globals);
        let ty_of = |i: usize| info.get(i).cloned().unwrap_or((Type::Error, false));
        let in_thread = |f: &String, d: usize, sp: &Span| threads.iter().any(|(tf, ts, to)| tf == f && d < *to && inside(sp, ts));
        for (i, (rf, _, rd, rsp)) in refs.iter().enumerate() {
            if *rd > 0 && in_thread(rf, *rd, rsp) && self.sh_fnty(&ty_of(i).0, 0) {
                cross = true;
            }
        }
        // Per closure: the shared captures (name, type-or-mutable) and every captured name.
        let mut shared_cap: Vec<Option<String>> = Vec::new();
        let mut cap_names: Vec<Vec<(String, usize)>> = Vec::new();
        for (lf, lsp, ld) in &lams {
            let mut first: Option<String> = None;
            let mut names: Vec<(String, usize)> = Vec::new();
            let mut kinds: std::collections::HashMap<(String, usize), (u8, bool)> = std::collections::HashMap::new();
            for (i, (rf, rv, rd, rsp)) in refs.iter().enumerate() {
                if rf != lf || *rd >= *ld || *rd == 0 || !inside(rsp, lsp) {
                    continue;
                }
                // Captured inside a thread body: that thread's own snapshot.
                if threads.iter().any(|(tf, ts, to)| tf == lf && inside(lsp, ts) && *rd < *to) {
                    continue;
                }
                let (ty, m) = ty_of(i);
                let e = kinds.entry((rv.clone(), *rd)).or_insert((0, false));
                e.0 = e.0.max(mark(rsp));
                e.1 |= m || self.sh_heap(&ty, 0);
                if !names.contains(&(rv.clone(), *rd)) {
                    names.push((rv.clone(), *rd));
                }
            }
            for ((v, d), (k, risky)) in &kinds {
                if *k != 2 && *risky && !binds.iter().any(|(f2, n2, d2, _)| f2 == lf && n2 == v && d2 == d) {
                    if first.as_ref().is_none_or(|x| v < x) {
                        first = Some(v.clone());
                    }
                }
            }
            shared_cap.push(first);
            cap_names.push(names);
        }
        // A closure that captures (calls or holds) a sharing closure shares its state too.
        loop {
            let mut changed = false;
            for li in 0..lams.len() {
                if shared_cap[li].is_some() {
                    continue;
                }
                let lf = &lams[li].0;
                let via = cap_names[li].iter().find_map(|(v, d)| {
                    binds.iter().find_map(|(bf, bv, bd, bsp)| {
                        if bf == lf && bv == v && bd == d {
                            lams.iter().position(|(f2, s2, _)| f2 == lf && s2 == bsp).and_then(|lj| shared_cap[lj].clone())
                        } else {
                            None
                        }
                    })
                });
                if via.is_some() {
                    shared_cap[li] = via;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        // Where a closure value goes: `esc` holds (function, variable) pairs whose value leaves the
        // function's direct calls - stored, aliased, returned, put in a literal, handed to a builtin,
        // or passed to a parameter that does (a fixpoint); a parameter only called stays put.
        let flowmap: std::collections::HashMap<(u32, u32), (String, String)> =
            flows.iter().map(|((_, _, _, sp), to)| ((sp.file_id, sp.start), to.clone())).collect();
        let lamflows = std::mem::take(&mut self.sh_lamflows);
        let lam_target = |lsp: &Span| lamflows.iter().find(|(s2, _)| s2 == lsp).map(|(_, t)| t.clone());
        let mut esc: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
        let lam_escapes = |li: usize, esc: &std::collections::HashSet<(String, String)>| -> bool {
            let (lf, lsp, _) = &lams[li];
            let bound: Vec<&String> = binds.iter().filter(|(bf, _, _, bsp)| bf == lf && bsp == lsp).map(|(_, bn, _, _)| bn).collect();
            if bound.is_empty() {
                return match lam_target(lsp) {
                    Some(t) => esc.contains(&t) || reach.contains(&t),
                    None => true,
                };
            }
            bound.iter().any(|bn| esc.contains(&(lf.clone(), (*bn).clone())))
        };
        loop {
            let before = esc.len();
            for (rf, rv, rd, rsp) in &refs {
                if is_callee(rsp) || esc.contains(&(rf.clone(), rv.clone())) || in_thread(rf, *rd, rsp) {
                    continue;
                }
                let out = match flowmap.get(&(rsp.file_id, rsp.start)) {
                    Some(t) => esc.contains(t) || reach.contains(t),
                    None => true,
                };
                if out {
                    esc.insert((rf.clone(), rv.clone()));
                }
            }
            for li in 0..lams.len() {
                if lam_escapes(li, &esc) {
                    for (v, _) in &cap_names[li] {
                        esc.insert((lams[li].0.clone(), v.clone()));
                    }
                }
            }
            if esc.len() == before {
                break;
            }
        }
        let mut errs35: Vec<(String, Span)> = Vec::new();
        for (li, (lf, lsp, _)) in lams.iter().enumerate() {
            let Some(v) = shared_cap[li].clone() else { continue };
            let mut direct: Option<(String, Span)> = None;
            for (bf, bn, bd, bsp) in &binds {
                if bf != lf || bsp != lsp {
                    continue;
                }
                for (rf, rv, rd, rsp) in &refs {
                    if rf == lf && rv == bn && rd == bd && !inside(rsp, lsp) && in_thread(rf, *rd, rsp) {
                        direct.get_or_insert((bn.clone(), *rsp));
                    }
                }
            }
            if let Some((c, at)) = direct {
                errs35.push((format!("the closure `{c}` shares `{v}` with the function that created it (captured by reference, not copied), so running it on this thread races with every other use of `{v}` (a crash or lost updates); a thread may only use closures that own what they capture - share the state through a `Mutex`, an atomic or an actor, or pass the thread its own copy"), at));
            } else if cross && lam_escapes(li, &esc) {
                errs35.push((format!("this closure shares `{v}` with the function that created it (captured by reference, not copied) and leaves this function as a value (stored, returned, or passed on) in a program that hands function values to other threads (`spawn`, `parallel for`, an actor message), so it could run on another thread while `{v}` is used here (a crash or lost updates); share the state through a `Mutex`, an atomic or an actor, or only call the closure directly"), *lsp));
            }
        }
        // Module-level `let mut` globals are shared by every thread with no lock. Each context that
        // can run at the same time as another - the main thread (`main` and what it calls, minus
        // thread bodies), every `spawn` / `parallel for` body and actor handler (and what they
        // call) - is followed; a written global used by two of them, or by one that runs more than
        // once at a time (a `parallel for`, a thread started in a loop or outside `main`, an actor
        // handler), is a race.
        if !mut_globals.is_empty() {
            let written: std::collections::HashSet<String> = refs
                .iter()
                .filter(|(_, rv, rd, rsp)| *rd == 0 && mut_globals.contains(rv) && mark(rsp) >= 1)
                .map(|(_, rv, _, _)| rv.clone())
                .collect();
            let multi = std::mem::take(&mut self.sh_multi);
            let mut by_fn: std::collections::HashMap<&str, Vec<usize>> = std::collections::HashMap::new();
            for (i, (rf, rv, rd, _)) in refs.iter().enumerate() {
                if *rd == 0 && written.contains(rv) {
                    by_fn.entry(rf.as_str()).or_default().push(i);
                }
            }
            let in_any_thread = |f: &String, x: &Span| threads.iter().any(|(tf, ts, _)| tf == f && inside(x, ts));
            // The written globals one context uses (name -> first use).
            let follow = |starts: Vec<(String, Option<Span>)>, skip_threads: bool| -> std::collections::HashMap<String, Span> {
                let mut used: std::collections::HashMap<String, Span> = std::collections::HashMap::new();
                let mut work = starts;
                let mut seen: std::collections::HashSet<(String, Option<(u32, u32)>)> = std::collections::HashSet::new();
                let mut all_vals = false;
                while let Some((f, sp)) = work.pop() {
                    if !seen.insert((f.clone(), sp.map(|s| (s.file_id, s.start)))) {
                        continue;
                    }
                    let within = |x: &Span| sp.is_none_or(|s| inside(x, &s)) && !(skip_threads && in_any_thread(&f, x));
                    for &i in by_fn.get(f.as_str()).map(|v| v.as_slice()).unwrap_or(&[]) {
                        let (_, rv, _, rsp) = &refs[i];
                        if within(rsp) {
                            used.entry(rv.clone()).or_insert(*rsp);
                        }
                    }
                    for (cf, callee, csp) in &calls {
                        if *cf == f && within(csp) {
                            work.push((callee.clone(), None));
                        }
                    }
                    if !all_vals && valcalls.iter().any(|(vf, vsp)| *vf == f && within(vsp)) {
                        all_vals = true;
                        work.extend(lams.iter().map(|(lf, ls, _)| (lf.clone(), Some(*ls))));
                        work.extend(fnvals.iter().map(|n| (n.clone(), None)));
                    }
                }
                used
            };
            let mut ctxs: Vec<(std::collections::HashMap<String, Span>, bool)> = Vec::new();
            ctxs.push((follow(vec![("main".to_string(), None)], true), false));
            let mut tseen: std::collections::HashSet<(String, u32, u32)> = std::collections::HashSet::new();
            for (tf, ts, _) in &threads {
                if !tseen.insert((tf.clone(), ts.file_id, ts.start)) {
                    continue;
                }
                let many = tf != "main"
                    || multi.contains(&(ts.file_id, ts.start))
                    || loops.iter().any(|(lf, l)| lf == tf && inside(ts, l) && l != ts);
                ctxs.push((follow(vec![(tf.clone(), Some(*ts))], false), many));
            }
            let mut hseen: std::collections::HashSet<&String> = std::collections::HashSet::new();
            for h in &handlers {
                if !hseen.insert(h) {
                    continue;
                }
                ctxs.push((follow(vec![(h.clone(), None)], false), true));
            }
            let mut names: Vec<&String> = written.iter().collect();
            names.sort();
            for g in names {
                let users: Vec<(Span, bool, usize)> = ctxs
                    .iter()
                    .enumerate()
                    .filter_map(|(ci, (u, many))| u.get(g).map(|sp| (*sp, *many, ci)))
                    .collect();
                if users.len() >= 2 || users.iter().any(|(_, many, _)| *many) {
                    let at = users.iter().find(|(_, _, ci)| *ci > 0).map(|(sp, _, _)| *sp).unwrap_or(users[0].0);
                    errs35.push((format!("the module-level `let mut {g}` is used here by code that runs on another thread (a `spawn` / `parallel for` body, an actor handler, or a function they call) while other code can use it at the same time, and it is written: globals are shared by every thread with no lock, so the threads race on it (a crash or lost updates); keep it in a `Mutex`, an atomic or an actor, or pass the value to the thread"), at));
                }
            }
        }
        let mut seen35: std::collections::HashSet<(u32, u32, String)> = std::collections::HashSet::new();
        errs35.retain(|(m, sp)| seen35.insert((sp.file_id, sp.start, m.clone())));
        for (msg, sp) in errs35 {
            self.error_with_code(msg, sp, kryos_errors::codes::E0110);
        }
        for (v, c, k, sp) in errs {
            let how = if k >= 1 { "writes it in place" } else { "reads it" };
            self.error_with_code(
                format!("`{v}` is shared with another thread through the closure `{c}` used here, which {how}, while `{v}` is also used outside that closure after the thread starts (or by another closure): the two threads would race on it (a crash or lost updates); keep every use of `{v}` inside that one closure, give the thread its own copy, or share it through a `Mutex`, an atomic or an actor"),
                sp,
                kryos_errors::codes::E0110,
            );
        }
    }

    /// G4 round 35: a value of type `t` holds state another thread could change or free under
    /// it when shared by reference (an array, a map, a struct or enum holding one, ...). Scalars,
    /// `str` (immutable), functions, actors and the stdlib's `@opaque` runtime handles (mutex,
    /// atomics, channels) do not.
    fn sh_heap(&self, t: &Type, depth: u32) -> bool {
        if depth > 8 {
            return true;
        }
        match self.engine.resolve(t) {
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::U8 | Type::U16 | Type::U32 | Type::U64
            | Type::U128 | Type::F32 | Type::F64 | Type::Bool | Type::Char | Type::Str | Type::USize | Type::ISize
            | Type::Void | Type::Never | Type::Error | Type::Function { .. } => false,
            Type::Tuple { elements } => elements.iter().any(|e| self.sh_heap(e, depth + 1)),
            Type::Option { inner } => self.sh_heap(&inner, depth + 1),
            Type::Result { ok, err } => self.sh_heap(&ok, depth + 1) || self.sh_heap(&err, depth + 1),
            Type::Struct { name, generics } => {
                if self.actor_names.contains(&name) || self.opaque_structs.contains(&name) {
                    return false;
                }
                if generics.iter().any(|g| self.sh_heap(g, depth + 1)) {
                    return true;
                }
                match self.env.lookup_struct(&name) {
                    Some(def) => def
                        .fields
                        .iter()
                        .any(|(_, ft)| !matches!(self.engine.resolve(ft), Type::Var(_)) && self.sh_heap(ft, depth + 1)),
                    None => true,
                }
            }
            Type::Enum { name, generics } => {
                if generics.iter().any(|g| self.sh_heap(g, depth + 1)) {
                    return true;
                }
                match self.env.lookup_enum(&name) {
                    Some(def) => def.variants.iter().any(|(_, ps)| {
                        ps.iter().any(|pt| !matches!(self.engine.resolve(pt), Type::Var(_)) && self.sh_heap(pt, depth + 1))
                    }),
                    None => true,
                }
            }
            _ => true,
        }
    }

    /// G4 round 35: `t` carries a function value (also inside a struct / enum / container).
    fn sh_fnty(&self, t: &Type, depth: u32) -> bool {
        if depth > 8 {
            return true;
        }
        match self.engine.resolve(t) {
            Type::Function { .. } | Type::Var(_) => true,
            Type::Array { element, .. } | Type::Set { element } | Type::Option { inner: element } => self.sh_fnty(&element, depth + 1),
            Type::Tuple { elements } => elements.iter().any(|e| self.sh_fnty(e, depth + 1)),
            Type::Map { key, value } => self.sh_fnty(&key, depth + 1) || self.sh_fnty(&value, depth + 1),
            Type::Result { ok, err } => self.sh_fnty(&ok, depth + 1) || self.sh_fnty(&err, depth + 1),
            Type::Struct { name, generics } => {
                if self.actor_names.contains(&name) || self.opaque_structs.contains(&name) {
                    return false;
                }
                generics.iter().any(|g| self.sh_fnty(g, depth + 1))
                    || self.env.lookup_struct(&name).is_some_and(|def| {
                        def.fields.iter().any(|(_, ft)| !matches!(self.engine.resolve(ft), Type::Var(_)) && self.sh_fnty(ft, depth + 1))
                    })
            }
            Type::Enum { name, generics } => {
                generics.iter().any(|g| self.sh_fnty(g, depth + 1))
                    || self.env.lookup_enum(&name).is_some_and(|def| {
                        def.variants.iter().any(|(_, ps)| {
                            ps.iter().any(|pt| !matches!(self.engine.resolve(pt), Type::Var(_)) && self.sh_fnty(pt, depth + 1))
                        })
                    })
            }
            Type::Reference { inner, .. } | Type::Shared { inner } => self.sh_fnty(&inner, depth + 1),
            _ => false,
        }
    }

    /// G4 round 34: an `@budget` argument MIR cannot read (an unknown key, a positional value, a
    /// malformed or negative number) silently meant "unlimited" for that axis.
    fn check_budget_annotation(&mut self, anns: &[kryos_ast::decl::Annotation]) {
        // G4 round 35: lowering reads only the first `@budget`, so a second one was dropped.
        if let Some(second) = anns.iter().filter(|a| a.name == "budget").nth(1) {
            self.error_with_code(
                "a function may carry only one `@budget`; put every limit in it (`@budget(tokens = N, calls = M, usd = X)`)".to_string(),
                second.span,
                kryos_errors::codes::E0110,
            );
        }
        for ann in anns.iter().filter(|a| a.name == "budget") {
            let mut seen: Vec<String> = Vec::new();
            let mut problem: Option<String> = None;
            if ann.args.is_empty() {
                problem = Some("it names no limit".to_string());
            }
            for arg in &ann.args {
                let cleaned: String = arg.chars().filter(|c| !c.is_whitespace()).collect();
                let Some((k, v)) = cleaned.split_once('=') else {
                    problem = Some(format!("`{cleaned}` is not `key = value`"));
                    break;
                };
                let ok = match k {
                    "tokens" | "calls" => v.parse::<i64>().is_ok_and(|n| n >= 0),
                    "usd" => v.parse::<f64>().is_ok_and(|d| d.is_finite() && d >= 0.0 && d * 1_000_000.0 < 9.0e18),
                    _ => {
                        problem = Some(format!("`{k}` is not a budget axis"));
                        break;
                    }
                };
                if !ok {
                    problem = Some(format!("`{v}` is not a valid `{k}` limit (a non-negative {})", if k == "usd" { "decimal number" } else { "integer" }));
                    break;
                }
                if seen.contains(&k.to_string()) {
                    problem = Some(format!("`{k}` is given twice"));
                    break;
                }
                seen.push(k.to_string());
            }
            if let Some(p) = problem {
                self.error_with_code(
                    format!("invalid `@budget`: {p}; write `@budget(tokens = N, calls = M, usd = X)` with any of the three axes (an axis left out is unlimited)"),
                    ann.span,
                    kryos_errors::codes::E0110,
                );
            }
        }
    }

    fn check_late_reqs(&mut self) {
        self.check_parallel_indirect_writes();
        let mut seen = std::collections::HashSet::new();
        for (t, kind, sp) in std::mem::take(&mut self.late_reqs) {
            // Ordering has its own late check (`check_pending_order`).
            if matches!(kind, GenReqKind::Ordered(_)) {
                continue;
            }
            let r = self.engine.resolve(&t);
            if matches!(r, Type::Var(_) | Type::Error) || r.is_error() {
                continue;
            }
            let (ok, code, need) = gen_req_verdict(&kind, r.clone());
            let ok = ok && !(matches!(kind, GenReqKind::TextKey) && self.holds_dyn(&r, 0));
            if ok || !seen.insert(sp) {
                continue;
            }
            self.error_with_code(format!("type mismatch: this value is `{r}`, but {need}"), sp, code);
        }
        // G4 round 29: an unannotated parameter is typed from its uses, so an
        // `f32` (scalar locals only) or, for an actor message, a `dyn` could
        // reach it where the annotated form is rejected (E0110).
        let mut seen = std::collections::HashSet::new();
        for (sp, t) in self.named_param_vars.clone() {
            let r = self.engine.resolve(&t);
            if type_has_f32(&r) && seen.insert(sp) {
                self.error_with_code(
                    format!("this parameter is inferred as `{r}`, but `f32` is currently supported only for scalar locals, arithmetic, and `as f32` casts -- use `f64` here"),
                    sp,
                    kryos_errors::codes::E0110,
                );
            }
        }
        // ... and an unannotated `let` holding a container of `f32`
        // (`let a = [x, x]`, `let t = (x, 0)`, `let o = Some(x)`) crashed both
        // code generators where `let a: [f32] = ..` is rejected.
        for (sp, t) in std::mem::take(&mut self.let_f32_checks) {
            let r = self.engine.resolve(&t);
            if !matches!(r, Type::F32) && type_has_f32(&r) && seen.insert(sp) {
                self.error_with_code(
                    format!("this value is `{r}`, but `f32` is currently supported only for scalar locals, arithmetic, and `as f32` casts -- use `f64` in collections, tuples and payloads"),
                    sp,
                    kryos_errors::codes::E0110,
                );
            }
        }
        for (sp, t) in self.actor_param_vars.clone() {
            let r = self.engine.resolve(&t);
            if self.holds_dyn(&r, 0) && seen.insert(sp) {
                self.error_with_code(
                    format!("an actor's message parameters cannot mention `dyn` (this one is inferred as `{r}`)"),
                    sp,
                    kryos_errors::codes::E0110,
                );
            }
        }
    }

    fn check_pending_order(&mut self) {
        for (t, op, sp) in std::mem::take(&mut self.pending_order_checks) {
            let r = self.engine.resolve(&t);
            let ordered = r.is_numeric()
                || matches!(r, Type::Str | Type::Char | Type::Bool | Type::USize | Type::ISize | Type::Var(_) | Type::Error);
            if !ordered {
                self.error_with_code(
                    format!("cannot apply `{op}` to type `{r}`: ordering is defined for numbers, strings, and chars only -- compare specific fields instead"),
                    sp,
                    kryos_errors::codes::E0100,
                );
            }
        }
    }

    fn export_lambda_param_types(&mut self) {
        self.check_pending_order();
        self.check_late_reqs();
        let pending = std::mem::take(&mut self.pending_lambda_params);
        for (span, tys, ret, gnames) in pending {
            let roots: Vec<(u32, String)> = gnames
                .iter()
                .flat_map(|(ids, n)| {
                    ids.iter()
                        .filter_map(|id| match self.engine.resolve(&Type::Var(*id)) {
                            Type::Var(r) => Some((r, n.clone())),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                })
                .collect();
            let mut resolved: Vec<Option<TypeExpr>> = tys
                .iter()
                .map(|t| {
                    let r = self.engine.resolve(t.as_ref()?);
                    let r = name_generic_vars(&r, &roots);
                    // G4 round 30: a narrow or unsigned integer too (an
                    // unannotated `|v|` over a `[u8]` read 250 as -6).
                    let narrow = matches!(
                        r,
                        Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::I8 | Type::I16 | Type::I32
                    );
                    if is_flowable_param_type(&r) || narrow {
                        concrete_type_to_type_expr(&r)
                    } else {
                        None
                    }
                })
                .collect();
            // G4 round 26: one trailing entry for an un-annotated closure's
            // inferred AGGREGATE return (struct / tuple). MIR otherwise compiled
            // `|x: dyn Sh| H { d: x }` with an i64 return while the caller used
            // the struct return ABI (LLVM: segfault).
            resolved.push(ret.and_then(|t| {
                let r = self.engine.resolve(&t);
                if matches!(r, Type::Struct { .. } | Type::Tuple { .. }) {
                    concrete_type_to_type_expr(&r)
                } else if matches!(r, Type::Void) {
                    // G4 round 32: a closure that returns nothing (a bare
                    // `return`); MIR otherwise gave it an i64 return and the
                    // JIT trapped at the value-less `return`.
                    Some(TypeExpr::Simple { name: "void".to_string(), span: Span::DUMMY })
                } else {
                    None
                }
            }));
            if resolved.iter().any(|x| x.is_some()) {
                self.resolved_lambda_params.insert(span, resolved);
            } else {
                self.resolved_lambda_params.remove(&span);
            }
        }
    }

    fn check_generic_params_rigid(&mut self, fn_name: &str, groups: &[(String, Vec<u32>)], span: Span) {
        let mut seen: Vec<(u32, &str)> = Vec::new();
        for (pname, ids) in groups {
            for id in ids {
                match self.engine.resolve(&Type::Var(*id)) {
                    Type::Var(root) => {
                        if let Some((_, other)) = seen.iter().find(|(r, o)| *r == root && *o != pname.as_str()) {
                            self.error_with_code(
                                format!("generic parameters `{other}` and `{pname}` of `{fn_name}` are used as one type in its body; a generic body must hold for every choice of each parameter"),
                                span,
                                kryos_errors::codes::E0100,
                            );
                            return;
                        }
                        seen.push((root, pname.as_str()));
                    }
                    Type::Error => {}
                    t => {
                        self.error_with_code(
                            format!("generic parameter `{pname}` of `{fn_name}` is used as `{t}` in its body; a generic body must hold for every `{pname}` (take a `{t}` parameter, or convert explicitly)"),
                            span,
                            kryos_errors::codes::E0100,
                        );
                        return;
                    }
                }
            }
        }
    }

    /// Check a declaration's body (second pass).
    fn check_decl(&mut self, decl: &Decl) {
        let generic = match decl {
            Decl::Function { generics, .. } => !generics.is_empty(),
            Decl::Impl {
                generics, methods, ..
            } => {
                !generics.is_empty()
                    || methods.iter().any(|m| {
                        matches!(m, Decl::Function { generics, .. } if !generics.is_empty())
                    })
            }
            Decl::Trait { .. } => true,
            _ => false,
        };
        if generic {
            self.generic_scope_depth += 1;
        }
        let outermost = self.enter_decl(decl);
        self.check_decl_inner(decl);
        self.leave_decl(outermost);
        if generic {
            self.generic_scope_depth -= 1;
        }
    }

    fn check_decl_inner(&mut self, decl: &Decl) {
        match decl {
            Decl::Function {
                name,
                generics,
                params,
                ret_ty,
                body: Some(body),
                span,
                annotations,
                ..
            } => {
                self.env.push_scope();

                self.check_budget_annotation(annotations);
                // Set @pure flag for the duration of this function body.
                let was_pure = self.in_pure_function;
                if self.pure_functions.contains(name) || annotations.iter().any(|a| a.name == "pure") {
                    self.in_pure_function = true;
                }

                // Bind generic type parameters as type variables so they resolve
                // in parameter types, return types, and the function body.
                // Record trait bounds so method calls on this type var can be
                // resolved through the bound trait's method signatures.
                let mut bound_var_ids: Vec<u32> = Vec::new();
                let mut body_tv_ids: Vec<u32> = Vec::new();
                for gp in generics {
                    let tv = self.engine.fresh_var();
                    if let Type::Var(id) = &tv {
                        body_tv_ids.push(*id);
                        if !gp.bounds.is_empty() {
                            self.generic_var_bounds.insert(*id, gp.bounds.clone());
                            bound_var_ids.push(*id);
                        }
                    }
                    self.env.define_var(gp.name.clone(), tv);
                }

                // Bind parameters in function scope.
                let sig = self.env.lookup_function(name).cloned();
                // LEDGER item 6: a generic body's `any`-slot stores are judged under
                // each instantiation (see `AnyStore`); `let y: T` in the body names a
                // fresh var, an alias of the signature's `T`.
                let prev_any_scope = self.current_any_scope;
                self.current_any_scope = match &sig {
                    Some(s) if !s.generic_var_ids.is_empty() => {
                        let aliases = body_tv_ids
                            .iter()
                            .copied()
                            .zip(s.generic_var_ids.iter().copied())
                            .collect();
                        self.enter_any_scope(
                            s.own_cap_var,
                            name.clone(),
                            s.generic_var_ids.clone(),
                            aliases,
                        )
                    }
                    _ => None,
                };
                if let Some(ref sig) = sig {
                    for (pname, pty) in &sig.params {
                        self.env.define_var(pname.clone(), pty.clone());
                        if let Some(p) = params.iter().find(|p| &p.name == pname && p.ty.is_none() && p.name != "self") {
                            self.named_param_vars.push((p.span, pty.clone()));
                        }
                    }
                    self.current_return_type = Some(sig.ret.clone());
                } else {
                    // Fallback: resolve params directly.
                    for param in params {
                        let ty = param
                            .ty
                            .as_ref()
                            .map(|t| self.resolve_type_expr(t))
                            .unwrap_or_else(|| self.engine.fresh_var());
                        self.env.define_var(param.name.clone(), ty);
                    }
                    self.current_return_type = ret_ty.as_ref().map(|t| self.resolve_type_expr(t));
                }

                self.current_function_name = Some(name.clone());
                self.seed_tail_lambda_expected(body);
                if let Some(s) = &sig {
                    // The rows of what the body returns are the UNION of every
                    // `return` (LEDGER root R2): they are storage, not a fact
                    // the first `return` fixes.
                    self.engine.mark_slot_rows(&s.ret, false);
                    self.engine.begin_store_effects(&s.generic_cap_var_ids);
                    self.engine.set_effect_owner(s.own_cap_var);
                    // A container the body was handed is the CALLER's storage.
                    let param_tys: Vec<Type> = s.params.iter().map(|(_, t)| t.clone()).collect();
                    self.engine.mark_input_storage(&param_tys);
                    self.engine.mark_returned_fn_storage(&s.ret);
                }
                self.cap_accum_stack.push(crate::ty::CapRow::empty());
                let prev_rigid = std::mem::take(&mut self.rigid_generic_ids);
                self.rigid_generic_ids.extend(body_tv_ids.iter().copied());
                if let Some(s) = &sig {
                    self.rigid_generic_ids.extend(s.generic_var_ids.iter().copied());
                }
                self.all_rigid_ids.extend(self.rigid_generic_ids.iter().copied());
                let prev_gnames = std::mem::replace(
                    &mut self.current_generic_names,
                    generics
                        .iter()
                        .enumerate()
                        .map(|(i, gp)| {
                            let mut ids = vec![];
                            ids.extend(body_tv_ids.get(i).copied());
                            ids.extend(sig.as_ref().and_then(|s| s.generic_var_ids.get(i)).copied());
                            (ids, gp.name.clone())
                        })
                        .collect(),
                );
                let prev_deferred = std::mem::take(&mut self.deferred_generic_reqs);
                // G4 round 27: a `K` written in a body annotation is the body's
                // own variable, joined to the signature's `K` only by use; one
                // alias group per parameter so a requirement noted on either is
                // judged at each call (`let m: map<K, i64> = {}` alone).
                let fn_alias: Vec<Vec<u32>> = self.current_generic_names.iter().map(|(ids, _)| ids.clone()).filter(|g| g.len() > 1).collect();
                self.all_alias_groups.extend(fn_alias.iter().cloned());
                let mut new_alias = self.req_alias_groups.clone();
                new_alias.extend(fn_alias);
                let prev_alias = std::mem::replace(&mut self.req_alias_groups, new_alias);
                self.check_block(body);
                self.flush_deferred_generic_reqs();
                self.req_alias_groups = prev_alias;
                self.deferred_generic_reqs = prev_deferred;
                self.current_generic_names = prev_gnames;
                self.rigid_generic_ids = prev_rigid;
                if let Some(s) = &sig {
                    let groups: Vec<(String, Vec<u32>)> = generics
                        .iter()
                        .enumerate()
                        .map(|(i, gp)| {
                            let mut ids = vec![];
                            ids.extend(body_tv_ids.get(i).copied());
                            ids.extend(s.generic_var_ids.get(i).copied());
                            (gp.name.clone(), ids)
                        })
                        .collect();
                    self.check_generic_params_rigid(name, &groups, *span);
                }
                self.current_any_scope = prev_any_scope;
                let fn_caps = self.cap_accum_stack.pop().unwrap_or_else(crate::ty::CapRow::empty);
                if std::env::var("KRYOS_ROW_TRACE").is_ok() {
                    eprintln!("[row] fn {} = {}", name, self.engine.resolve_cap_row(&fn_caps).display());
                }
                if let Some(own_var) = sig.as_ref().map(|s| s.own_cap_var) {
                    self.engine.bind_cap_var(own_var, fn_caps.clone());
                    self.log_fn_effect(name.clone(), *span, crate::ty::CapRow::var(own_var));
                }
                self.engine
                    .end_store_effects(sig.as_ref().map(|s| s.own_cap_var));
                self.current_function_name = None;

                // Check for missing return in non-void functions.
                if let Some(ref ret) = self.current_return_type {
                    if *ret != Type::Void && !block_returns(body) {
                        self.error(
                            format!(
                                "function `{name}` has return type but not all paths return a value"
                            ),
                            *span,
                        );
                    }
                }

                self.current_return_type = None;
                self.in_pure_function = was_pure;
                // Clear trait bounds for this function's generic vars so they
                // don't leak into the next function's checking.
                for id in &bound_var_ids {
                    self.generic_var_bounds.remove(id);
                }
                self.env.pop_scope();

                let _ = span; // suppress unused warning
            }
            Decl::Actor {
                name,
                state_fields,
                handlers,
                ..
            } => {
                // register_decl builds the actor's state struct + handler
                // signatures for CALL-SITE typing, but the handler BODIES were
                // never type-checked -- any type error, undefined variable/
                // function, or bad field access inside a handler silently passed
                // `kryos check`. Check each body here, exactly like an impl
                // method, with `self` (the actor's state struct) and the message
                // params in scope.
                let actor_ty = Type::Struct {
                    name: name.clone(),
                    generics: vec![],
                };
                let prev_self = self.current_self_type.take();
                self.current_self_type = Some(actor_ty.clone());
                let prev_actor_handler = self.current_actor_handler.replace(name.clone());
                let prev_fn_state = std::mem::take(&mut self.current_actor_fn_state_fields);
                for f in state_fields.iter() {
                    let fty = self.resolve_type_expr(&f.ty);
                    if Self::type_contains_function(&fty) {
                        self.current_actor_fn_state_fields.insert(f.name.clone());
                    }
                }
                for h in handlers {
                    self.env.push_scope();
                    // Actor state fields are accessible (and mutable) by BARE
                    // name inside a handler (implicit self), e.g. `count = count + 1`.
                    for sf in state_fields {
                        let ft = self.resolve_type_expr(&sf.ty);
                        self.env.define_var_mut(sf.name.clone(), ft);
                    }
                    // Bind params from the REGISTERED signature, not by
                    // re-resolving `p.ty` here. `register_decl` already resolved
                    // the same `TypeExpr` to build the handler's `FunctionSig`,
                    // minting the capability-row var that lands in
                    // `generic_cap_var_ids` -- the only var a CALL SITE can remap
                    // through `instantiate_row`. Re-resolving mints a SECOND,
                    // unrelated row var: the body then charges that one while
                    // callers remap the registered one, so the handler's own row
                    // resolves to a var nothing will ever bind and the call costs
                    // zero (LEDGER item 33). The impl-method path below already
                    // binds from `sig.params` for this reason; actor handlers were
                    // the odd one out. The failure is SILENT -- enforcement runs,
                    // finds an open row, and passes.
                    let h_sig = self.env.lookup_method(name, &h.name).cloned();
                    for p in &h.params {
                        let pty = if p.name == "self" {
                            actor_ty.clone()
                        } else {
                            let from_sig = h_sig.as_ref().and_then(|sig| {
                                sig.params
                                    .iter()
                                    .find(|(pn, _)| pn == &p.name)
                                    .map(|(_, t)| t.clone())
                            });
                            match from_sig {
                                Some(t) => t,
                                None => match p.ty.as_ref() {
                                    Some(t) => self.resolve_type_expr(t),
                                    None => self.engine.fresh_var(),
                                },
                            }
                        };
                        // G4 round 29: an unannotated handler parameter is
                        // written back like a function's (MIR typed it i64).
                        if p.name != "self" && p.ty.is_none() {
                            self.named_param_vars.push((p.span, pty.clone()));
                            self.actor_param_vars.push((p.span, pty.clone()));
                        }
                        self.env.define_var(p.name.clone(), pty);
                    }
                    // `self` is available even in the bare-name handler style
                    // (no explicit `self` param).
                    if !h.params.iter().any(|p| p.name == "self") {
                        self.env.define_var("self".to_string(), actor_ty.clone());
                    }
                    let prev_ret = self.current_return_type.take();
                    // Check the handler body against its DECLARED return type, not
                    // a hardcoded Void -- a request-response handler
                    // (`fn add(x: f64) -> f64 { .. return memory }`, the documented
                    // primary actor pattern) otherwise failed to type-check
                    // ("declared to return void, but body evaluates to f64").
                    self.current_return_type = Some(
                        h.ret_ty
                            .as_ref()
                            .map(|t| self.resolve_type_expr(t))
                            .unwrap_or(Type::Void),
                    );
                    let prev_fn = self.current_function_name.take();
                    self.current_function_name = Some(h.name.clone());
                    let handler_sig = self.env.lookup_method(name, &h.name).cloned();
                    self.sh_actor_fns.push(h.name.clone());
                    if let Some(hs) = &handler_sig {
                        for (pn, _) in &hs.params {
                            self.sh_actor_params.push((h.name.clone(), pn.clone()));
                        }
                    }
                    if let Some(hs) = &handler_sig {
                        if hs.params.iter().any(|(_, t)| self.sh_fnty(t, 0)) {
                            self.sh_fn_cross = true;
                        }
                    }
                    if let Some(hs) = &handler_sig {
                        self.engine.mark_slot_rows(&hs.ret, false);
                        self.engine.begin_store_effects(&hs.generic_cap_var_ids);
                        self.engine.set_effect_owner(hs.own_cap_var);
                        let param_tys: Vec<Type> =
                            hs.params.iter().map(|(_, t)| t.clone()).collect();
                        self.engine.mark_input_storage(&param_tys);
                        self.engine.mark_returned_fn_storage(&hs.ret);
                    }
                    Self::collect_tail_stmts(&h.body, &mut self.fn_tail_stmts);
                    self.cap_accum_stack.push(crate::ty::CapRow::empty());
                    self.check_block(&h.body);
                    let handler_caps = self.cap_accum_stack.pop().unwrap_or_else(crate::ty::CapRow::empty);
                    if std::env::var("KRYOS_ROW_TRACE").is_ok() {
                        eprintln!("[row] handler {}::{} = {}", name, h.name,
                            self.engine.resolve_cap_row(&handler_caps).display());
                    }
                    if let Some(own_var) = self
                        .env
                        .lookup_method(name, &h.name)
                        .map(|sig| sig.own_cap_var)
                    {
                        self.engine.bind_cap_var(own_var, handler_caps.clone());
                        self.log_fn_effect(
                            format!("{name}::{}", h.name),
                            h.span,
                            crate::ty::CapRow::var(own_var),
                        );
                    }
                    self.engine
                        .end_store_effects(handler_sig.as_ref().map(|hs| hs.own_cap_var));
                    self.current_function_name = prev_fn;
                    self.current_return_type = prev_ret;
                    self.env.pop_scope();
                }
                self.current_self_type = prev_self;
                self.current_actor_handler = prev_actor_handler;
                self.current_actor_fn_state_fields = prev_fn_state;
            }
            Decl::Impl {
                target,
                trait_name,
                methods,
                generics: impl_generics,
                span: impl_span,
                ..
            } => {
                // Set Self type for the duration of this impl block.
                let prev_self = self.current_self_type.take();
                // G4 round 15: a bare `impl Bx` of a generic `Bx<T>` is checked as
                // `impl<T> Bx<T>`, so what its body does with `T` holds for every
                // receiver (it was inferred from use and ran on any instantiation).
                let implicit_generics = self.implicit_impl_generics(target, impl_generics, *impl_span);
                let impl_generics: &Vec<kryos_ast::GenericParam> =
                    implicit_generics.as_ref().unwrap_or(impl_generics);

                // Scope the impl's type parameters so method bodies that
                // mention them (`let x: T = ...`, `-> T` in the fallback
                // path) resolve. No-op for concrete impls.
                let scoped_impl_generics = !impl_generics.is_empty();
                // LEDGER item 6: the body-local vars standing for the impl's `T`s.
                let mut impl_body_tv_ids: Vec<u32> = Vec::new();
                if scoped_impl_generics {
                    self.env.push_scope();
                    for gp in impl_generics {
                        let tv = self.engine.fresh_var();
                        if let Type::Var(id) = &tv {
                            impl_body_tv_ids.push(*id);
                        }
                        self.env.define_var(gp.name.clone(), tv);
                    }
                }

                // Resolve the target type so we can bind `self` in methods.
                // G4 round 17: `Self` in a body (`let c: Self = ..`) is the target
                // applied to the impl's body-local parameters, like `B<T>`.
                let body_arity = self
                    .env
                    .lookup_struct(target)
                    .map(|d| d.generic_params.len())
                    .or_else(|| self.env.lookup_enum(target).map(|d| d.generic_params.len()))
                    .unwrap_or(0);
                let body_self_generics: Vec<Type> = if body_arity > 0 && impl_body_tv_ids.len() >= body_arity {
                    impl_body_tv_ids[..body_arity].iter().map(|id| Type::Var(*id)).collect()
                } else {
                    vec![]
                };
                let target_ty = if self.env.lookup_struct(target).is_some() {
                    Some(Type::Struct {
                        name: target.clone(),
                        generics: body_self_generics,
                    })
                } else if self.env.lookup_enum(target).is_some() {
                    Some(Type::Enum {
                        name: target.clone(),
                        generics: body_self_generics,
                    })
                } else {
                    None
                };

                self.current_self_type = target_ty.clone();

                // Trait/impl conformance. A `impl Trait for Type` whose method
                // signature DISAGREES with the trait's declaration (param or
                // return type) was accepted, then dispatched through a generic
                // bound or `dyn` vtable at the trait's declared ABI while the
                // body used the impl's ABI -- a memory-safety SEGFAULT. Also,
                // an `impl UnknownTrait for Type` (typo'd trait name) silently
                // degraded to an inherent impl with no signal. Both checked
                // here (all decls are registered by now, so lookup is
                // order-independent). The comparison is CONSERVATIVE: it flags
                // only a conflict between two fully-GROUND types (primitives /
                // named / ground containers), never one involving a type var,
                // `Self`, a generic param, or a function type -- so a legit
                // generic trait method is never falsely rejected.
                if let Some(tname) = &trait_name {
                    match self.env.lookup_trait(tname).cloned() {
                        None => {
                            self.error_with_code(
                                format!(
                                    "unknown trait `{tname}` in `impl {tname} for {target}` -- the trait is not declared; a misspelled trait name silently becomes an unchecked inherent impl"
                                ),
                                *impl_span,
                                kryos_errors::codes::E0105,
                            );
                        }
                        Some(tdef) => {
                            fn ground_name(t: &Type) -> Option<String> {
                                match t {
                                    Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128
                                    | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128
                                    | Type::F32 | Type::F64 | Type::Bool | Type::Char
                                    | Type::Str | Type::USize | Type::ISize | Type::Void => {
                                        Some(format!("{t:?}"))
                                    }
                                    // G4 round 23: generic arguments, `dyn`, maps, tuples
                                    // and function types are compared too (an impl taking
                                    // `map<str, str>` / `A` / `fn(str)` where the trait
                                    // declares `map<str, i64>` / `dyn Sh` / `fn(i64)` was
                                    // accepted and read one type's memory as the other).
                                    Type::Struct { name, generics } | Type::Enum { name, generics } => {
                                        let kind = if matches!(t, Type::Struct { .. }) { "struct" } else { "enum" };
                                        let gs: Option<Vec<String>> = generics.iter().map(ground_name).collect();
                                        gs.map(|g| format!("{kind} {name}<{}>", g.join(",")))
                                    }
                                    Type::DynTrait { trait_name } => Some(format!("dyn {trait_name}")),
                                    Type::Map { key, value } => match (ground_name(key), ground_name(value)) {
                                        (Some(k), Some(v)) => Some(format!("map<{k},{v}>")),
                                        _ => None,
                                    },
                                    Type::Tuple { elements: elems } => {
                                        let es: Option<Vec<String>> = elems.iter().map(ground_name).collect();
                                        es.map(|e| format!("({})", e.join(",")))
                                    }
                                    Type::Function { params, ret, .. } => {
                                        let ps: Option<Vec<String>> = params.iter().map(ground_name).collect();
                                        match (ps, ground_name(ret)) {
                                            (Some(p), Some(r)) => Some(format!("fn({})->{r}", p.join(","))),
                                            _ => None,
                                        }
                                    }
                                    Type::Array { element, .. } => {
                                        ground_name(element).map(|e| format!("[{e}]"))
                                    }
                                    Type::Option { inner } => {
                                        ground_name(inner).map(|i| format!("Option<{i}>"))
                                    }
                                    Type::Result { ok, err } => match (
                                        ground_name(ok),
                                        ground_name(err),
                                    ) {
                                        (Some(o), Some(e)) => Some(format!("Result<{o},{e}>")),
                                        _ => None,
                                    },
                                    _ => None,
                                }
                            }
                            for method in methods {
                                if let Decl::Function {
                                    name: mname,
                                    params: m_params,
                                    ret_ty: m_ret,
                                    span: m_span,
                                    ..
                                } = method
                                {
                                    let Some(tsig) =
                                        tdef.methods.iter().find(|s| &s.name == mname)
                                    else {
                                        continue;
                                    };
                                    // Compare non-self params positionally.
                                    let impl_np: Vec<&kryos_ast::Param> = m_params
                                        .iter()
                                        .filter(|p| p.name != "self")
                                        .collect();
                                    let trait_np: Vec<&Type> = tsig
                                        .params
                                        .iter()
                                        .filter(|(n, _)| n != "self")
                                        .map(|(_, t)| t)
                                        .collect();
                                    // Arity mismatch: an impl method with more or
                                    // fewer params than the trait declares was
                                    // dispatched through a generic bound at the
                                    // trait's arg count and died with a raw
                                    // Cranelift "mismatched argument count" ICE.
                                    if impl_np.len() != trait_np.len() {
                                        self.error_with_code(
                                            format!("method `{mname}` in `impl {tname} for {target}` takes {} parameter{} but the trait declares {}", impl_np.len(), if impl_np.len() == 1 { "" } else { "s" }, trait_np.len()),
                                            *m_span,
                                            kryos_errors::codes::E0110,
                                        );
                                    }
                                    let slots = self.trait_slots.get(&(tname.clone(), mname.clone())).cloned();
                                    // `Self` in the trait's slot means the impl target there.
                                    let adjust = |tt: Type, slot: Option<(bool, bool)>| -> Type {
                                        match (slot, &target_ty) {
                                            (Some((true, false)), Some(tgt)) => subst_dyn_named(&tt, tname, tgt),
                                            _ => tt,
                                        }
                                    };
                                    if impl_np.len() == trait_np.len() {
                                        for (pi, (ip, tp)) in impl_np.iter().zip(trait_np.iter()).enumerate() {
                                            // G4 round 28: an unannotated parameter matched any
                                            // trait type (`fn m(self: S, a)` for the trait's
                                            // `a: i64`, used as a `str`: segfault through `dyn`).
                                            if ip.ty.is_none() {
                                                self.error_with_code(
                                                    format!("parameter `{}` of method `{mname}` in `impl {tname} for {target}` needs the type the trait declares", ip.name),
                                                    ip.span,
                                                    kryos_errors::codes::E0100,
                                                );
                                            }
                                            if let Some(ty) = &ip.ty {
                                                let ity = self.resolve_type_expr(ty);
                                                let it = self.engine.resolve(&ity);
                                                let tt = self.engine.resolve(tp);
                                                let tt = adjust(tt, slots.as_ref().and_then(|s| s.0.get(pi).copied()));
                                                // G4 round 24: an impl parameter `T` where the trait
                                                // declares a concrete type is a mismatch too.
                                                let impl_var = ground_name(&it).is_none()
                                                    && ground_name(&tt).is_some()
                                                    && impl_body_tv_ids.iter().any(|v| Self::type_mentions_var(&it, *v));
                                                if impl_var
                                                    || matches!((ground_name(&it), ground_name(&tt)), (Some(a), Some(b)) if a != b)
                                                {
                                                    {
                                                        self.error_with_code(
                                                            format!("method `{mname}` in `impl {tname} for {target}` has parameter type `{it}` but the trait declares `{tt}`"),
                                                            *m_span,
                                                            kryos_errors::codes::E0100,
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    // Compare return types.
                                    let impl_ret = match m_ret.as_ref() {
                                        Some(t) => {
                                            let rt = self.resolve_type_expr(t);
                                            self.engine.resolve(&rt)
                                        }
                                        None => Type::Void,
                                    };
                                    let trait_ret = self.engine.resolve(&tsig.ret);
                                    let trait_ret = adjust(trait_ret, slots.as_ref().map(|s| s.1));
                                    let impl_var = ground_name(&impl_ret).is_none()
                                        && ground_name(&trait_ret).is_some()
                                        && impl_body_tv_ids.iter().any(|v| Self::type_mentions_var(&impl_ret, *v));
                                    if impl_var
                                        || matches!((ground_name(&impl_ret), ground_name(&trait_ret)), (Some(a), Some(b)) if a != b)
                                    {
                                        {
                                            self.error_with_code(
                                                format!("method `{mname}` in `impl {tname} for {target}` returns `{impl_ret}` but the trait declares `{trait_ret}`"),
                                                *m_span,
                                                kryos_errors::codes::E0100,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // Self-type conformance (all impls, inherent + trait). A method
                // whose explicit `self: T` annotation names a DIFFERENT concrete
                // struct/enum than the impl target reinterprets the receiver's
                // memory through the wrong layout -> SEGFAULT / garbage read
                // (`impl Speaker for Dog { fn speak(self: Cat) ... }`). `self:
                // Self` and an unannotated `self` resolve to the target and are
                // fine; only a concrete NON-target aggregate is rejected.
                if let Some(tt) = &target_ty {
                    let target_ground = match tt {
                        Type::Struct { name, .. } => Some(name.clone()),
                        Type::Enum { name, .. } => Some(name.clone()),
                        _ => None,
                    };
                    for method in methods {
                        if let Decl::Function {
                            name: mname,
                            params: m_params,
                            span: m_span,
                            ..
                        } = method
                        {
                            if let Some(sp) = m_params.iter().find(|p| p.name == "self") {
                                if let Some(sty) = &sp.ty {
                                    let rs = self.resolve_type_expr(sty);
                                    let self_ground = match self.engine.resolve(&rs) {
                                        Type::Struct { name, .. } => Some(name),
                                        Type::Enum { name, .. } => Some(name),
                                        _ => None, // Self/DynTrait/Var -> fine
                                    };
                                    if let (Some(sg), Some(tg)) = (&self_ground, &target_ground) {
                                        if sg != tg {
                                            self.error_with_code(
                                                format!("method `{mname}` declares `self: {sg}` but is implemented on `{tg}` -- the receiver type must be `{tg}` (or `Self`)"),
                                                *m_span,
                                                kryos_errors::codes::E0100,
                                            );
                                        } else {
                                            // G4 round 24: a generic impl's receiver must be the
                                            // target with the impl's own parameters (`self: Bx<i64>`
                                            // in `impl<T> Bx<T>` read a `Bx<str>`'s field as i64).
                                            let sgen = match self.engine.resolve(&rs) {
                                                Type::Struct { generics, .. } | Type::Enum { generics, .. } => generics,
                                                _ => vec![],
                                            };
                                            let tgen = match tt {
                                                Type::Struct { generics, .. } | Type::Enum { generics, .. } => generics.clone(),
                                                _ => vec![],
                                            };
                                            let same = sgen.is_empty()
                                                || (sgen.len() == tgen.len()
                                                    && sgen.iter().zip(tgen.iter()).all(|(a, b)| self.engine.resolve(a) == *b));
                                            if !same {
                                                self.error_with_code(
                                                    format!("method `{mname}` declares `self: {}` but the impl is for `{tt}` -- a generic impl's receiver must be the target with the impl's own parameters (write `Self`)", self.engine.resolve(&rs)),
                                                    *m_span,
                                                    kryos_errors::codes::E0100,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                for method in methods {
                    if let (
                        Some(ref ty),
                        Decl::Function {
                            name: mname,
                            body: Some(body),
                            params: m_params,
                            ret_ty: m_ret,
                            generics: m_generics,
                            annotations: m_annotations,
                            span: m_span,
                            ..
                        },
                    ) = (&target_ty, method)
                    {
                        // Check the method body inline, binding `self` and
                        // the rest of the params directly from the impl's
                        // signature - without registering the method as a
                        // global function (which would shadow same-named
                        // builtins inside the body).
                        self.env.push_scope();
                        // A `@pure` method is held to the same rules as a `@pure`
                        // function (it read a mutable global and LLVM reused the
                        // stale result, ledger M2).
                        self.check_budget_annotation(m_annotations);
                        let method_was_pure = self.in_pure_function;
                        self.in_pure_function = m_annotations.iter().any(|a| a.name == "pure");
                        // Fallback binding: the bare (non-generic) impl target
                        // type. For a generic impl this is a placeholder --
                        // it's overwritten below from the method's own
                        // signature, which carries the correct generic
                        // parameterization (e.g. `Box<T>`, not bare `Box`).
                        self.env.define_var("self".to_string(), ty.clone());

                        // Bind generics so param/return types resolve.
                        for gp in m_generics {
                            let tv = self.engine.fresh_var();
                            self.env.define_var(gp.name.clone(), tv);
                        }

                        // Bind params (including `self`) using the impl
                        // method's recorded signature when available
                        // (preserves the exact types used elsewhere,
                        // including `self`'s generic args), otherwise resolve
                        // them directly from the AST.
                        //
                        // `self` MUST be rebound here too, not skipped: the
                        // signature's `self` entry was resolved in
                        // register_decl while the impl's `<T>` scope was
                        // active (see the FunctionSig build above), so it
                        // carries `Box<T>` with the SAME generic var id as
                        // `sig.ret`. The fallback binding above has no
                        // generics at all (`Box`), so a bare `return self`
                        // failed to unify against a declared `-> Box<T>`
                        // return -- self's generic parameterization was
                        // silently dropped.
                        if let Some(sig) = self.env.lookup_method(target, mname).cloned() {
                            for (pname, pty) in &sig.params {
                                // G4 round 13: an unannotated `self` of a generic impl is the
                                // bare target; parameterize it by the impl's `T`s so a payload
                                // bound through `match self` carries `T` (its requirements are
                                // then judged per call, like `self.v`'s).
                                let n_impl = impl_generics.len();
                                let pty = match pty {
                                    Type::Enum { name, generics }
                                        if pname == "self"
                                            && generics.is_empty()
                                            && name == target
                                            && n_impl > 0
                                            && sig.generic_var_ids.len() >= n_impl =>
                                    {
                                        Type::Enum {
                                            name: name.clone(),
                                            generics: sig.generic_var_ids[..n_impl].iter().map(|id| Type::Var(*id)).collect(),
                                        }
                                    }
                                    // G4 round 14: the same for a struct, so `self.m0()` in a
                                    // sibling method binds `m0`'s `T` to this method's
                                    // (it came back unbound and was judged as `i64`).
                                    Type::Struct { name, generics }
                                        if pname == "self"
                                            && generics.is_empty()
                                            && name == target
                                            && n_impl > 0
                                            && sig.generic_var_ids.len() >= n_impl =>
                                    {
                                        Type::Struct {
                                            name: name.clone(),
                                            generics: sig.generic_var_ids[..n_impl].iter().map(|id| Type::Var(*id)).collect(),
                                        }
                                    }
                                    other => other.clone(),
                                };
                                if let Some(p) = m_params.iter().find(|p| &p.name == pname && p.ty.is_none() && p.name != "self") {
                                    self.named_param_vars.push((p.span, pty.clone()));
                                }
                                self.env.define_var(pname.clone(), pty);
                            }
                            let prev_ret = self.current_return_type.take();
                            self.current_return_type = Some(sig.ret.clone());
                            let prev_fn = self.current_function_name.take();
                            self.current_function_name = Some(mname.clone());
                            self.seed_tail_lambda_expected(body);
                            // An impl method's OWN row was never computed: this
                            // site had no accumulator frame at all, unlike plain
                            // functions and actor handlers. So `own_cap_var` stayed
                            // permanently unbound, every call site resolved it to
                            // nothing, and a privileged closure handed to an impl
                            // method (`Invoker::run(reader)`) cost zero -- LEDGER
                            // item 35. Mirrors the Decl::Function pattern exactly.
                            self.engine.mark_slot_rows(&sig.ret, false);
                            self.engine.begin_store_effects(&sig.generic_cap_var_ids);
                            self.engine.set_effect_owner(sig.own_cap_var);
                            if trait_name.is_some() {
                                self.engine.mark_dispatch_owner(sig.own_cap_var);
                            }
                            let param_tys: Vec<Type> =
                                sig.params.iter().map(|(_, t)| t.clone()).collect();
                            self.engine.mark_input_storage(&param_tys);
                            self.engine.mark_returned_fn_storage(&sig.ret);
                            // LEDGER item 6: the method's template vars are the impl's
                            // own plus the target definition's (an unannotated
                            // `self.field` read carries the definition's var).
                            let mut canon = sig.generic_var_ids.clone();
                            if let Some(d) = self.env.lookup_struct(target) {
                                canon.extend(d.generic_var_ids.iter().copied());
                            } else if let Some(d) = self.env.lookup_enum(target) {
                                canon.extend(d.generic_var_ids.iter().copied());
                            }
                            let aliases = impl_body_tv_ids
                                .iter()
                                .copied()
                                .zip(sig.generic_var_ids.iter().copied())
                                .collect();
                            let prev_any_scope = self.current_any_scope;
                            self.current_any_scope = self.enter_any_scope(
                                sig.own_cap_var,
                                format!("{target}.{mname}"),
                                canon,
                                aliases,
                            );
                            self.cap_accum_stack.push(crate::ty::CapRow::empty());
                            let prev_rigid = std::mem::take(&mut self.rigid_generic_ids);
                            self.rigid_generic_ids.extend(impl_body_tv_ids.iter().copied());
                            self.rigid_generic_ids.extend(sig.generic_var_ids.iter().copied());
                            self.all_rigid_ids.extend(self.rigid_generic_ids.iter().copied());
                            // G4 round 13: one alias group per impl type parameter.
                            let alias_def_ids: Vec<u32> = self
                                .env
                                .lookup_struct(target)
                                .map(|d| d.generic_var_ids.clone())
                                .or_else(|| self.env.lookup_enum(target).map(|d| d.generic_var_ids.clone()))
                                .filter(|d| d.len() == impl_generics.len())
                                .unwrap_or_default();
                            let prev_alias = std::mem::replace(
                                &mut self.req_alias_groups,
                                (0..impl_generics.len())
                                    .map(|i| {
                                        let mut g = vec![];
                                        g.extend(impl_body_tv_ids.get(i).copied());
                                        g.extend(sig.generic_var_ids.get(i).copied());
                                        g.extend(alias_def_ids.get(i).copied());
                                        g
                                    })
                                    .collect(),
                            );
                            self.all_alias_groups.extend(self.req_alias_groups.iter().cloned());
                            let prev_gnames = std::mem::replace(
                                &mut self.current_generic_names,
                                impl_generics
                                    .iter()
                                    .enumerate()
                                    .map(|(i, gp)| (self.req_alias_groups.get(i).cloned().unwrap_or_default(), gp.name.clone()))
                                    .collect(),
                            );
                            let prev_deferred = std::mem::take(&mut self.deferred_generic_reqs);
                            self.check_block(body);
                            self.flush_deferred_generic_reqs();
                            self.deferred_generic_reqs = prev_deferred;
                            self.current_generic_names = prev_gnames;
                            self.req_alias_groups = prev_alias;
                            self.rigid_generic_ids = prev_rigid;
                            let def_ids: Vec<u32> = self
                                .env
                                .lookup_struct(target)
                                .map(|d| d.generic_var_ids.clone())
                                .or_else(|| self.env.lookup_enum(target).map(|d| d.generic_var_ids.clone()))
                                .filter(|d| d.len() == impl_generics.len())
                                .unwrap_or_default();
                            let groups: Vec<(String, Vec<u32>)> = impl_generics
                                .iter()
                                .enumerate()
                                .map(|(i, gp)| {
                                    let mut ids = vec![];
                                    ids.extend(impl_body_tv_ids.get(i).copied());
                                    ids.extend(sig.generic_var_ids.get(i).copied());
                                    ids.extend(def_ids.get(i).copied());
                                    (gp.name.clone(), ids)
                                })
                                .collect();
                            self.check_generic_params_rigid(&format!("{target}.{mname}"), &groups, *m_span);
                            self.current_any_scope = prev_any_scope;
                            let method_caps = self
                                .cap_accum_stack
                                .pop()
                                .unwrap_or_else(crate::ty::CapRow::empty);
                            self.engine.bind_cap_var(sig.own_cap_var, method_caps);
                            self.engine.end_store_effects(Some(sig.own_cap_var));
                            self.current_function_name = prev_fn;
                            self.current_return_type = prev_ret;
                        } else {
                            for param in m_params {
                                if param.name == "self" {
                                    continue;
                                }
                                let ty = param
                                    .ty
                                    .as_ref()
                                    .map(|t| self.resolve_type_expr(t))
                                    .unwrap_or_else(|| self.engine.fresh_var());
                                self.env.define_var(param.name.clone(), ty);
                            }
                            let prev_ret = self.current_return_type.take();
                            self.current_return_type =
                                m_ret.as_ref().map(|t| self.resolve_type_expr(t));
                            let prev_fn = self.current_function_name.take();
                            self.current_function_name = Some(mname.clone());
                            self.seed_tail_lambda_expected(body);
                            // No signature to bind, but still give the body its own
                            // frame so its authority cannot leak into an unrelated
                            // enclosing accumulator.
                            self.cap_accum_stack.push(crate::ty::CapRow::empty());
                            self.check_block(body);
                            let _ = self.cap_accum_stack.pop();
                            self.current_function_name = prev_fn;
                            self.current_return_type = prev_ret;
                        }

                        self.in_pure_function = method_was_pure;
                        self.env.pop_scope();
                    } else {
                        self.check_decl(method);
                    }
                }

                if scoped_impl_generics {
                    self.env.pop_scope();
                }
                self.current_self_type = prev_self;
            }
            Decl::Trait {
                name,
                generics,
                methods,
                ..
            } => {
                // The BODY of a trait default method. `register_decl` records only
                // the signatures ("bodies live in each impl"), and this match had
                // no arm for the trait, so a default body was never checked: a
                // type error in one was accepted and a `deny!` block in one was
                // never judged by the row layer (LEDGER item 122). Check each body
                // like an impl method body, with `Self` bound to the trait itself
                // (the same `Self` its signatures were resolved with).
                let prev_self = self.current_self_type.take();
                let self_ty = Type::DynTrait {
                    trait_name: name.clone(),
                };
                self.current_self_type = Some(self_ty.clone());
                let prev_default_self = self.trait_default_self.replace(name.clone());
                let trait_def = self.env.lookup_trait(name).cloned();
                // G4 round 28: a trait method's parameters are its contract with
                // every impl and every `dyn` caller; an unannotated one matched
                // anything (`fn m(self: Self, a)` with an impl `a: str`, called
                // with an integer through `dyn`: segfault).
                for method in methods {
                    if let Decl::Function { name: mname, params: m_params, .. } = method {
                        for p in m_params.iter().filter(|p| p.name != "self" && p.ty.is_none()) {
                            self.error_with_code(
                                format!("parameter `{}` of trait method `{name}.{mname}` needs a type annotation", p.name),
                                p.span,
                                kryos_errors::codes::E0100,
                            );
                        }
                    }
                }
                self.env.push_scope();
                for gp in generics {
                    let tv = self.engine.fresh_var();
                    self.env.define_var(gp.name.clone(), tv);
                }
                for method in methods {
                    let Decl::Function {
                        name: mname,
                        body: Some(body),
                        params: m_params,
                        ret_ty: m_ret,
                        generics: m_generics,
                        ..
                    } = method
                    else {
                        continue;
                    };
                    self.env.push_scope();
                    self.env.define_var("self".to_string(), self_ty.clone());
                    for gp in m_generics {
                        let tv = self.engine.fresh_var();
                        self.env.define_var(gp.name.clone(), tv);
                    }
                    let sig = trait_def
                        .as_ref()
                        .and_then(|d| d.methods.iter().find(|s| &s.name == mname))
                        .cloned();
                    let prev_ret = self.current_return_type.take();
                    let prev_fn = self.current_function_name.take();
                    self.current_function_name = Some(mname.clone());
                    let prev_default_cap = self.current_default_cap.take();
                    self.current_default_cap = sig.as_ref().map(|s| s.own_cap_var);
                    if let Some(sig) = &sig {
                        for (pname, pty) in &sig.params {
                            if pname != "self" {
                                self.env.define_var(pname.clone(), pty.clone());
                            }
                        }
                        self.current_return_type = Some(sig.ret.clone());
                        self.seed_tail_lambda_expected(body);
                        self.engine.mark_slot_rows(&sig.ret, false);
                        self.engine.begin_store_effects(&sig.generic_cap_var_ids);
                        self.engine.set_effect_owner(sig.own_cap_var);
                        let param_tys: Vec<Type> =
                            sig.params.iter().map(|(_, t)| t.clone()).collect();
                        self.engine.mark_input_storage(&param_tys);
                        self.engine.mark_returned_fn_storage(&sig.ret);
                    } else {
                        for param in m_params {
                            if param.name == "self" {
                                continue;
                            }
                            let ty = param
                                .ty
                                .as_ref()
                                .map(|t| self.resolve_type_expr(t))
                                .unwrap_or_else(|| self.engine.fresh_var());
                            self.env.define_var(param.name.clone(), ty);
                        }
                        self.current_return_type =
                            m_ret.as_ref().map(|t| self.resolve_type_expr(t));
                        self.seed_tail_lambda_expected(body);
                    }
                    self.cap_accum_stack.push(crate::ty::CapRow::empty());
                    self.check_block(body);
                    let method_caps = self
                        .cap_accum_stack
                        .pop()
                        .unwrap_or_else(crate::ty::CapRow::empty);
                    if let Some(sig) = &sig {
                        self.engine.bind_cap_var(sig.own_cap_var, method_caps);
                        self.engine.end_store_effects(Some(sig.own_cap_var));
                    }
                    self.current_function_name = prev_fn;
                    self.current_return_type = prev_ret;
                    self.current_default_cap = prev_default_cap;
                    self.env.pop_scope();
                }
                self.env.pop_scope();
                self.trait_default_self = prev_default_self;
                self.current_self_type = prev_self;
            }
            _ => {}
        }
    }

    // ── Block / statement checking ───────────────────────────────────

    pub fn check_block(&mut self, block: &Block) {
        for stmt in &block.stmts {
            self.check_stmt(stmt);
        }
    }

    /// A call `recv.method(args)` through a trait's own signature (a generic
    /// bound, a `dyn`, or `self` inside a default body of that trait) reaches the
    /// default body of the method, when it has one, or the method of any impl of
    /// the trait, and names none of them. Reference every one of them with this
    /// call's arguments: their stores are replayed, their `deny!` obligations are
    /// judged on what this call passes, and what they return carries the rows of
    /// what they return. `inst_params` / `inst_ret` / `cap_var_map` are the
    /// trait signature as instantiated for this call, its arguments already
    /// unified. Returns the row the call charges its caller.
    fn reference_trait_dispatch(
        &mut self,
        trait_name: &str,
        method: &str,
        sig: &FunctionSig,
        inst_params: &[Type],
        inst_ret: &Type,
        cap_var_map: &std::collections::HashMap<crate::ty::CapVarId, crate::ty::CapVarId>,
        span: Span,
    ) -> crate::ty::CapRow {
        let (_own_row, mut charge) = self
            .engine
            .reference_row(sig.own_cap_var, cap_var_map, span);
        for imp in self.env.impl_methods_of_trait(trait_name, method) {
            if imp.own_cap_var == sig.own_cap_var {
                continue;
            }
            let r = self
                .engine
                .reference_candidate(&imp, inst_params, inst_ret, span);
            charge = charge.union(&r);
        }
        charge
    }

    /// The value type of a trailing `try { .. } catch e { .. }` used as a
    /// block's tail VALUE (mirrors the `Stmt::If`/`Expr::IfExpr` branch-
    /// unification logic in `infer_block_as_expr`/`Expr::IfExpr`): unify the
    /// try block's tail type with the catch block's tail type, excluding
    /// either side from unification if it always diverges (throw/return) --
    /// same divergence rule as an if/else branch pair, via `block_diverges`.
    fn infer_try_catch_value_type(
        &mut self,
        try_block: &Block,
        catch_name: &str,
        catch_block: &Block,
        span: Span,
    ) -> Type {
        self.env.push_scope();
        let try_ty = self.infer_block_as_expr(try_block);
        self.env.pop_scope();
        let try_diverges = block_diverges(try_block);

        self.env.push_scope();
        self.env.define_var(catch_name.to_string(), Type::Str);
        let catch_ty = self.infer_block_as_expr(catch_block);
        self.env.pop_scope();
        let catch_diverges = block_diverges(catch_block);

        match (try_diverges, catch_diverges) {
            (true, true) => Type::Void,
            (true, false) => catch_ty,
            (false, true) => try_ty,
            (false, false) => {
                if let Err(diag) = self.engine.unify(&try_ty, &catch_ty, span) {
                    self.diagnostics.push(diag);
                }
                try_ty
            }
        }
    }

    /// Like `check_block`, but returns the type of the tail expression if the
    /// last statement is an `Expr` statement (i.e. the block is used as a value).
    /// Returns `Type::Void` if the block is empty or ends with a non-expr statement.
    fn infer_block_as_expr(&mut self, block: &Block) -> Type {
        let n = block.stmts.len();
        for (i, stmt) in block.stmts.iter().enumerate() {
            if i == n - 1 {
                if let Stmt::Expr { expr, .. } = stmt {
                    return self.infer_expr(expr);
                }
                // Follow-up 18: an if-else as the last statement is the block's value
                // expression. It is typed as that `if` expression (`as_value_if_expr`, elifs
                // folded into nested `if`s), so its branches go through the same
                // order-independent integer join as any other `if`, at any depth.
                if let Some(if_expr) = stmt.as_value_if_expr() {
                    return self.infer_expr(&if_expr);
                }
                // A trailing `try { .. } catch e { .. }` is the block's tail
                // VALUE too, same as the if-else case just above. Without
                // this a value-position block ending in try/catch (or an
                // if/match branch ending in one) typed as `void` -- e.g.
                // `let r = if n > 0 { try { n * 2 } catch e { -1 } } else {
                // 0 }` failed with "type mismatch: expected void, found
                // i64" on the else branch.
                if let Stmt::TryCatch {
                    try_block,
                    catch_name,
                    catch_block,
                    span,
                } = stmt
                {
                    return self.infer_try_catch_value_type(
                        try_block, catch_name, catch_block, *span,
                    );
                }
            }
            self.check_stmt(stmt);
        }
        Type::Void
    }

    fn check_stmt(&mut self, stmt: &Stmt) {
        if self.current_default_cap.is_some() {
            let bare = match stmt {
                Stmt::Let { value: Some(v), .. } | Stmt::Return { value: Some(v), .. } => Some(v),
                Stmt::Assign { value, .. } => Some(value),
                Stmt::Expr { expr, .. } => Some(expr),
                _ => None,
            };
            if let Some(Expr::Identifier { span, .. }) = bare {
                self.default_self_ok.insert(*span);
            }
        }
        match stmt {
            Stmt::Let {
                name,
                mutable,
                ty,
                value,
                span,
                pattern,
            } => {
                // C04(3): `self` names the receiver; the deny!/actor analyses
                // assume it is never rebound inside a method or handler.
                if name == "self" && pattern.is_none() {
                    self.error(
                        "`self` cannot be rebound with `let`; bind the value to another name".to_string(),
                        *span,
                    );
                }
                // A BARE `f32` let-annotation is one of the two legal scalar
                // f32 positions (with `as f32` casts) -- resolve it directly,
                // bypassing resolve_type_expr's composite-position rejection.
                let declared_ty = ty.as_ref().map(|t| {
                    if matches!(t, TypeExpr::Simple { name, .. } if name == "f32") {
                        Type::F32
                    } else {
                        self.resolve_type_expr(t)
                    }
                });
                // An annotated binding is storage: every later store into it
                // widens the annotation's row (LEDGER root R2).
                if let Some(d) = &declared_ty {
                    self.engine.mark_slot_rows(d, false);
                    // G4 round 27: an annotated map / set's key is a key use
                    // (`let mut m: map<K, i64> = {}` in a generic body).
                    if let Type::Map { key, .. } | Type::Set { element: key } = self.engine.resolve(d) {
                        self.map_key_tys.push((*span, (*key).clone()));
                        if matches!(self.engine.resolve(&key), Type::Var(_)) {
                            self.note_generic_req(&key, GenReqKind::MapKey, *span);
                        }
                    }
                }
                // A plain `let name = |...| { ... }` binding (no destructuring
                // pattern) may recurse through its own name -- this is exactly
                // what a nested/local `fn name(...) { ... }` desugars to in the
                // parser. Flag it so the upcoming `Expr::Lambda` check can
                // pre-bind `name` before checking its own body.
                if pattern.is_none() && !matches!(value, Some(Expr::Lambda { .. })) {
                    if let (Some(f), Some(v)) = (self.current_function_name.clone(), value) {
                        self.sh_lets.push((f, name.clone(), self.env.depth().saturating_sub(1), v.span()));
                    }
                }
                if pattern.is_none() && matches!(value, Some(Expr::Lambda { .. })) {
                    self.pending_self_recursive_name = Some(name.clone());
                    if let (Some(f), Some(v)) = (self.current_function_name.clone(), value) {
                        self.sh_binds.push((f, name.clone(), self.env.depth().saturating_sub(1), v.span()));
                    }
                    // G4 round 32: only an immutable binding names one closure for good.
                    if !*mutable {
                        self.pw_pending_closure = Some(self.pw_key(name, self.env.depth().saturating_sub(1)));
                    }
                }
                // G4 round 32: `let f = w` names the function `w`.
                if let (None, false, Some(Expr::Identifier { name: fname, .. })) = (pattern, *mutable, value) {
                    if self.env.lookup_var(fname).is_none()
                        && self.env.lookup_function(fname).is_some_and(|s| s.own_cap_var != self.builtin_cap_var)
                    {
                        let key = self.pw_key(name, self.env.depth().saturating_sub(1));
                        self.pw_fn_alias.insert(key, fname.clone());
                    }
                }
                // See `suppress_array_elem_unify`: a `[dyn Trait]` annotation
                // over an array literal is already rejected (E0110) by
                // `resolve_type_expr` above -- don't let the array literal's
                // own pairwise unify pile on a second, confusing diagnostic.
                // Checked against the RAW annotation, not the resolved
                // Type::Error it produced: Type::Error alone is ambiguous
                // (an unrelated unknown-type-name annotation also resolves
                // to it, and there a genuinely mismatched array literal
                // must keep its own element diagnostic).
                if let (Some(TypeExpr::Array { element, .. }), Some(Expr::ArrayLiteral { span: arr_span, .. })) =
                    (ty.as_ref(), value.as_ref())
                {
                    if matches!(element.as_ref(), TypeExpr::DynTrait { .. }) {
                        self.suppress_array_elem_unify.insert(*arr_span);
                    }
                }
                // The annotation is the slot a generic call's result lands in (`id(..)` below).
                let inferred_ty = match (declared_ty.as_ref(), value.as_ref()) {
                    (Some(d), Some(v)) => Some(self.infer_expr_in(v, d)),
                    (_, v) => v.map(|v| self.infer_expr(v)),
                };

                // LEDGER item 24: `any` erases to a bare i64 at codegen with
                // NO runtime type tag (item 6, ABI-blocked design note --
                // fixing this generally needs a tagged-value ABI change).
                // `bool` (i1) and `f64`/`f32` (double/float) have a NATIVE
                // LLVM representation that differs from i64, so storing one
                // directly into an explicit `any` slot either fails the LLVM
                // AOT build ("defined with type 'i1'/'double' but expected
                // 'i64'") or silently misrenders on the Cranelift JIT (prints
                // the raw bit pattern instead of the value) -- reproduced
                // live both ways. `i64`/`str`/array/map/struct values are
                // already i64-shaped (value or pointer) and are unaffected.
                // Reject at check time with a clear diagnostic instead of
                // letting either backend discover it downstream as a build
                // failure or a silent wrong answer.
                if let Some(TypeExpr::Simple { name: tn, .. }) = ty.as_ref() {
                    if tn == "any" || tn == "Any" {
                        if let Some(ref inferred) = inferred_ty {
                            let resolved = self.engine.resolve(inferred);
                            if matches!(resolved, Type::Bool | Type::F64 | Type::F32) {
                                self.error_with_code(
                                    format!(
                                        "cannot store a `{resolved}` value in an `any`-typed binding -- `any` is erased to a bare i64 at runtime with no type tag, and `{resolved}`'s native representation is not i64-compatible, so this either fails to build on the AOT backend or silently prints the wrong value on the JIT backend. Keep the value in its concrete type (`let x: {resolved} = ..`) instead of erasing it to `any`, or convert it to its final form (e.g. `to_string(..)`) before storing it"
                                    ),
                                    *span,
                                    kryos_errors::codes::E0110,
                                );
                            }
                        }
                    }
                }

                let final_ty = match (declared_ty, inferred_ty) {
                    (Some(decl), Some(mut inferred)) => {
                        // A bare FLOAT LITERAL adapts to a narrower declared
                        // float type: `let a: f32 = 3.14` types the literal
                        // f32, mirroring narrow-int literal inference
                        // (`let b: u8 = 200`). Literal-only by design --
                        // a COMPUTED f64 still needs an explicit `as f32`
                        // (lossy narrowing must be visible), and negated
                        // literals (`-1.5`, a unary op on a literal) count.
                        let is_float_literal = match value.as_ref() {
                            Some(Expr::FloatLiteral { .. }) => true,
                            Some(Expr::UnaryOp { operand, .. }) => {
                                matches!(operand.as_ref(), Expr::FloatLiteral { .. })
                            }
                            _ => false,
                        };
                        if is_float_literal
                            && inferred == Type::F64
                            && self.engine.resolve(&decl) == Type::F32
                        {
                            inferred = Type::F32;
                        }
                        // Both declared and inferred: unify them.
                        if let Err(diag) = self.engine.unify(&decl, &inferred, *span) {
                            self.diagnostics.push(diag);
                        }
                        if let Some(v) = value.as_ref() {
                            self.check_int_literal_range(&decl, v, *span);
                        }
                        // LEDGER item 6: the store into the annotation's slot. A type alias
                        // of `any` is the same slot (it resolves to the sentinel) but is not
                        // the literal `any`: the item-24 check above and the `str` refinement
                        // below are keyed to the literal, so the alias is judged strictly.
                        let literal_any = matches!(
                            ty.as_ref(),
                            Some(TypeExpr::Simple { name: tn, .. }) if tn == "any" || tn == "Any"
                        );
                        let any_annot =
                            literal_any || matches!(self.engine.resolve(&decl), Type::Error);
                        let mut refined = false;
                        if any_annot {
                            match self.engine.resolve(&inferred) {
                                // Reported just above for the literal `any` (item 24).
                                Type::Bool | Type::F64 | Type::F32 => {
                                    if !literal_any {
                                        self.note_any_store(&decl, &inferred, *span, AnyStore::LetAny);
                                    }
                                }
                                // An IMMUTABLE `let x: any = <str>` has exactly one value
                                // for its whole life, so its concrete type is statically
                                // known even though `any` carries no runtime tag: the
                                // binding keeps `str` (checker env AND MIR slot) and
                                // `to_string(x)` / `println(x)` print the text. Every
                                // other store into an `any` slot is judged by
                                // `report_any_flows`.
                                Type::Str if literal_any && !*mutable && pattern.is_none() => {
                                    refined = true
                                }
                                // A `let mut` can be reassigned to another type, so it
                                // stays the erased slot; and a generic initializer is
                                // judged under each instantiation (a shared generic
                                // body is lowered once, erased, so it cannot refine).
                                Type::Str | Type::Var(_) => {
                                    self.note_any_store(&decl, &inferred, *span, AnyStore::LetAny);
                                }
                                _ => {}
                            }
                        } else if ty.is_some() {
                            self.note_any_store(&decl, &inferred, *span, AnyStore::LetAnn);
                        }
                        if refined {
                            self.record_let_type(*span, Type::Str);
                            Type::Str
                        } else {
                            decl
                        }
                    }
                    (Some(decl), None) => decl,
                    (None, Some(inferred)) => self.generalize_binding_type(inferred),
                    (None, None) => {
                        // No type info at all - create a fresh variable.
                        self.engine.fresh_var()
                    }
                };

                // Record the checker's authoritative type for unannotated
                // bindings the MIR's static inference gets wrong:
                //   - empty-array `let a = []` (element type comes from later
                //     `push` calls);
                //   - block-valued `let z = { ...; tail }` whose tail
                //     references a block-local -- MIR's infer_expr_type can't
                //     resolve a local declared earlier in the same block, so
                //     it defaulted to i64 and mis-coerced a str/ptr value into
                //     an `inttoptr` on AOT (clang rejected the module).
                // `concrete_type_to_type_expr` (applied when the map is
                // consumed) keeps only fully-resolved concrete types.
                if ty.is_none() {
                    self.let_f32_checks.push((*span, final_ty.clone()));
                }
                if ty.is_none() {
                    let record = match value.as_ref() {
                        Some(Expr::ArrayLiteral { elements, .. }) => elements.is_empty(),
                        // Empty map `let m = {}` -- like the empty-array case, the
                        // key/value types come from later `m[k] = v` assignments,
                        // which unify the map's fresh type vars. Without recording
                        // the authoritative type, MIR defaulted the value slot to
                        // i64 and a str/aggregate value read back as raw pointer
                        // bits (silent miscompile).
                        Some(Expr::MapLiteral { entries, .. }) => entries.is_empty(),
                        Some(Expr::Block { .. }) => true,
                        _ => false,
                    };
                    if record {
                        self.record_let_type(*span, final_ty.clone());
                    } else if pattern.is_none() && value.is_some() {
                        if let Some((prev, _)) = self
                            .resolved_result_lets
                            .insert(*span, (final_ty.clone(), self.generic_scope_depth > 0))
                        {
                            self.let_collisions.push((*span, prev));
                        }
                    }

                    // LEDGER item 40c: a call to a GENERIC free function
                    // (`fn f<T>(..) -> ..`) whose return type mentions a
                    // generic param `T` that does NOT appear anywhere in
                    // its OWN PARAMETER LIST is structurally unbindable from
                    // any argument, for any caller, ever -- `to_array<T>(r:
                    // Result) -> [T]` is the exact shape: `Result`'s payload
                    // is the hand-rolled `any` enum (no `T` inside it), so
                    // `T` has nothing to unify against no matter what is
                    // passed. This is a pure signature-shape check (the
                    // function's DECLARED param/return types, not a fresh
                    // per-call-site instantiation), so it does NOT fire for
                    // a normal generic like `push<T>(arr: [T], val: T) ->
                    // [T]` or `count<T>(arr: [T]) -> i64`, where `T` DOES
                    // appear in a param and genuinely binds from the
                    // argument at every call site -- including inside
                    // another generic function/struct's own template body,
                    // where the checker's single pass over that body only
                    // ever sees the ENCLOSING generic's own abstract
                    // placeholder var (never a concrete type until each
                    // real monomorphized call site), which a naive
                    // "did this end up concrete" check would have wrongly
                    // flagged. Reject immediately at the call site instead
                    // of shipping the erasure sentinel through codegen (the
                    // item 40c repro: unannotated `to_array(Ok("hi-there"))`
                    // printed a raw pointer, not the string).
                    // Item 48 (reopened from 40c): the check below used to
                    // only match `value` when it was DIRECTLY a `FnCall` --
                    // so a destructuring binding, `let (a, n) =
                    // (to_array(Ok("hi-there")), 5)`, never matched at all
                    // (the RHS here is a `TupleLiteral`, not a `FnCall`),
                    // and passed `kryos check` clean while still printing a
                    // raw pointer on both backends.
                    // `check_unbindable_generic_binding` walks the
                    // pattern/value pair recursively (tuple + struct
                    // destructuring, any nesting depth), reporting at each
                    // individual unbindable call's own span.
                    self.check_unbindable_generic_binding(pattern.as_ref(), value.as_ref());
                }

                // Binding the result of the IN-PLACE builtins `sort`/`reverse`
                // (typed Void deliberately -- see the FnCall arm) previously
                // surfaced only as downstream "type `void` is not indexable" /
                // "cannot iterate over `void`" errors that never mentioned the
                // actual mistake. Steer directly at the binding site.
                if self.engine.resolve(&final_ty) == Type::Void {
                    if let Some(Expr::FnCall { callee, .. }) = value.as_ref() {
                        if let Expr::Identifier { name: cn, .. } = callee.as_ref() {
                            if cn == "sort" || cn == "reverse" {
                                self.error(
                                    format!(
                                        "the builtin `{cn}` sorts in place and returns nothing -- call `{cn}(arr)` as a statement, or `use std::iter::{{{cn}}}` for the copy-returning version"
                                    ),
                                    *span,
                                );
                            }
                        }
                    }
                }

                if let Some(pat) = pattern {
                    // Tuple / struct destructuring: bind each variable in the pattern.
                    // Pass through the outer `let mut` so `let mut (a, b) = ...`
                    // makes both bindings mutable, and `let (mut a, b) = ...`
                    // makes only `a` mutable via the per-element `mut` flag
                    // inside bind_pattern_with_mut.
                    self.pattern_dup_seen = Some(std::collections::HashMap::new());
                    self.bind_pattern_with_mut(pat, &final_ty, *mutable);
                    self.pattern_dup_seen = None;
                } else if *mutable {
                    self.env.define_var_mut(name.clone(), final_ty);
                } else {
                    self.env.define_var(name.clone(), final_ty);
                }
            }
            Stmt::Assign {
                target,
                value,
                span,
                op,
            } => {
                // A field or element store needs a place underneath: a variable
                // (or `*p`). Rooted in a call or a literal, it wrote into a
                // temporary that was dropped right after (ledger A6).
                if matches!(target, Expr::FieldAccess { .. } | Expr::IndexAccess { .. }) {
                    let mut root = target;
                    while let Expr::FieldAccess { object, .. } | Expr::IndexAccess { object, .. } = root {
                        root = object;
                    }
                    if !matches!(root, Expr::Identifier { .. } | Expr::Deref { .. }) {
                        self.error_with_code(
                            "this assignment stores into a temporary value (the result of a call or a literal), so the write is lost; bind the value to a `let mut` variable and assign through it"
                                .to_string(),
                            *span,
                            kryos_errors::codes::E0110,
                        );
                    }
                }
                self.note_parallel_write(target, *span, false);
                if let (Expr::Identifier { name, .. }, Expr::Lambda { span: ls, .. }) = (target, value) {
                    if let (Some(f), Some(d)) = (self.current_function_name.clone(), self.env.var_depth(name)) {
                        self.sh_binds.push((f, name.clone(), d, *ls));
                    }
                } else {
                    let mut r = target;
                    while let Expr::FieldAccess { object, .. } | Expr::IndexAccess { object, .. } = r {
                        r = object;
                    }
                    if let Expr::Identifier { name, .. } = r {
                        if let (Some(f), Some(d)) = (self.current_function_name.clone(), self.env.var_depth(name)) {
                            self.sh_lets.push((f, name.clone(), d, value.span()));
                        }
                    }
                }
                let target_ty = self.infer_expr(target);
                let mut value_ty = self.infer_expr_in(value, &target_ty);
                self.check_int_literal_range(&target_ty, value, *span);
                // Float-literal adaptation to an f32 target, mirroring the
                // `let` path: `m = 2.5` on an f32 var types the literal f32.
                // Literal-only; computed f64 still needs an explicit cast.
                let assign_is_float_literal = match value {
                    Expr::FloatLiteral { .. } => true,
                    Expr::UnaryOp { operand, .. } => {
                        matches!(operand.as_ref(), Expr::FloatLiteral { .. })
                    }
                    _ => false,
                };
                if assign_is_float_literal
                    && value_ty == Type::F64
                    && self.engine.resolve(&target_ty) == Type::F32
                {
                    value_ty = Type::F32;
                }
                // LEDGER item 6: a store into an `any` local, field or element (a
                // compound `a += [..]` stores its operand into the slot too).
                let _ = op;
                self.note_any_store(&target_ty, &value_ty, *span, AnyStore::Assign);
                // G4 round 24: an array / map element store (`xs[0] = B {..}`) and a
                // tuple element store (`t.0 = B {..}`) are not boxing sites.
                let elem_store = match target {
                    Expr::IndexAccess { .. } => true,
                    Expr::FieldAccess { field, .. } => !field.is_empty() && field.chars().all(|c| c.is_ascii_digit()),
                    _ => false,
                };
                let assigned = if elem_store {
                    self.unify_no_dyn(&target_ty, &value_ty, *span)
                } else {
                    self.engine.unify(&target_ty, &value_ty, *span)
                };
                if let Err(diag) = assigned {
                    self.diagnostics.push(diag);
                }
                // Enforce immutability: only `let mut` variables can be
                // reassigned. This is an ERROR (E0302), matching CLAUDE.md and
                // `kryos explain E0302` - it was previously only a warning, so
                // immutability was silently unenforced (backlog #113).
                //
                // NOTE: this checks only a BARE-identifier reassignment
                // (`x = v`). Field/index mutation through an immutable binding
                // (`let p = Point{..}; p.x = 9`, or a struct-typed PARAMETER's
                // `self.field = v`) is DELIBERATELY allowed -- it is the
                // established, conformance-tested Kryos contract (gotcha #23,
                // conf_ownership `mutate_pair`), and every impl method mutating
                // `self.field` relies on it. (docs/19 §7.4 claims the opposite;
                // that line is aspirational and contradicted by the language's
                // own tests -- do NOT extend E0302 to compound targets.)
                if let Expr::Identifier { name, .. } = target {
                    if !self.env.is_mutable(name) {
                        self.diagnostics.push(
                            Diagnostic::error(format!(
                                "assignment to immutable variable `{name}`"
                            ))
                            .with_label(*span, "help: consider declaring with `let mut`")
                            .with_code(kryos_errors::codes::E0302),
                        );
                    }
                }
            }
            Stmt::Return { value, span } => {
                // Bidirectional inference for `return <lambda>`: a closure
                // literal returned from a function whose declared return type
                // is `fn(A) -> B` infers its un-annotated params/return from
                // that declaration, exactly like a lambda passed to a typed
                // call param (the FnCall arg path). Without this, `fn mk() ->
                // fn(f64) -> f64 { return |x| x * x }` failed E0100 (`x` only
                // inferred from typed expressions inside the body). Seeding
                // lambda_expected_types also records the resolved params in
                // resolved_lambda_params, so MIR types the closure params too
                // (no silent i64 erasure).
                if let Some(Expr::Lambda {
                    params: lparams,
                    span: lspan,
                    ..
                }) = value.as_ref()
                {
                    if let Some(ref expected) = self.current_return_type {
                        let resolved_ret = self.engine.resolve(expected);
                        if let Type::Function { params: eps, ret: er, .. } = &resolved_ret {
                            if eps.len() == lparams.len() {
                                self.lambda_expected_types
                                    .insert(*lspan, (eps.clone(), (**er).clone()));
                            }
                        }
                    }
                }
                let ret_slot = self.current_return_type.clone();
                let ret_ty = match (value.as_ref(), ret_slot.as_ref()) {
                    (Some(v), Some(slot)) => self.infer_expr_in(v, slot),
                    (Some(v), None) => self.infer_expr(v),
                    _ => Type::Void,
                };

                if let (Some(expected), Some(v)) = (self.current_return_type.clone(), value.as_ref()) {
                    self.flow_lit(&expected, v.span());
                }
                // LEDGER item 6: the store into the declared return slot.
                if let (Some(expected), false) = (self.current_return_type.clone(), self.any_ret_exempt) {
                    self.note_any_store(&expected, &ret_ty, *span, AnyStore::Ret);
                }
                if let Some(expected) = self.current_return_type.clone() {
                    let unified = if self.lambda_depth > 0 {
                        self.unify_no_dyn(&expected, &ret_ty, *span)
                    } else {
                        self.engine.unify(&expected, &ret_ty, *span)
                    };
                    if let Err(mut diag) = unified {
                        // Enhance error message with function context.
                        if let Some(ref fn_name) = self.current_function_name {
                            let msg = format!(
                                "function `{fn_name}` declared to return `{expected}`, but body evaluates to `{ret_ty}`"
                            );
                            diag = Diagnostic::error(msg)
                                .with_code(kryos_errors::codes::E0100)
                                .with_label(
                                    *span,
                                    format!("expected `{expected}`, found `{ret_ty}`"),
                                );
                        }
                        self.diagnostics.push(diag);
                    }
                }
            }
            Stmt::If {
                condition,
                then_block,
                elif_clauses,
                else_block,
                span,
            } => {
                let cond_ty = self.infer_expr(condition);
                if let Err(diag) = self.engine.unify(&Type::Bool, &cond_ty, *span) {
                    self.diagnostics.push(diag);
                }
                self.env.push_scope();
                self.check_block(then_block);
                self.env.pop_scope();
                for (elif_cond, elif_block) in elif_clauses {
                    let elif_ty = self.infer_expr(elif_cond);
                    if let Err(diag) = self.engine.unify(&Type::Bool, &elif_ty, *span) {
                        self.diagnostics.push(diag);
                    }
                    self.env.push_scope();
                    self.check_block(elif_block);
                    self.env.pop_scope();
                }
                if let Some(else_blk) = else_block {
                    self.env.push_scope();
                    self.check_block(else_blk);
                    self.env.pop_scope();
                }
            }
            Stmt::While {
                condition,
                body,
                span,
            } => {
                let cond_ty = self.infer_expr(condition);
                if let Err(diag) = self.engine.unify(&Type::Bool, &cond_ty, *span) {
                    self.diagnostics.push(diag);
                }
                if let Some(f) = self.current_function_name.clone() {
                    self.sh_loops.push((f, body.span));
                }
                self.env.push_scope();
                self.check_block(body);
                self.env.pop_scope();
            }
            Stmt::For {
                pattern,
                iterable,
                body,
                parallel,
                ..
            } => {
                // G4 round 30: `parallel for i in range(a, b)` runs its body on
                // worker threads over snapshots of the captured variables (like
                // `spawn`), so a write to an outer variable was silently lost.
                let threaded = *parallel
                    && matches!(iterable, Expr::FnCall { callee, args, .. }
                        if args.len() == 2
                            && matches!(callee.as_ref(), Expr::Identifier { name, .. } if name == "range"));
                // Infer the iterable type and determine element type.
                if matches!(iterable, Expr::RangeExpr { .. }) {
                    self.for_range_spans.insert(iterable.span());
                }
                let raw_iter_ty = self.infer_expr(iterable);
                if Self::is_exportable_expr(iterable) {
                    self.exported_expr_types.push((
                        iterable.span(),
                        raw_iter_ty.clone(),
                        self.generic_scope_depth > 0,
                    ));
                }
                self.note_any_operand(&raw_iter_ty, iterable.span(), "the iterable of a `for` loop");
                let iter_ty = self.engine.resolve(&raw_iter_ty);
                let elem_ty = match &iter_ty {
                    Type::Array { element, .. } => *element.clone(),
                    // `range(a,b)` returns `[i64]`; a bare `a..b` infers to the
                    // `Range` struct. Both are special-cased in MIR lowering to a
                    // counter loop with an i64 element.
                    // A u64 range (`s..e` with a u64 bound) iterates u64 values, unsigned.
                    Type::Struct { name, generics } if name == "Range" => {
                        match generics.first().map(|g| self.engine.resolve(g)) {
                            Some(Type::U64) => Type::U64,
                            _ => Type::I64,
                        }
                    }
                    // Unresolved (still-generic) iterables are left permissive so
                    // we never reject legitimately-inferred code -- default the
                    // element to i64 so ordinary uses in the body still check.
                    Type::Var(_) if self.is_rigid_var(&iter_ty) => {
                        self.rigid_container_diag(&iter_ty, iterable.span(), "iterate over");
                        Type::Error
                    }
                    // Not known yet (an un-annotated lambda parameter): only an
                    // array iterates, so bind it to one. Defaulting the element
                    // to i64 left a later non-array binding unchecked.
                    Type::Var(_) => {
                        let e = self.engine.fresh_var();
                        let arr = Type::Array { element: Box::new(e.clone()), size: None };
                        if let Err(diag) = self.engine.unify(&raw_iter_ty, &arr, iterable.span()) {
                            self.diagnostics.push(diag);
                        }
                        e
                    }
                    // An already-errored iterable (e.g. `[dyn Trait]`, rejected by
                    // `reject_dyn_in_container` with E0110) must propagate the
                    // poison as the element type too, NOT default to i64: defaulting
                    // to i64 here doesn't avoid a second diagnostic, it just delays
                    // it to the first method/field use inside the loop body, which
                    // then reports a confusing, unrelated "no method `foo` found for
                    // type `i64`" alongside the real E0110 -- the original error
                    // already told the user everything they need to know.
                    Type::Error => Type::Error,
                    // Every other concrete type (str, map, set, scalars, tuples,
                    // non-Range structs/enums, ...) is NOT iterable by the array
                    // desugar: it read the value's bytes as an array header and
                    // SEGFAULTED at runtime (e.g. `for c in some_string`). Reject
                    // at type-check with an actionable message instead of crashing.
                    other => {
                        self.error(
                            format!(
                                "cannot iterate over a value of type `{other}`; \
                                 `for x in ...` requires an array `[T]` or a range. \
                                 To iterate a string, split it into an array first \
                                 (e.g. `split(s, \" \")`, `split_lines(s)`) or index \
                                 characters with `substr(s, i, i + 1)`. \
                                 To iterate a map, loop over `keys(m)`."
                            ),
                            iterable.span(),
                        );
                        Type::I64
                    }
                };

                self.env.push_scope();

                // Bind the loop pattern into scope. Was Ident-only, so
                // `for (a, b) in pairs` left a/b undefined (E0102); route
                // through bind_pattern to destructure tuples/structs/enums.
                self.bind_pattern(pattern, &elem_ty);

                if threaded {
                    self.parallel_for_depths.push(self.env.depth() - 1);
                }
                if let Some(f) = self.current_function_name.clone() {
                    if threaded {
                        self.sh_multi.insert((body.span.file_id, body.span.start));
                        self.sh_threads.push((f, body.span, self.env.depth() - 1));
                    } else {
                        self.sh_loops.push((f, body.span));
                    }
                }
                self.check_block(body);
                if threaded {
                    self.parallel_for_depths.pop();
                }
                self.env.pop_scope();
            }
            Stmt::Expr { expr, span } => {
                // LEDGER item 42, second half. A `comptime` block in STATEMENT
                // position is meaningless and silently so: `comptime` is not a
                // compile-time evaluator, MIR lowering keeps only the block's
                // VALUE, and in statement position that value is discarded --
                // so the whole block evaporates. Measured 2026-08-14:
                // `comptime { println("INSIDE") }` emits NO println into MIR at
                // all; only the surrounding code survives. The user sees nothing
                // and reasonably concludes the block did not run. It did not,
                // but nothing said so.
                //
                // The value form (`let x = comptime { 6 * 7 }`) is the supported
                // shape and is unaffected; it is what all 9 real uses in this
                // repo do.
                if matches!(expr, Expr::ComptimeBlock { .. }) {
                    self.error_with_code(
                        "a `comptime` block in statement position does nothing -- `comptime` is not a compile-time evaluator yet, so only its VALUE is kept and here that value is discarded, silently dropping the whole block (measured: a `println` inside one never reaches codegen). Bind it (`let x = comptime { .. }`) or remove the `comptime` keyword to run the body normally",
                        *span,
                        kryos_errors::codes::E0110,
                    );
                }
                let is_tail = self.fn_tail_stmts.contains(&(stmt as *const Stmt as usize));
                let ty = match (is_tail, self.current_return_type.clone()) {
                    (true, Some(slot)) => self.infer_expr_in(expr, &slot),
                    _ => self.infer_expr(expr),
                };
                // LEDGER item 6: the tail statement of a fn / method / handler
                // body is its implicit return value, which nothing unifies with
                // the declared return type.
                if self.fn_tail_stmts.contains(&(stmt as *const Stmt as usize)) {
                    if let Some(ret) = self.current_return_type.clone() {
                        self.flow_lit(&ret, expr.span());
                        self.check_implicit_return(&ret, &ty, expr.span());
                    }
                }
                if self.fn_tail_stmts.contains(&(stmt as *const Stmt as usize)) && !self.any_ret_exempt {
                    if let Some(ret) = self.current_return_type.clone() {
                        self.note_any_store(&ret, &ty, expr.span(), AnyStore::Ret);
                    }
                }
                // must-use lint (W0400): discarding a `Tracked<T>` value as a
                // statement silently drops its provenance/lineage chain. The
                // tracked stdlib fns are functional (each returns a NEW Tracked),
                // so ignoring the result loses the audit trail. A non-void fn must
                // `return`, so a bare `Stmt::Expr` of Tracked type is always a real
                // discard, never an implicit return. `tracked_discard(t, reason)`
                // is the explicit opt-out (it returns the inner, non-Tracked value).
                //
                // Known limitation: keyed on the struct NAME only (Type::Struct has no
                // module origin), so a user struct literally named `Tracked` would also
                // trip this. Acceptable for v1 -- the name is distinctive and this is a
                // warning, not an error. A module-origin guard is the proper fix later.
                if matches!(&ty, Type::Struct { name, .. } if name == "Tracked") {
                    self.diagnostics.push(
                        Diagnostic::warning(
                            "tracked value is discarded; its provenance/lineage is lost. \
                             Use the value, or call `tracked_discard(t, reason)` to drop it explicitly.",
                        )
                        .with_label(*span, "tracked value dropped here")
                        .with_code(kryos_errors::codes::W0400),
                    );
                }
            }
            Stmt::Throw { expr, .. } => {
                let ty = self.infer_expr(expr);
                let resolved = self.engine.resolve(&ty);
                // The thrown value is stringified at the throw site and `catch`
                // always binds a `str`. Codegen only stringifies str/bool/char/
                // int/float; an aggregate (struct/enum/array/map/set/tuple/option/
                // result/fn) was coerced to a raw pointer and concatenated as
                // GARBAGE. Reject those so a rich error type fails at compile time
                // rather than producing a corrupt catch value at runtime.
                if matches!(
                    resolved,
                    Type::Struct { .. }
                        | Type::Enum { .. }
                        | Type::Array { .. }
                        | Type::Tuple { .. }
                        | Type::Map { .. }
                        | Type::Set { .. }
                        | Type::Option { .. }
                        | Type::Result { .. }
                        | Type::Function { .. }
                ) {
                    self.error(
                        format!(
                            "cannot throw a value of type `{resolved}`: the thrown value is stringified and `catch` binds a `str`, but this type has no string form -- build an error string first (e.g. `throw \"...\" + to_string(x)`)"
                        ),
                        expr.span(),
                    );
                }
            }
            Stmt::TryCatch {
                try_block,
                catch_name,
                catch_block,
                ..
            } => {
                self.env.push_scope();
                self.check_block(try_block);
                self.env.pop_scope();
                self.env.push_scope();
                if catch_name == "self" {
                    // G4 round 2: `catch self { .. }` rebound the receiver.
                    self.error(
                        "`self` cannot be rebound by a `catch` binding; bind the error to another name".to_string(),
                        catch_block.span,
                    );
                }
                self.env.define_var(catch_name.clone(), Type::Str);
                self.check_block(catch_block);
                self.env.pop_scope();
            }
            Stmt::Spawn { expr, .. } => {
                if let Some(f) = self.current_function_name.clone() {
                    self.sh_threads.push((f, expr.span(), self.env.depth()));
                }
                let spawned = self.infer_expr(expr);
                // LEDGER root R4. `spawn <lambda>` RUNS the lambda body on
                // the new thread (MIR `lower_spawn` Case 3), but inferring the
                // literal only yields a closure VALUE whose row was never
                // charged to the enclosing frame, so a `deny!` around the
                // spawn judged nothing. Charge the body's row here, from the
                // literal's own type. (A spawned call or block is charged by
                // the ordinary call/block path.)
                if matches!(expr, Expr::Lambda { .. }) {
                    if let Type::Function { caps, .. } = self.engine.resolve(&spawned) {
                        self.accumulate_caps(&caps);
                    }
                }
            }
            // LEDGER root R4. Every select arm is an ordinary block: its
            // channel expression is inferred, its binder is in scope in its
            // body, and the body goes through `check_block` like any other, so
            // rows, `deny!` verdicts and every nested construct are judged by
            // the one code path. The timeout duration and body likewise. MIR
            // lowers the binder as an `i64` (the channel carries i64-shaped
            // values: `chan()` is `i64`), so that is the type it gets here.
            Stmt::Select {
                branches, timeout, ..
            } => {
                for branch in branches {
                    self.infer_expr(&branch.channel);
                    self.env.push_scope();
                    self.env.define_var(branch.pattern.clone(), Type::I64);
                    self.check_block(&branch.body);
                    self.env.pop_scope();
                }
                if let Some(t) = timeout {
                    self.infer_expr(&t.duration_ms);
                    self.env.push_scope();
                    self.check_block(&t.body);
                    self.env.pop_scope();
                }
            }
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
            // deny!(...) { body } is a compile-time capability-narrowing wrapper;
            // for type-checking it is just a scoped block of statements.
            Stmt::DenyBlock { denied, body, span } => {
                // STAGE 2 ENFORCEMENT. `deny!(fs:read) { .. }` narrows authority
                // for its body, and until now the type checker treated it as an
                // ordinary scoped block -- rows were INFERRED for the body and
                // then thrown away, because stage 1 computed and reported but
                // never emitted a diagnostic (`dump_fn_effects_report` has no
                // caller anywhere in the tree).
                //
                // Checking it HERE, on the accumulated row, is what the
                // shape-directed checker in `kryos-capabilities` could never do:
                // the row is charged from the CALLEE'S OWN TYPE at every call
                // site, so a callee reached through a tuple element, an
                // accessor-call receiver, an `if`/`match` receiver, a `&`/`*`
                // indirection or a struct field is charged identically to a
                // direct call. There is no expression shape to enumerate and
                // therefore no shape to miss.
                self.env.push_scope();
                self.cap_accum_stack.push(crate::ty::CapRow::empty());
                self.check_block(body);
                let body_caps = self
                    .cap_accum_stack
                    .pop()
                    .unwrap_or_else(crate::ty::CapRow::empty);
                let resolved = self.engine.resolve_cap_row(&body_caps);

                // Lattice-aware, per `CapBits::contains_bits`' own warning: a
                // raw bit test would let a declared coarse `io` slip past a
                // denied `fs:read`. `denied_caps_used` routes both sides
                // through `Capability`.
                //
                // This is the verdict on what the row holds RIGHT NOW. A var in
                // the row that nothing has bound yet is not "no authority": it
                // is a callee declared below, a field `main` fills later, the
                // parameter row a caller supplies (LEDGER root R3). The raw row
                // is filed and judged again once the whole module is checked
                // (`settle_denies`), where it is also re-instantiated at every
                // reference to the declaration that holds the block.
                for d in crate::ty::denied_caps_used(denied, resolved.concrete_bits()) {
                    self.denies_reported.insert((*span, d.clone()));
                    self.error(
                        format!("capability `{d}` is denied in this block, but the block uses it"),
                        *span,
                    );
                }
                self.engine.record_deny_obligation(denied, &body_caps, *span);

                // The body's authority still HAPPENED -- propagate it outward so
                // an enclosing function's own row stays honest.
                self.accumulate_caps(&body_caps);
                self.env.pop_scope();
            }
        }
    }

    // ── Pattern binding ──────────────────────────────────────────────

    /// Bind variables introduced by a pattern into the current scope.
    ///
    /// For example, `Option::Some(val)` binds `val` to a fresh type variable.
    /// `Ident` patterns bind the name to the subject type.
    /// Wildcards and literals bind nothing.
    ///
    /// `outer_mut` is true when the binding site (`let mut (...)` /
    /// match arm under a `mut` binding) declared the whole pattern
    /// mutable.  Per-element `mut` inside the pattern
    /// (`let (mut a, b) = ...`) is also honored - the binding is
    /// mutable if either source says so.
    /// In a MATCH ARM, a bare CAPITALIZED identifier is a variant TAG test
    /// (`Red`, `Some`), not a binding -- Kryos bindings are lowercase by
    /// convention (as in Rust). If the subject is a known enum/Option/Result
    /// and the capitalized name is NOT one of its variants, it is a typo
    /// (`Bluee`) that `bind_pattern` would otherwise silently accept as a
    /// catch-all binding -- masking the intended arm and making the match
    /// spuriously exhaustive. Report it with a did-you-mean, matching the
    /// qualified-variant and struct-field-typo diagnostics. Recurses into
    /// or-pattern alternatives (`Red | Bluee`) and tuple elements so a typo in
    /// any position is caught; lowercase idents (real bindings) are untouched.
    fn check_arm_variant_typo(&mut self, pattern: &Pattern, subject_ty: &Type) {
        match pattern {
            Pattern::Ident { name, span, .. } => {
                if name == "_" || !name.chars().next().is_some_and(|c| c.is_uppercase()) {
                    return;
                }
                let resolved = self.engine.resolve(subject_ty);
                let (variants, ty_label) = match &resolved {
                    Type::Enum { name: en, .. } => match self.env.lookup_enum(en) {
                        Some(d) => (
                            d.variants.iter().map(|(v, _)| v.clone()).collect::<Vec<_>>(),
                            format!(" on type `{en}`"),
                        ),
                        None => return,
                    },
                    Type::Option { .. } => {
                        (vec!["Some".to_string(), "None".to_string()], " on `Option`".to_string())
                    }
                    Type::Result { .. } => {
                        (vec!["Ok".to_string(), "Err".to_string()], " on `Result`".to_string())
                    }
                    _ => return,
                };
                if !variants.iter().any(|v| v == name) {
                    // Distinguish a TYPO from an intentional capitalized catch-
                    // all binding. A typo is CLOSE (small edit distance) to a
                    // real variant; report only then. A capitalized ident far
                    // from every variant -- or one that names a real
                    // struct/enum (a binding named after a type, as some
                    // examples do) -- is an intentional binding, so leave it to
                    // `bind_pattern`. Without this guard a legitimate catch-all
                    // like `Rect => ..` on a `Shape` value (variants Circle /
                    // Rectangle) was wrongly rejected.
                    let suggestion =
                        crate::suggest::closest_match(name, variants.iter().map(|s| s.as_str()));
                    let is_known_type =
                        self.env.lookup_struct(name).is_some() || self.env.lookup_enum(name).is_some();
                    if let Some(s) = suggestion {
                        if !is_known_type {
                            self.error_with_code(
                                format!("unknown variant `{name}`{ty_label}"),
                                *span,
                                kryos_errors::codes::E0102,
                            );
                            if let Some(diag) = self.diagnostics.last_mut() {
                                diag.notes.push(format!("did you mean `{s}`?"));
                            }
                        }
                    }
                }
            }
            Pattern::Or { patterns, .. } => {
                for alt in patterns {
                    self.check_arm_variant_typo(alt, subject_ty);
                }
            }
            Pattern::Tuple { elements, .. } => {
                let resolved = self.engine.resolve(subject_ty);
                if let Type::Tuple { elements: ts } = &resolved {
                    for (i, elem) in elements.iter().enumerate() {
                        if let Some(et) = ts.get(i) {
                            self.check_arm_variant_typo(elem, et);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // LEDGER item 48 (reopened from 40c): the unbindable-generic check (see
    // `type_mentions_var`'s doc comment) previously only fired for a bare
    // `let x = generic_fn(..)` binding -- it never walked a destructuring
    // pattern, so `let (a, n) = (to_array(Ok("hi-there")), 5)` passed
    // `kryos check` clean and still printed a raw pointer at runtime on both
    // backends (live repro, item 48). This walks the PATTERN and its VALUE
    // in lockstep, matching each Tuple-pattern element positionally against
    // its TupleLiteral element and each Struct-pattern field by name against
    // its StructLiteral field, recursing through arbitrary nesting depth
    // (`let ((a, b), c) = ((to_array(..), 1), 2)`). Only literal-shaped
    // values are walked -- a destructured variable or a call that itself
    // RETURNS a tuple/struct (`let (a, b) = get_pair()`) has no per-element
    // AST node to check here at all: `get_pair`'s own return type is already
    // a concrete, fully-formed tuple type by the time it reaches this `let`,
    // not a fresh unbound generic var, so there is nothing unbindable to
    // find by walking further.
    fn check_unbindable_generic_binding(&mut self, pattern: Option<&Pattern>, value: Option<&Expr>) {
        let Some(value) = value else { return };
        match pattern {
            // No pattern at all, or a leaf identifier/wildcard inside one:
            // this whole `value` binds to ONE name (or is discarded), so any
            // FnCall reachable through purely-INFERRED aggregate literals
            // (array/tuple -- neither has a per-slot DECLARED type to
            // unify a generic's return against, unlike a struct literal's
            // named, declared field types) is exactly as unbindable as the
            // bare `let x = call(..)` case. Probed live: `let arr =
            // [to_array(Ok("hi-there"))]` (item 48 adjacent shape) passed
            // `check` clean and printed a raw pointer at `arr[0][0]`
            // pre-fix; recursing into ArrayLiteral/TupleLiteral elements
            // here closes that gap. A StructLiteral is deliberately NOT
            // recursed into from this arm -- its field values ARE
            // externally constrained by the struct's declared field types
            // (`let h = Holder { a: to_array(..), .. }` binds `T` soundly
            // via ordinary field unification and is proven correct at
            // runtime by the `s4`-shaped probe below), so walking in here
            // would be a false-positive rejection of sound code.
            None | Some(Pattern::Ident { .. }) | Some(Pattern::Wildcard { .. }) => {
                self.report_unbindable_generic_call(value);
                match value {
                    Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
                        for elem in elements {
                            self.check_unbindable_generic_binding(None, Some(elem));
                        }
                    }
                    _ => {}
                }
            }
            Some(Pattern::Tuple { elements: pats, .. }) => {
                if let Expr::TupleLiteral { elements: vals, .. } = value {
                    for (p, v) in pats.iter().zip(vals.iter()) {
                        self.check_unbindable_generic_binding(Some(p), Some(v));
                    }
                }
                // A non-literal tuple-typed value (a variable, or a call
                // returning a tuple) has no per-element AST to walk -- see
                // the doc comment above.
            }
            Some(Pattern::Struct { name: pat_name, fields: pat_fields, span: pat_span }) => {
                self.check_opaque_access(pat_name, "a destructuring pattern", *pat_span);
                self.check_actor_private(pat_name, "its state (a destructuring pattern)", false, *pat_span);
                // Reachable only NESTED inside a tuple pattern (`let
                // (Holder { a, n }, x) = (Holder { .. }, 9)`) -- a
                // top-level `let Name { .. } = ..` does not parse as a
                // struct pattern at all (`parse_let` only recognizes a
                // leading `(` for destructuring). Unlike the StructLiteral
                // case above, this DOES need walking: `bind_pattern_with_mut`'s
                // own `Pattern::Struct` arm binds each field through a
                // brand-new `fresh_var()`, never linked back to the
                // struct's actual declared field type -- so the
                // externally-constrained argument above does NOT apply
                // here. Probed live (ground truth, with this arm
                // temporarily disabled): `let (Holder { a, n }, x) =
                // (Holder { a: to_array(Ok("hi-there")), n: 5 }, 9)`
                // passed `check` clean and then PANICKED at runtime
                // ("array is null") -- a real, reachable crash from the
                // exact same root cause, not a hypothetical.
                if let Expr::StructLiteral { fields: val_fields, .. } = value {
                    for (fname, ppat) in pat_fields {
                        if let Some((_, vexpr)) = val_fields.iter().find(|(n, _)| n == fname) {
                            self.check_unbindable_generic_binding(Some(ppat), Some(vexpr));
                        }
                    }
                }
            }
            // `let` bindings are always irrefutable, so Or/Enum/Literal
            // patterns never appear here (those are match-arm-only) -- no-op
            // defensively rather than panicking on an unreachable shape.
            Some(Pattern::Or { .. }) | Some(Pattern::Enum { .. }) | Some(Pattern::Literal { .. }) => {}
        }
    }

    /// Remember each call-site var of a generic parameter that appears only in
    /// the callee's return type (see `unbindable_calls`).
    fn track_unbindable_generics(
        &mut self,
        sig: &FunctionSig,
        var_map: &std::collections::HashMap<u32, u32>,
        key: Span,
    ) {
        for gid in &sig.generic_var_ids {
            if type_mentions_var(&sig.ret, *gid)
                && !sig.params.iter().any(|(_, pty)| type_mentions_var(pty, *gid))
            {
                if let Some(new_id) = var_map.get(gid) {
                    self.unbindable_calls.push((
                        key,
                        sig.name.clone(),
                        *new_id,
                        self.generic_scope_depth > 0,
                    ));
                }
            }
        }
    }

    /// End-of-check: a call whose return-only generic parameter was never
    /// bound by ANY context (not an annotation, not a typed parameter it was
    /// passed to) is rejected with the same E0110 the `let`-binding form gets.
    fn report_unbound_generic_calls(&mut self) {
        let calls = std::mem::take(&mut self.unbindable_calls);
        let mut seen: std::collections::HashSet<Span> = std::collections::HashSet::new();
        for (key, name, var, in_generic) in calls {
            if in_generic
                || !self.call_callee_spans.contains(&key)
                || self.unbindable_reported.contains(&key)
                || !seen.insert(key)
            {
                continue;
            }
            if !matches!(self.engine.resolve(&Type::Var(var)), Type::Var(_)) {
                continue;
            }
            self.error_with_code(
                format!(
                    "cannot infer the generic type parameter of `{name}(..)` from this call -- `{name}`'s generic type does not appear in any of its parameter types, so no argument can ever bind it, and nothing around this call (an annotation, or a typed parameter it is passed to) does either. Left unbound the element type is lost and a `str` prints as a raw pointer instead of text. Bind the result to an annotated `let`, e.g. `let x: [str] = {name}(..)`, and use `x`"
                ),
                key,
                kryos_errors::codes::E0110,
            );
        }
    }

    /// If `value` is a direct call to a free function whose own generic type
    /// parameter never appears in its own parameter list (so it can never be
    /// inferred from any argument, ever -- see `type_mentions_var`), emit
    /// E0110 at the call's own span. Shared by the bare-`let` and
    /// destructuring-pattern paths above.
    ///
    /// BOTH spellings of a call to a module-level function reach here: the
    /// unqualified `to_array(..)` (`Expr::FnCall` over an `Identifier`) and the
    /// module-qualified `result::to_array(..)` (`Expr::StaticMethodCall`).
    /// Covering only the first was a real hole: until item 50 made the
    /// qualified spelling monomorphize at all, an unbindable qualified call
    /// died as a LINK failure, so this check never had to see it; once it
    /// links, `let a = result::to_array(Ok("hi-there"))` passes `check` clean
    /// and prints a raw pointer at runtime -- item 48's exact silent-wrong-
    /// answer class, through a call shape item 48 never covered. Measured live
    /// on both backends before this arm existed. See LEDGER item 50.
    fn report_unbindable_generic_call(&mut self, value: &Expr) {
        // Resolve the call to a module-level function NAME, whichever spelling
        // was used. A `Type::method(..)` static call is deliberately NOT
        // resolved here: `type_name` naming a known struct, enum, or trait
        // means `method` belongs to that type, not to the module namespace,
        // and its signature is not what `lookup_function(method)` would
        // return. Erring toward NOT reporting is the safe direction for a
        // name collision here -- a missed diagnostic on an exotic shape beats
        // rejecting sound code.
        let (callee_name, span, key_span) = match value {
            Expr::FnCall { callee, span, .. } => match callee.as_ref() {
                Expr::Identifier { name, span: cspan } => (name, span, *cspan),
                _ => return,
            },
            Expr::StaticMethodCall {
                type_name,
                method,
                span,
                ..
            } => {
                if self.env.lookup_struct(type_name).is_some()
                    || self.env.lookup_enum(type_name).is_some()
                    || self.env.lookup_trait(type_name).is_some()
                {
                    return;
                }
                (method, span, *span)
            }
            _ => return,
        };
        let unbindable = self.env.lookup_function(callee_name).is_some_and(|sig| {
            !sig.generic_var_ids.is_empty()
                && sig.generic_var_ids.iter().any(|gid| {
                    type_mentions_var(&sig.ret, *gid)
                        && !sig.params.iter().any(|(_, pty)| type_mentions_var(pty, *gid))
                })
        });
        if unbindable {
            self.unbindable_reported.insert(key_span);
            self.error_with_code(
                format!(
                    "cannot infer the generic type parameter of `{callee_name}(..)` from this unannotated binding -- `{callee_name}`'s generic type does not appear in any of its parameter types, so it can never be inferred from an argument here or at any call site. Left unannotated this would silently default to the raw erased representation at runtime (e.g. printing a pointer instead of a string). Add an explicit type annotation on the binding, e.g. `let x: [str] = {callee_name}(..)`"
                ),
                *span,
                kryos_errors::codes::E0110,
            );
        }
    }

    /// C04(2) / G4-V6: an actor's state is private to its own handlers. A
    /// field access, or a struct pattern naming the actor, anywhere else (free
    /// functions, other actors, a user `impl`/trait block on the actor type)
    /// read the actor's memory from outside its mailbox and crashed at run time.
    /// Inside a handler only `self.<field>` is allowed: another instance of
    /// the same actor (`other.n`) is another mailbox's memory.
    fn check_actor_private(&mut self, name: &str, what: &str, via_self: bool, span: Span) {
        let own = via_self && self.current_actor_handler.as_deref() == Some(name);
        if self.actor_names.contains(name) && !own {
            self.error(
                format!("`{name}` is an actor: {what} is private to its handlers; send it a message instead"),
                span,
            );
        }
    }

    fn bind_pattern(&mut self, pattern: &Pattern, subject_ty: &Type) {
        let fresh_dup_scope = self.pattern_dup_seen.is_none();
        if fresh_dup_scope {
            self.pattern_dup_seen = Some(std::collections::HashMap::new());
        }
        self.bind_pattern_with_mut(pattern, subject_ty, false);
        if fresh_dup_scope {
            self.pattern_dup_seen = None;
        }
    }

    fn bind_pattern_with_mut(
        &mut self,
        pattern: &Pattern,
        subject_ty: &Type,
        outer_mut: bool,
    ) {
        // G4 round 23: a `dyn` value can only be bound whole. An enum / tuple /
        // `Some` / `Ok` pattern on it read the box as that shape (illegal
        // instruction, internal compiler error).
        if matches!(self.engine.resolve(subject_ty), Type::DynTrait { .. })
            && !matches!(pattern, Pattern::Wildcard { .. } | Pattern::Ident { .. })
        {
            self.error_with_code(
                format!(
                    "a `{}` value cannot be taken apart by a pattern; bind it to a name and call its trait methods",
                    self.engine.resolve(subject_ty)
                ),
                pattern.span(),
                kryos_errors::codes::E0100,
            );
            return;
        }
        match pattern {
            Pattern::Wildcard { .. } => {}
            Pattern::Literal { expr, span } => {
                // A match-arm integer literal is compared against the
                // scrutinee at the scrutinee's WIDTH, so an out-of-range
                // literal was silently truncated: `match x { 999 => .. }` on a
                // `u8` scrutinee truncated 999 to 231 and could fire the wrong
                // arm (231 == 231) while the source said 999. Range-check the
                // literal against the scrutinee type, exactly like a narrow
                // let/assign (E0111).
                self.check_int_literal_range(subject_ty, expr, *span);
            }
            Pattern::Ident {
                name,
                mutable,
                span,
            } => {
                // G4-V5: `self` names the receiver; a destructuring `let`, a
                // match arm or a `for` pattern rebinding it defeats the same
                // actor/deny! assumptions the bare `let self` check protects.
                if name == "self" {
                    self.error(
                        "`self` cannot be rebound by a pattern; bind the value to another name"
                            .to_string(),
                        *span,
                    );
                }
                // Duplicate-binding detection: record every GENUINE binding
                // in the top-level pattern's map and reject a repeat
                // (`let (a, a) = ..`, `P(x, x) => ..`) -- the last duplicate
                // silently won. A bare ident that names a VARIANT of the
                // subject's enum type is a tag TEST, not a binding
                // (`(Red, Red)` is legal), so it is excluded; an UNRESOLVED
                // subject (struct-pattern fields bind through fresh vars)
                // can't be ruled out as a variant test, so it is skipped
                // rather than risk rejecting valid code.
                if self.pattern_dup_seen.is_some() {
                    let resolved = self.engine.resolve(subject_ty);
                    let skip = match &resolved {
                        Type::Enum { name: en, .. } => self
                            .env
                            .lookup_enum(en)
                            .map(|d| d.variants.iter().any(|(v, _)| v == name))
                            .unwrap_or(false),
                        Type::Option { .. } => name == "Some" || name == "None",
                        Type::Result { .. } => name == "Ok" || name == "Err",
                        Type::Var(_) => true,
                        _ => false,
                    };
                    let dup = if skip {
                        false
                    } else if let Some(seen) = self.pattern_dup_seen.as_mut() {
                        seen.insert(name.clone(), *span).is_some()
                    } else {
                        false
                    };
                    if dup {
                        self.error(
                            format!(
                                "identifier `{name}` is bound more than once in the same pattern"
                            ),
                            *span,
                        );
                    }
                }
                if outer_mut || *mutable {
                    self.env.define_var_mut(name.clone(), subject_ty.clone());
                } else {
                    self.env.define_var(name.clone(), subject_ty.clone());
                }
            }
            Pattern::Tuple { elements, span } => {
                // Resolve the subject type so we can extract element types.
                let resolved = self.engine.resolve(subject_ty);
                let elem_tys: Vec<Type> = if let Type::Tuple { elements: ts } = &resolved {
                    ts.clone()
                } else {
                    vec![]
                };
                // Arity check: a tuple pattern must bind EXACTLY as many
                // elements as the (concrete) tuple type has. Without this,
                // over-binding (`let (a,b,c) = (1,"x")`) passed the checker and
                // panicked at runtime with the internal array-OOB message, and
                // under-binding silently dropped the trailing elements. Only
                // fires when the subject is a concrete tuple (a fresh/unknown
                // type var is left to later unification).
                if matches!(resolved, Type::Var(_)) {
                    self.note_generic_req(&resolved, GenReqKind::Tuple(elements.len()), *span);
                }
                if let Type::Tuple { elements: ts } = &resolved {
                    if ts.len() != elements.len() {
                        self.error_with_code(
                            format!(
                                "tuple pattern binds {} element{} but the value is a {}-tuple",
                                elements.len(),
                                if elements.len() == 1 { "" } else { "s" },
                                ts.len()
                            ),
                            *span,
                            kryos_errors::codes::E0100,
                        );
                    }
                }
                for (i, elem) in elements.iter().enumerate() {
                    let elem_ty = elem_tys
                        .get(i)
                        .cloned()
                        .unwrap_or_else(|| self.engine.fresh_var());
                    self.bind_pattern_with_mut(elem, &elem_ty, outer_mut);
                }
            }
            Pattern::Struct { name, fields, span } => {
                self.check_opaque_access(name, "a destructuring pattern", *span);
                self.check_actor_private(name, "its state (a destructuring pattern)", false, *span);
                // G4 round 11: each field used to bind a fresh, unlinked type
                // variable: `let (H { s, n }, x) = (H { s: "abc", n: 5 }, 9)`
                // typed `n` and `s` as unknowns and read 0 for both. Bind each
                // field to the struct's declared (instantiated) field type.
                if let Some(def) = self.env.lookup_struct(name).cloned() {
                    let mut var_map = std::collections::HashMap::new();
                    let mut fresh_generics = Vec::with_capacity(def.generic_var_ids.len());
                    for &old_id in &def.generic_var_ids {
                        let fresh = self.engine.fresh_var();
                        if let Type::Var(new_id) = &fresh {
                            var_map.insert(old_id, *new_id);
                        }
                        fresh_generics.push(fresh);
                    }
                    let st = Type::Struct { name: name.clone(), generics: fresh_generics };
                    if let Err(diag) = self.unify_no_dyn(subject_ty, &st, *span) {
                        self.diagnostics.push(diag);
                    }
                    for (field_name, pat) in fields {
                        let fty = match def.fields.iter().find(|(n, _)| n == field_name) {
                            Some((_, t)) if var_map.is_empty() => t.clone(),
                            Some((_, t)) => self.engine.instantiate(t, &var_map),
                            None => {
                                self.error(format!("no field `{field_name}` on struct `{name}`"), *span);
                                self.engine.fresh_var()
                            }
                        };
                        self.bind_pattern_with_mut(pat, &fty, outer_mut);
                    }
                } else {
                    for (_field_name, pat) in fields {
                        let tv = self.engine.fresh_var();
                        self.bind_pattern_with_mut(pat, &tv, outer_mut);
                    }
                }
            }
            Pattern::Enum {
                name,
                variant,
                fields,
                span: enum_pat_span,
            } => {
                // Resolve the subject first so type variables don't slip through.
                let resolved_subject = self.engine.resolve(subject_ty);
                // A BARE `Result` / `Option` (written without type arguments in
                // a signature, field or annotation) erases its payload to i64:
                // binding `Ok(v)` out of one types `v` as `any`, so a `str`
                // payload printed as a raw pointer on both backends with no
                // diagnostic (CLAUDE.md gotcha 13). Where the argument-built
                // constructor carries its generics, the payload type is known;
                // a bare scrutinee carries none, so it cannot be known here.
                // Only the stdlib's own erased `any` API (see `is_stdlib_fn`) may
                // bind through one.
                if let Type::Enum { name: en, generics } = &resolved_subject {
                    let binds_payload = matches!(variant.as_str(), "Ok" | "Err" | "Some")
                        && fields.iter().any(|f| !matches!(f, Pattern::Wildcard { .. }));
                    if generics.is_empty()
                        && binds_payload
                        && (en == "Result" || en == "Option")
                        && !self
                            .current_function_name
                            .as_deref()
                            .is_some_and(is_stdlib_fn)
                        && self.env.lookup_enum(en).is_some_and(|e| {
                            e.generic_var_ids.is_empty()
                                && e.variants.iter().all(|(_, tys)| tys.iter().all(|t| *t == Type::Error))
                        })
                    {
                        let (ann, art) = if en == "Result" {
                            ("Result<T, E>", "a")
                        } else {
                            ("Option<T>", "an")
                        };
                        self.error_with_code(
                            format!(
                                "cannot bind the payload `{variant}(..)` of a bare `{en}` -- {art} `{en}` written without type arguments erases its payload type to i64, so a `str` (or any non-i64) payload would print as a raw pointer. Annotate the type with its parameters, e.g. `{ann}`, in the signature or binding this value comes from"
                            ),
                            *enum_pat_span,
                            kryos_errors::codes::E0110,
                        );
                    }
                }
                // Option<T> / Result<T,E> are DISTINCT Type variants from
                // Type::Enum - derive their payload types directly from the
                // generic arguments. Without this they fall to the enum-name
                // lookup below with name "", binding the payload to a fresh
                // ?Tn (so `Some(u) => u.field` failed to type-check).
                let field_types: Vec<Type> = match (&resolved_subject, variant.as_str()) {
                    (Type::Option { inner }, "Some") => vec![(**inner).clone()],
                    (Type::Option { .. }, "None") => vec![],
                    (Type::Result { ok, .. }, "Ok") => vec![(**ok).clone()],
                    (Type::Result { err, .. }, "Err") => vec![(**err).clone()],
                    // The constructor-built stdlib bridge enums (`Ok(x)` is an
                    // `Enum{Result,[T, E]}`, see `stdlib_bridge_generics`) carry
                    // the same payload types in their generics. Without this the
                    // payload of `match y { Ok(p) => .. }` on an unannotated
                    // `let y = Ok("v1")` bound to an untyped `any`, so `p` was
                    // never tied to `str` and the error slot was never tied to
                    // anything.
                    (Type::Enum { name: en, generics }, "Some")
                        if en == "Option" && generics.len() == 1 =>
                    {
                        vec![generics[0].clone()]
                    }
                    (Type::Enum { name: en, generics }, "Ok")
                        if en == "Result" && generics.len() == 2 =>
                    {
                        vec![generics[0].clone()]
                    }
                    (Type::Enum { name: en, generics }, "Err")
                        if en == "Result" && generics.len() == 2 =>
                    {
                        vec![generics[1].clone()]
                    }
                    // Cross-type mismatches. These previously fell to the enum
                    // fallback, found no user enum named Result/Option, and bound
                    // the payload to a fresh var with NO diagnostic. The `?`
                    // operator desugars to a `Result.Ok/Err` match, so applying
                    // `?` to an Option value hit exactly this silent hole (an
                    // Option matched against Result patterns -> type confusion).
                    (Type::Option { .. }, "Ok") | (Type::Option { .. }, "Err") => {
                        self.error(
                            format!(
                                "pattern `{variant}` matches a `Result`, but this value is an `Option` -- use `Some`/`None` (note: `?` desugars to a `Result` match, so it cannot be applied to an `Option`)"
                            ),
                            *enum_pat_span,
                        );
                        vec![]
                    }
                    (Type::Result { .. }, "Some") | (Type::Result { .. }, "None") => {
                        self.error(
                            format!(
                                "pattern `{variant}` matches an `Option`, but this value is a `Result` -- use `Ok`/`Err`"
                            ),
                            *enum_pat_span,
                        );
                        vec![]
                    }
                    _ => {
                        // An enum pattern against a CONCRETE non-enum subject
                        // is a type error, full stop. This previously fell to
                        // the lookup below, found nothing, and silently bound
                        // the payload to a fresh var -- so `parse_int(s)?`
                        // (`?` desugars to a Result match; parse_int returns
                        // a plain i64) type-checked with only a stray
                        // non-exhaustive-match WARNING, ran under the JIT, and
                        // crashed the AOT build with invalid LLVM IR
                        // (`extractvalue` on a scalar). Var/Never/Error stay
                        // exempt (inference in progress / diverging /
                        // already-reported), as do reference-like wrappers.
                        let subject_is_concrete_non_enum = matches!(
                            &resolved_subject,
                            Type::I8
                                | Type::I16
                                | Type::I32
                                | Type::I64
                                | Type::I128
                                | Type::U8
                                | Type::U16
                                | Type::U32
                                | Type::U64
                                | Type::U128
                                | Type::F32
                                | Type::F64
                                | Type::Bool
                                | Type::Char
                                | Type::Str
                                | Type::USize
                                | Type::ISize
                                | Type::Void
                                | Type::Array { .. }
                                | Type::Tuple { .. }
                                | Type::Map { .. }
                                | Type::Set { .. }
                                | Type::Struct { .. }
                                | Type::Function { .. }
                        );
                        if subject_is_concrete_non_enum {
                            let is_try_desugar = name == "Result"
                                && fields.iter().any(|f| {
                                    matches!(f, Pattern::Ident { name, .. }
                                        if name.starts_with("__kry_try_"))
                                });
                            if is_try_desugar {
                                self.error_with_code(
                                    format!(
                                        "`?` requires a `Result` value, but this expression has type `{resolved_subject}` -- only apply `?` to `Result`-returning calls (wrap fallible plain calls in try/catch instead)"
                                    ),
                                    *enum_pat_span,
                                    kryos_errors::codes::E0100,
                                );
                            } else {
                                let shown = if name.is_empty() {
                                    variant.clone()
                                } else {
                                    format!("{name}.{variant}")
                                };
                                self.error_with_code(
                                    format!(
                                        "pattern `{shown}` matches an enum variant, but this value has type `{resolved_subject}`"
                                    ),
                                    *enum_pat_span,
                                    kryos_errors::codes::E0100,
                                );
                            }
                            for pat in fields.iter() {
                                let fresh = self.engine.fresh_var();
                                self.bind_pattern_with_mut(pat, &fresh, outer_mut);
                            }
                            return;
                        }
                        // Bare (unqualified) variant patterns carry an empty
                        // enum name; resolve it from the matched subject type
                        // when it is an enum.
                        let resolved_name = if name.is_empty() {
                            match &resolved_subject {
                                Type::Enum { name: n, .. } => n.clone(),
                                _ => name.clone(),
                            }
                        } else {
                            name.clone()
                        };
                        // Look up the enum variant's field types by variant name.
                        if let Some(edef) = self.env.lookup_enum(&resolved_name).cloned() {
                            let raw_field_types: Vec<Type> = edef
                                .variants
                                .iter()
                                .find(|(v, _)| v == variant)
                                .map(|(_, tys)| tys.clone())
                                .unwrap_or_default();
                            // The declared field types reference the enum's
                            // SHARED generic_var_ids, allocated ONCE at
                            // `enum Foo<T> { .. }` declaration time. Binding
                            // the pattern payload straight from
                            // `raw_field_types` (as before) reused those
                            // shared var ids across EVERY match in the
                            // program: matching a `Maybe<i64>` local bound
                            // the shared var to i64 for good, so a later
                            // match on a `Maybe<str>` local unified its `str`
                            // payload against the same already-i64-bound var
                            // and was wrongly rejected (E0100). Mirror the
                            // fresh-per-use instantiation already used for
                            // enum-variant CONSTRUCTION (the MethodCall /
                            // StaticMethodCall variant-constructor arms
                            // above) and for generic methods/static fns
                            // (`instantiate_sig`): allocate fresh vars for
                            // THIS match, substitute them into the field
                            // types, then bind them to the scrutinee's
                            // already-known concrete type arguments (e.g.
                            // `mi: Maybe<i64>` resolves to
                            // `Type::Enum{generics: [i64]}`) via unify --
                            // never touching the shared declaration var ids.
                            if edef.generic_var_ids.is_empty() {
                                raw_field_types
                            } else {
                                let mut var_map = std::collections::HashMap::new();
                                let mut fresh_generics =
                                    Vec::with_capacity(edef.generic_var_ids.len());
                                for &old_id in &edef.generic_var_ids {
                                    let fresh = self.engine.fresh_var();
                                    if let Type::Var(new_id) = &fresh {
                                        var_map.insert(old_id, *new_id);
                                    }
                                    fresh_generics.push(fresh);
                                }
                                let instantiated: Vec<Type> = raw_field_types
                                    .iter()
                                    .map(|t| self.engine.instantiate(t, &var_map))
                                    .collect();
                                if let Type::Enum {
                                    generics: concrete, ..
                                } = &resolved_subject
                                {
                                    if concrete.len() == fresh_generics.len() {
                                        for (fresh, conc) in
                                            fresh_generics.iter().zip(concrete.iter())
                                        {
                                            let _ =
                                                self.engine.unify(fresh, conc, *enum_pat_span);
                                        }
                                    }
                                }
                                instantiated
                            }
                        } else {
                            vec![]
                        }
                    }
                };

                // Arity: an enum-variant pattern must bind exactly as many
                // sub-patterns as the variant has payload fields. Over-binding
                // (`Circle(x, y)` on `Circle(i64)`) previously read
                // uninitialized memory for the phantom fields (nondeterministic
                // garbage), and under-binding silently dropped fields. Only
                // enforced when the variant's arity is authoritatively known
                // (concrete Option/Result/Enum subject + resolved variant); a
                // still-unresolved subject is left to later unification.
                let expected_arity: Option<usize> = match (&resolved_subject, variant.as_str()) {
                    (Type::Option { .. }, "Some") => Some(1),
                    (Type::Option { .. }, "None") => Some(0),
                    (Type::Result { .. }, "Ok") | (Type::Result { .. }, "Err") => Some(1),
                    _ => {
                        let rname = if name.is_empty() {
                            match &resolved_subject {
                                Type::Enum { name: n, .. } => n.clone(),
                                _ => String::new(),
                            }
                        } else {
                            name.clone()
                        };
                        self.env.lookup_enum(&rname).and_then(|d| {
                            d.variants
                                .iter()
                                .find(|(v, _)| v == variant)
                                .map(|(_, tys)| tys.len())
                        })
                    }
                };
                if let Some(n) = expected_arity {
                    if n != fields.len() {
                        self.error_with_code(
                            format!(
                                "enum variant `{variant}` binds {} field{} but the variant has {}",
                                fields.len(),
                                if fields.len() == 1 { "" } else { "s" },
                                n
                            ),
                            *enum_pat_span,
                            kryos_errors::codes::E0100,
                        );
                    }
                }
                for (i, pat) in fields.iter().enumerate() {
                    let field_ty = field_types
                        .get(i)
                        .cloned()
                        .unwrap_or_else(|| self.engine.fresh_var());
                    self.bind_pattern_with_mut(pat, &field_ty, outer_mut);
                }
            }
            Pattern::Or { patterns, .. } => {
                // Or-pattern alternatives must be NON-BINDING (literals or bare
                // enum variants) -- CLAUDE.md gotcha #14. A binding alternative
                // was silently accepted and each alt overwrote the binding with
                // its OWN field type: `Num(x) | Label(x)` (i64 vs str) produced
                // type confusion, and `Pos(x) | Neg(y)` bound both names so the
                // non-matching path read an uninitialized value. Reject them.
                // A bare IDENT alternative parses as Pattern::Ident whether it
                // is a genuine binding (`x | y` -- illegal) or a nullary
                // variant tag test (`Red | Green` -- the documented legal
                // form). pattern_is_binding can't tell them apart without type
                // context, and classifying every Ident as binding rejected the
                // exact syntax this error's own message recommends. Resolve
                // the ident against the SUBJECT's type: a variant of its enum
                // (or Some/None/Ok/Err for Option/Result) is a tag test, not
                // a binding.
                let resolved_subject = self.engine.resolve(subject_ty);
                for alt in patterns.iter() {
                    let is_variant_test = if let Pattern::Ident { name, .. } = alt {
                        match &resolved_subject {
                            Type::Enum { name: en, .. } => self
                                .env
                                .lookup_enum(en)
                                .map(|d| d.variants.iter().any(|(v, _)| v == name))
                                .unwrap_or(false),
                            Type::Option { .. } => name == "Some" || name == "None",
                            Type::Result { .. } => name == "Ok" || name == "Err",
                            _ => false,
                        }
                    } else {
                        false
                    };
                    if !is_variant_test && pattern_is_binding(alt) {
                        self.error(
                            "or-pattern alternatives must be non-binding: use literals (`1 | 2`) or bare enum variants (`Red | Green`); a pattern that binds a variable is not allowed here because alternatives may bind different names or types"
                                .to_string(),
                            alt.span(),
                        );
                    } else if !matches!(
                        alt,
                        Pattern::Literal { .. } | Pattern::Ident { .. } | Pattern::Wildcard { .. }
                    ) && !matches!(alt, Pattern::Enum { fields, .. } if fields.is_empty())
                    {
                        // G4 round 13: a non-binding alternative with sub-patterns
                        // (`E.A(_) | E.C(_)`, `E.A(1) | E.C(2)`, `(1, _) | (_, 1)`,
                        // `Some(0) | None()`) was accepted and then never matched
                        // (a later arm ran instead), or crashed the backend.
                        self.error_with_code(
                            "or-pattern alternatives must be literals (`1 | 2`) or bare enum variants (`Red | Green`); an alternative with a payload, tuple or struct pattern is not supported -- write one arm per alternative".to_string(),
                            alt.span(),
                            kryos_errors::codes::E0110,
                        );
                    }
                }
                for pat in patterns {
                    self.bind_pattern_with_mut(pat, subject_ty, outer_mut);
                }
            }
        }
    }

    // (free-fn `pattern_is_binding` is defined at module scope below)

    // ── Expression type inference ────────────────────────────────────

    /// Infer the type of an expression.
    /// If `expr` is an integer literal (or negated literal) and `declared`
    /// resolves to a narrow integer type, reject values outside the type's
    /// range. Without this, `let x: u8 = 999` silently truncated to 231 - 
    /// silent data corruption at the source level. Explicit casts
    /// (`999 as u8`) keep their documented truncation semantics.
    fn check_int_literal_range(&mut self, declared: &Type, expr: &Expr, span: Span) {
        // The ranges `infer_expr` recorded cover every expression that was typed (tuples,
        // arrays, maps, payloads, `if` / `match` / block / arithmetic results included). A
        // pattern literal is never typed as an expression, so it is read directly.
        if self.ranges.contains_key(&expr.span()) || !kryos_ast::is_int_literal_like(expr) {
            self.flow_lit(declared, expr.span());
            return;
        }
        let slot = self.engine.resolve(declared);
        match expr {
            Expr::IntLiteral { value, .. } => {
                self.range_check_value_ex(&slot, *value as i128, Some(*value), span, false)
            }
            Expr::UnaryOp { op: UnOp::Neg, operand, .. } => {
                if let Expr::IntLiteral { value, .. } = operand.as_ref() {
                    self.range_check_value_ex(&slot, -((*value as u64) as i128), None, span, false)
                }
            }
            _ => {}
        }
    }

    /// E0111 when the pattern literal value `v` does not fit the narrow integer type `slot`.
    /// `raw` is the parsed `i64` of a non-negated literal: the parser bit-casts a `u64` above
    /// `i64::MAX` to a negative `i64`, which an unsigned slot reads back as unsigned. A NEGATED
    /// literal stays negative and is rejected for an unsigned slot. Reported once per span.
    /// (Source expressions go through `flow_lit` / `check_iv`, which also judge an `i64` slot.)
    fn range_check_value_ex(&mut self, slot: &Type, v: i128, raw: Option<i64>, span: Span, strict_i64: bool) {
        let Some((min, max)) = range::int_range(slot) else { return };
        if matches!(slot, Type::I64) && !strict_i64 {
            return;
        }
        let v = match raw {
            Some(r) if r < 0 && (min == 0 || strict_i64) => r as u64 as i128,
            _ => v,
        };
        if v < min || v > max {
            self.report_range(slot, v, span, true);
        }
    }

    /// The one E0111 report of the range rule. `direct`: the value is a literal token.
    fn report_range(&mut self, slot: &Type, v: i128, span: Span, direct: bool) {
        let Some((min, max)) = range::int_range(slot) else { return };
        if !self.lit_range_reported.insert(span) {
            return;
        }
        let ty_name = format!("{slot:?}").to_lowercase();
        // A literal token above i64::MAX is a u64 by its own value: in any other slot it is a type mismatch.
        if direct && v > i64::MAX as i128 && v <= u64::MAX as i128 {
            self.diagnostics.push(
                Diagnostic::error(format!(
                    "type mismatch: integer literal `{v}` is above i64::MAX, so it is a u64, but `{ty_name}` is expected (out of range for `{ty_name}`, valid range: {min}..={max})"
                ))
                .with_label(span, "u64 literal where a narrower type is expected")
                .with_note("a literal above i64::MAX is typed u64: put it in a `u64` slot (`let x: u64 = ...`), or use a smaller value".to_string())
                .with_code(kryos_errors::codes::E0111),
            );
            return;
        }
        let what = if direct {
            format!("integer literal `{v}`")
        } else {
            format!("integer value `{v}` (computed from integer literals)")
        };
        self.diagnostics.push(
            Diagnostic::error(format!("{what} is out of range for `{ty_name}` (valid range: {min}..={max})"))
                .with_label(span, "out-of-range literal")
                .with_note(format!("use a wider type, or `as {ty_name}` if truncation is intended"))
                .with_code(kryos_errors::codes::E0111),
        );
    }

    /// An integer value range flowing into the slot type `slot`: E0111 when an extreme does not fit.
    /// v1.4 decision 3: a generic parameter `T` binds from every argument passed directly for
    /// it, with the array / `if` join: literals adapt, equal types agree, and two different typed
    /// integer types are E0100 whatever their order (`pick(true, x_i64, b_u8)` used to bind
    /// `T` to the first one and silently convert the other).
    fn check_generic_int_join(&mut self, name: &str, args: &[Expr], span: Span) {
        let Some(sig) = self.env.lookup_function(name) else { return };
        if sig.generic_var_ids.is_empty() || sig.own_cap_var == self.builtin_cap_var {
            return;
        }
        let gen = sig.generic_var_ids.clone();
        let params: Vec<Type> = sig.params.iter().map(|(_, t)| t.clone()).collect();
        let mut seen: std::collections::HashMap<u32, (i128, i128)> = std::collections::HashMap::new();
        for (pt, arg) in params.iter().zip(args.iter()) {
            let Type::Var(id) = pt else { continue };
            if !gen.contains(id) || self.lit_like_spans.contains(&arg.span()) {
                continue;
            }
            let Some(r) = self.d1_types.get(&arg.span()).and_then(range::int_range).or_else(|| self.int_tys.get(&arg.span()).copied()) else {
                continue;
            };
            match seen.get(id) {
                None => {
                    seen.insert(*id, r);
                }
                Some(prev) if *prev != r => {
                    if self.lit_range_reported.insert(span) {
                        self.diagnostics.push(
                            Diagnostic::error(format!(
                                "type mismatch: the arguments of `{name}` give one generic parameter two different integer types"
                            ))
                            .with_label(arg.span(), "this argument's integer type differs from an earlier one for the same parameter")
                            .with_note("convert the arguments to one integer type with `as`".to_string())
                            .with_code(kryos_errors::codes::E0100),
                        );
                    }
                    return;
                }
                Some(_) => {}
            }
        }
    }

    /// v1.4 decision 1: a non-literal integer of range `src` (its type's whole range) into an
    /// integer slot that cannot hold all of it -- narrower, or the other signedness -- is E0100.
    /// Widening (`u8` into `i64`, `i32` into `i64`, `u8` into `u16`) is implicit.
    /// Whether the type variable `v` occurs anywhere inside `t`.
    fn type_mentions_var(t: &Type, v: u32) -> bool {
        match t {
            Type::Var(id) => *id == v,
            Type::Array { element, .. } => Self::type_mentions_var(element, v),
            Type::Option { inner } => Self::type_mentions_var(inner, v),
            Type::Result { ok, err } => Self::type_mentions_var(ok, v) || Self::type_mentions_var(err, v),
            Type::Map { key, value } => Self::type_mentions_var(key, v) || Self::type_mentions_var(value, v),
            Type::Set { element } => Self::type_mentions_var(element, v),
            Type::Tuple { elements } => elements.iter().any(|e| Self::type_mentions_var(e, v)),
            _ => false,
        }
    }

    /// `rv` with every position that carries no range filled in from the value's type `t`.
    fn fill_rv(rv: RVal, t: &Type, depth: u32) -> RVal {
        if depth > 32 {
            return rv;
        }
        match (rv, t) {
            (RVal::Unk, t) => Self::rv_of_type(t, depth + 1),
            (RVal::Tup(es), Type::Tuple { elements }) if es.len() == elements.len() => {
                RVal::Tup(es.into_iter().zip(elements.iter()).map(|(e, t)| Self::fill_rv(e, t, depth + 1)).collect())
            }
            (RVal::Arr(e), Type::Array { element, .. }) => RVal::Arr(Box::new(Self::fill_rv(*e, element, depth + 1))),
            (rv, _) => rv,
        }
    }

    /// Any value of type `t`, as a range value: an integer is its whole range, a container is
    /// built from its element types.
    fn rv_of_type(t: &Type, depth: u32) -> RVal {
        if depth > 32 {
            return RVal::Unk;
        }
        if let Some(r) = range::int_range(t) {
            return RVal::UnkInt(r);
        }
        match t {
            Type::Tuple { elements } => RVal::Tup(elements.iter().map(|e| Self::rv_of_type(e, depth + 1)).collect()),
            Type::Array { element, .. } => RVal::Arr(Box::new(Self::rv_of_type(element, depth + 1))),
            Type::Map { key, value } => RVal::Map(
                Box::new(Self::rv_of_type(key, depth + 1)),
                Box::new(Self::rv_of_type(value, depth + 1)),
            ),
            Type::Option { inner } => RVal::Ctor("Some".to_string(), vec![Self::rv_of_type(inner, depth + 1)]),
            Type::Result { ok, err } => RVal::Alt(vec![
                RVal::Ctor("Ok".to_string(), vec![Self::rv_of_type(ok, depth + 1)]),
                RVal::Ctor("Err".to_string(), vec![Self::rv_of_type(err, depth + 1)]),
            ]),
            _ => RVal::Unk,
        }
    }

    fn check_narrowing(&mut self, slot: &Type, src: (i128, i128), span: Span) {
        let Some(dst) = range::int_range(slot) else { return };
        if range::fits(dst, src) || !self.lit_range_reported.insert(span) {
            return;
        }
        let name_of = |r: (i128, i128)| -> &'static str {
            match r {
                (-128, 127) => "i8",
                (-32768, 32767) => "i16",
                (-2147483648, 2147483647) => "i32",
                (0, 255) => "u8",
                (0, 65535) => "u16",
                (0, 4294967295) => "u32",
                (0, _) => "u64",
                _ => "i64",
            }
        };
        let (from, to) = (name_of(src), name_of(dst));
        self.diagnostics.push(
            Diagnostic::error(format!(
                "type mismatch: implicit integer narrowing from `{from}` to `{to}` (a `{from}` value may not fit `{to}`)"
            ))
            .with_label(span, format!("`{from}` value where `{to}` is expected"))
            .with_note(format!(
                "use `as {to}` to convert explicitly (it truncates), or give the slot a type that holds every `{from}` value"
            ))
            .with_code(kryos_errors::codes::E0100),
        );
    }

    fn check_iv(&mut self, slot: &Type, iv: &Iv) {
        let Some((min, max)) = range::int_range(slot) else { return };
        // An expression with a literal above i64::MAX in it is a u64: in any other slot it is a type mismatch.
        if iv.big && !matches!(slot, Type::U64 | Type::U128 | Type::I128) && iv.k.is_some() {
            let root = iv.k.map_or(iv.lo_sp, |k| k.root);
            if self.lit_range_reported.insert(root) {
                let ty_name = format!("{slot:?}").to_lowercase();
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "type mismatch: this integer expression is a u64 (it contains a literal above i64::MAX) but `{ty_name}` is expected (out of range for `{ty_name}`, valid range: {min}..={max})"
                    ))
                    .with_label(root, "u64 expression where a narrower type is expected")
                    .with_note("a literal above i64::MAX is typed u64, so an operation on it is a u64 operation: put it in a `u64` slot, or use smaller values".to_string())
                    .with_code(kryos_errors::codes::E0111),
                );
            }
            return;
        }
        // A constant operation lands here: the slot picks the type it is computed in.
        if let Some(k) = iv.k {
            let key = (self.cur_decl_addr, k.root);
            if let Some(v) = self.resolve_konst(key, &k, matches!(slot, Type::U64)) {
                if v < min || v > max {
                    self.report_range(slot, v, k.root, false);
                }
            }
            return;
        }
        for (v, sp) in [(iv.lo, iv.lo_sp), (iv.hi, iv.hi_sp)] {
            if v < min || v > max {
                self.report_range(slot, v, sp, iv.direct);
                return;
            }
        }
    }

    /// The value of a constant operation in the context that consumes it: computed as u64 when
    /// `unsigned` (a u64 slot, operand or comparison) and no constant in it is negated, as i64
    /// otherwise; the first context decides for good. The u64 value replaces the operation in the
    /// program (`BuiltinMethodSugar::consts`), so every backend computes exactly the folded value
    /// (the generated code would otherwise compute a literal-only `/ % >>` signed). No value in
    /// the chosen type is E0111 (an operand that is not a value of it) or E0115 (the operation).
    fn resolve_konst(&mut self, key: (usize, Span), k: &range::Konst, unsigned: bool) -> Option<i128> {
        let use_u = *self.konst_choice.entry(key).or_insert(k.fix.unwrap_or(unsigned && !k.neg));
        self.konst_pending.remove(&key);
        match if use_u { k.u } else { k.i } {
            Ok(v) => {
                if use_u {
                    self.builtin_sugar.insert_const(key, v as u64 as i64);
                    if k.fix == Some(true) {
                        self.builtin_sugar.mark_const_u64(key);
                    }
                }
                Some(v)
            }
            Err(e) => {
                self.report_konst_err(e, use_u);
                None
            }
        }
    }

    /// Is `arg` a constant (a literal or a constant operation) passed for a bare generic parameter
    /// `T` (or an array literal of constants passed for `[T]`) of a user generic function, with
    /// `T` not decided yet? Its literal type (`i64`) would decide `T` on the spot, before another
    /// argument or the call's slot can say `u64`. Some((`T`, the constants' spans)).
    fn undecided_generic_konst(&self, callee: Option<&str>, param_ty: &Type, arg: &Expr, arg_ty: &Type) -> Option<(Type, Vec<Span>)> {
        let name = callee?;
        if self.env.lookup_var(name).is_some() {
            return None;
        }
        let generic_user_fn = self
            .env
            .lookup_function(name)
            .is_some_and(|s| !s.generic_var_ids.is_empty() && s.own_cap_var != self.builtin_cap_var);
        if !generic_user_fn {
            return None;
        }
        let is_konst = |sp: Span| matches!(self.ranges.get(&sp), Some(RVal::Int(iv)) if iv.k.is_some() || iv.konst().is_some());
        let unbound = |t: &Type| matches!(t, Type::Var(_)) && matches!(self.engine.resolve(t), Type::Var(_));
        match (param_ty, arg) {
            (Type::Var(_), _) if unbound(param_ty) && matches!(self.engine.resolve(arg_ty), Type::I64) && is_konst(arg.span()) => {
                Some((param_ty.clone(), vec![arg.span()]))
            }
            (Type::Array { element, .. }, Expr::ArrayLiteral { elements, .. })
                if unbound(element)
                    && !elements.is_empty()
                    && matches!(self.engine.resolve(arg_ty), Type::Array { element: e, .. } if matches!(*e, Type::I64))
                    && elements.iter().all(|e| is_konst(e.span())) =>
            {
                Some(((**element).clone(), elements.iter().map(|e| e.span()).collect()))
            }
            _ => None,
        }
    }

    /// The type `var` takes when the type `ret` (which mentions it) is the type `slot`.
    fn bind_from(ret: &Type, slot: &Type, var: &Type) -> Option<Type> {
        if ret == var {
            return Some(slot.clone());
        }
        match (ret, slot) {
            (Type::Array { element: a, .. }, Type::Array { element: b, .. })
            | (Type::Option { inner: a }, Type::Option { inner: b }) => Self::bind_from(a, b, var),
            (Type::Tuple { elements: a }, Type::Tuple { elements: b }) if a.len() == b.len() => {
                a.iter().zip(b.iter()).find_map(|(x, y)| Self::bind_from(x, y, var))
            }
            (Type::Struct { name: n1, generics: a }, Type::Struct { name: n2, generics: b })
            | (Type::Enum { name: n1, generics: a }, Type::Enum { name: n2, generics: b })
                if n1 == n2 && a.len() == b.len() =>
            {
                a.iter().zip(b.iter()).find_map(|(x, y)| Self::bind_from(x, y, var))
            }
            _ => None,
        }
    }

    /// The constant arguments `undecided_generic_konst` held back, once every other argument
    /// is typed. `T` is u64 when another argument made it u64, or when the call's result lands in
    /// a slot that makes it u64 (`let a: u64 = id(1 << 63)`): the constant is then a u64 value
    /// (folded as u64) and the argument is converted `as u64`, so the call is instantiated at u64
    /// and its body computes in u64. Otherwise the argument decides `T` as before (an i64, judged
    /// as one: a value with no i64 reading is rejected, never wrapped).
    fn settle_generic_konsts(
        &mut self,
        deferred: &[(usize, Type, Type, Type, Vec<Span>)],
        args: &[Expr],
        ret: &Type,
        expected: Option<&Type>,
        callee: Option<&str>,
    ) {
        for (i, param_ty, arg_ty, var, konsts) in deferred {
            let arg = &args[*i];
            let decided = self.engine.resolve(var);
            let unsigned = match decided {
                Type::Var(_) => expected
                    .map(|e| self.engine.resolve(e))
                    .and_then(|e| Self::bind_from(ret, &e, var))
                    .is_some_and(|t| matches!(self.engine.resolve(&t), Type::U64)),
                t => matches!(t, Type::U64),
            };
            let val_ty = if unsigned {
                if let Err(diag) = self.engine.unify(var, &Type::U64, arg.span()) {
                    self.diagnostics.push(diag);
                }
                for sp in konsts {
                    self.builtin_sugar.insert_u64_cast((self.cur_decl_addr, *sp));
                }
                self.engine.resolve(param_ty)
            } else {
                arg_ty.clone()
            };
            self.note_arg_store(param_ty, &val_ty, arg.span(), callee.map(|n| (n, *i)));
            if let Err(diag) = self.engine.unify(param_ty, &val_ty, arg.span()) {
                self.diagnostics.push(diag);
            }
            self.check_int_literal_range(param_ty, arg, arg.span());
        }
    }

    /// Every constant operation that never met a typed context (a `println` argument, an
    /// unannotated binding's initializer that was not judged) is an i64 operation.
    fn resolve_pending_konsts(&mut self) {
        let mut left: Vec<((usize, Span), range::Konst)> = self.konst_pending.drain().collect();
        left.sort_by_key(|((d, sp), _)| (*d, sp.file_id, sp.start, sp.end));
        for (key, k) in left {
            self.resolve_konst(key, &k, false);
        }
    }

    fn report_konst_err(&mut self, e: range::KErr, unsigned: bool) {
        let ty = if unsigned { Type::U64 } else { Type::I64 };
        let (op, a, b, why, span) = match e {
            range::KErr::Lit { v, span, direct } => {
                self.report_range(&ty, v, span, direct);
                return;
            }
            range::KErr::Op { op, a, b, why, span } => (op, a, b, why, span),
        };
        if !self.lit_range_reported.insert(span) {
            return;
        }
        let ty_name = if unsigned { "u64" } else { "i64" };
        let (min, max) = range::int_range(&ty).unwrap_or((0, 0));
        let expr = match op {
            range::KOp::Neg => format!("-({a})"),
            range::KOp::Abs => format!("abs({a})"),
            range::KOp::Bin(o) => {
                let sym = match o {
                    Arith::Add => "+",
                    Arith::Sub => "-",
                    Arith::Mul => "*",
                    Arith::Div => "/",
                    Arith::Mod => "%",
                    Arith::And => "&",
                    Arith::Or => "|",
                    Arith::Xor => "^",
                    Arith::Shl => "<<",
                    Arith::Shr => ">>",
                };
                format!("{a} {sym} {b}")
            }
        };
        let (msg, label, note) = match why {
            range::FoldErr::DivZero => (
                format!("this operation will panic: `{expr}` divides by zero in a constant expression"),
                "division by zero",
                "a divisor that is the constant zero is never valid; use a variable if a runtime check is intended".to_string(),
            ),
            range::FoldErr::BadShift => (
                format!("shift amount `{b}` is out of range for a 64-bit shift in `{expr}` (valid range: 0..=63)"),
                "shift amount outside 0..=63",
                "shift by an amount below the bit width".to_string(),
            ),
            range::FoldErr::Overflow => (
                format!(
                    "this arithmetic operation will overflow: `{expr}` overflows `{ty_name}` (valid range: {min}..={max})"
                ),
                "this step overflows",
                format!(
                    "constants are folded exactly, step by step, in the type the operation computes in (`{ty_name}` here) and are never silently wrapped"
                ),
            ),
        };
        let mut d = Diagnostic::error(msg).with_label(span, label).with_note(note);
        if matches!(why, range::FoldErr::Overflow) {
            // The ways out that exist: reorder, compute in u64, or wrap on purpose. The wrapping
            // builtins are i64 functions (`wrapping_add` / `wrapping_sub` / `wrapping_mul`).
            let wrap = match op {
                range::KOp::Bin(Arith::Add) => Some(format!("wrapping_add({a}, {b})")),
                range::KOp::Bin(Arith::Sub) => Some(format!("wrapping_sub({a}, {b})")),
                range::KOp::Bin(Arith::Mul) => Some(format!("wrapping_mul({a}, {b})")),
                _ => None,
            };
            let mut fix = String::from("to fix it: reorder the operations so that no intermediate step leaves ");
            fix.push_str(&format!("`{ty_name}`"));
            if unsigned {
                if matches!(op, range::KOp::Bin(Arith::Sub)) {
                    fix.push_str(" (add before you subtract)");
                }
                fix.push_str("; `u64` is the widest integer type, so there is no wider type to compute it in");
            } else {
                fix.push_str(
                    "; or compute it as `u64` when no step is negative (land it in a `u64` slot such as `let x: u64 = ..`, or beside a `u64` value)",
                );
            }
            match (&wrap, unsigned) {
                (Some(w), false) => fix.push_str(&format!("; or wrap on purpose with `{w}`")),
                _ => fix.push_str(
                    "; or, if wrap-around is intended, compute it on a non-constant value with an `as` cast or `wrapping_add` / `wrapping_sub` / `wrapping_mul` (i64)",
                ),
            }
            d = d.with_note(fix);
        }
        self.diagnostics.push(d.with_code(kryos_errors::codes::E0115));
    }

    /// The value of the initializer at `span` of an immutable top-level constant of type `ty`,
    /// when `ty` is i64 or u64 and the initializer is one constant that fits it (anything else
    /// was reported where the initializer met its slot).
    fn global_konst_value(&mut self, ty: &Type, span: Span) -> Option<(i128, bool)> {
        let unsigned = match self.engine.resolve(ty) {
            Type::U64 => true,
            Type::I64 => false,
            _ => return None,
        };
        let Some(RVal::Int(iv)) = self.ranges.get(&span) else { return None };
        let v = match iv.k {
            Some(k) => if unsigned { k.u } else { k.i }.ok()?,
            None => iv.konst()?,
        };
        let dom = if unsigned { range::U64_RANGE } else { range::I64_RANGE };
        range::fits(dom, (v, v)).then_some((v, unsigned))
    }

    /// The value of a new constant operation `k`, whose operands `parts` are consumed by it (an
    /// operand that was itself an operation is now judged only as part of this one).
    fn konst_rv(&mut self, k: range::Konst, parts: &[&Iv]) -> RVal {
        for p in parts {
            if let Some(pk) = p.k {
                self.konst_pending.remove(&(self.cur_decl_addr, pk.root));
            }
        }
        self.konst_pending.insert((self.cur_decl_addr, k.root), k);
        RVal::Int(Iv::of_konst(k))
    }

    /// The builtin `abs` / `min` / `max` over literal-derived ranges (exact for constants), free
    /// form. None when it is not one of them or an operand has no literal-derived range.
    fn fold_builtin(&mut self, name: &str, argv: &[RVal], span: Span) -> Option<RVal> {
        let builtin = self.env.lookup_function(name).is_some_and(|s| s.own_cap_var == self.builtin_cap_var);
        if !builtin {
            return None;
        }
        if let Some(rv) = self.fold_builtin_konst(name, argv, span) {
            return Some(rv);
        }
        match (name, argv) {
            ("abs", [RVal::Int(a)]) => Some(RVal::Int(range::abs_iv(a))),
            ("min" | "max", [RVal::Int(a), RVal::Int(b)]) => {
                range::minmax_iv(name == "min", a, b).map(RVal::Int)
            }
            _ => None,
        }
    }

    /// `abs` / `min` / `max` of constant operands: a constant operation (exact in each reading).
    fn fold_builtin_konst(&mut self, name: &str, argv: &[RVal], span: Span) -> Option<RVal> {
        match (name, argv) {
            ("abs", [RVal::Int(a)]) => {
                let k = range::fold_unary(range::KOp::Abs, a, span)?;
                Some(self.konst_rv(k, &[a]))
            }
            ("min" | "max", [RVal::Int(a), RVal::Int(b)]) => {
                let k = range::fold_minmax(name == "min", a, b, span)?;
                Some(self.konst_rv(k, &[a, b]))
            }
            _ => None,
        }
    }

    /// `-(5 as u64)`: negating a constant u64 has no value (E0115, never a silent wrap).
    fn neg_u64_cast(&mut self, operand: &Expr, span: Span) {
        let Expr::Cast { expr: inner, ty: TypeExpr::Simple { name, .. }, .. } = operand else { return };
        let Some(v) = self.int_val(inner.span()).and_then(|iv| iv.konst()).filter(|v| *v != 0 && name == "u64") else { return };
        if !self.lit_range_reported.insert(span) {
            return;
        }
        self.diagnostics.push(
            Diagnostic::error(format!(
                "this arithmetic operation will overflow: `-({v})` overflows `u64` (valid range: 0..=18446744073709551615)"
            ))
            .with_label(span, "negation of a constant u64")
            .with_note("a u64 has no negative values; use an i64 value if a signed result is meant".to_string())
            .with_code(kryos_errors::codes::E0115),
        );
    }

    /// A constant of a narrow integer type, bottom-up: `x as u8` of a constant `x` (the cast
    /// truncates first: that is the explicit route), a top-level `let U: u8 = ..`, or the result of
    /// an earlier narrow constant operation (`narrow_konsts`, so a chain folds step by step).
    fn narrow_operand(&self, e: &Expr) -> Option<(i128, Type)> {
        match e {
            Expr::Cast { expr, ty: TypeExpr::Simple { name, .. }, .. } => {
                let t = match name.as_str() {
                    "i8" => Type::I8,
                    "i16" => Type::I16,
                    "i32" => Type::I32,
                    "u8" => Type::U8,
                    "u16" => Type::U16,
                    "u32" => Type::U32,
                    _ => return None,
                };
                let tr = range::int_range(&t).filter(|_| range::is_narrow(&t))?;
                let x = self.int_val(expr.span()).and_then(|iv| iv.konst())?;
                let w = (tr.1 - tr.0) + 1;
                Some((if x >= tr.0 && x <= tr.1 { x } else { (x - tr.0).rem_euclid(w) + tr.0 }, t))
            }
            Expr::Identifier { name, .. } if self.env.is_global_var(name) => self.global_narrow_konsts.get(name).cloned(),
            Expr::BinaryOp { span, .. } | Expr::UnaryOp { span, .. } => self.narrow_konsts.get(span).cloned(),
            _ => None,
        }
    }

    /// `-x` of a narrow constant. `-127 as i8` parses as `-(127 as i8)` (a prefix minus binds
    /// like `as`, left to right): when the cast operand is a literal this is the NEGATIVE
    /// LITERAL CAST, the explicit-truncation route, whose value is `(-127) as i8` (negation
    /// commutes with truncation, so `-129 as i8` is 127, `-1 as u8` is 255, the same value the
    /// program computes) and which then is a narrow constant like `let N: i8 = -127`. Any other
    /// narrow constant (`-N`, `-(-128 as i8)`) is negated exactly: a result outside the type
    /// (the negation of its MIN) is E0115, never a silent wrap. The value is recorded for the
    /// next step (`narrow_konsts`, keyed by the span of the negation).
    fn narrow_neg(&mut self, operand: &Expr, span: Span) {
        self.narrow_konsts.remove(&span);
        let Some((v, ty)) = self.narrow_operand(operand) else { return };
        let Some((min, max)) = range::int_range(&ty) else { return };
        let n = -v;
        if matches!(operand, Expr::Cast { expr, .. } if matches!(expr.as_ref(), Expr::IntLiteral { .. })) {
            let w = max - min + 1;
            self.narrow_konsts.insert(span, ((n - min).rem_euclid(w) + min, ty));
            return;
        }
        if n >= min && n <= max {
            self.narrow_konsts.insert(span, (n, ty));
            return;
        }
        if !self.lit_range_reported.insert(span) {
            return;
        }
        let ty_name = format!("{ty:?}").to_lowercase();
        self.diagnostics.push(
            Diagnostic::error(format!(
                "this arithmetic operation will overflow: `-({v})` overflows `{ty_name}` (valid range: {min}..={max})"
            ))
            .with_label(span, "negation of the minimum value")
            .with_note(format!(
                "constants are folded exactly in the type the operation computes in (`{ty_name}` here) and are never silently wrapped"
            ))
            .with_note(format!(
                "to fix it: compute it in a wider type (`{v} as i64`); or, if wrap-around is intended, do it on a non-constant value and an `as {ty_name}` cast"
            ))
            .with_code(kryos_errors::codes::E0115),
        );
    }

    /// A constant operation in a narrow type (`(1 as u8) << 8`, `(255 as u8) + 1`, a top-level
    /// `let B: u8 = 200` then `B + 100`, a chain `(1 as u8) << 4 << 4`): folded exactly in the type
    /// it computes in, and any step that does not fit is E0115, never a silent wrap. One rule for
    /// every width, the same as i64: a left shift fails only when it drops a set bit (the shifted
    /// value must fit the type's two's-complement word, then it is read in the type: `1 << 7` is
    /// -128 in i8, `(-1) << 7` too, `(3 as i8) << 7` drops a bit); `+ - *` fail when the exact
    /// result is outside the type. The other operand of `+ - *` is a literal-derived constant that
    /// fits the type (one that does not widens the operation, D1, and is not judged here). The
    /// result of a step that holds is recorded for the next one.
    fn narrow_const_op(&mut self, op: BinOp, left: &Expr, right: &Expr, span: Span) {
        let shift = matches!(op, BinOp::Shl | BinOp::Shr);
        if !matches!(
            op,
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod | BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr
        ) {
            return;
        }
        self.narrow_konsts.remove(&span);
        // (a top-level i64 / u64 constant is a 64-bit operand: the operation widens, it is not narrow)
        let lit = |this: &Self, e: &Expr| this.int_val(e.span()).filter(|iv| iv.fix.is_none()).and_then(|iv| iv.konst());
        let (a, b, ty) = match (self.narrow_operand(left), self.narrow_operand(right)) {
            (Some((a, ta)), Some((b, tb))) => {
                if !shift && ta != tb {
                    return;
                }
                (a, b, ta)
            }
            (Some((a, ta)), None) => {
                let Some(b) = lit(self, right) else { return };
                (a, b, ta)
            }
            (None, Some((b, tb))) if !shift => {
                let Some(a) = lit(self, left) else { return };
                (a, b, tb)
            }
            _ => return,
        };
        let Some((min, max)) = range::int_range(&ty) else { return };
        if !shift && !(min <= a.min(b) && a.max(b) <= max) {
            return;
        }
        let bits = (max - min + 1).ilog2();
        let (word_lo, word_hi) = if min < 0 { (min, (1i128 << bits) - 1) } else { (0, max) };
        let ty_name = format!("{ty:?}").to_lowercase();
        let amount_ok = (0..=63).contains(&b);
        let (sym, exact) = match op {
            BinOp::Add => ("+", a.checked_add(b)),
            BinOp::Sub => ("-", a.checked_sub(b)),
            BinOp::Mul => ("*", a.checked_mul(b)),
            BinOp::Div => ("/", (b != 0).then(|| a / b)),
            BinOp::Mod => ("%", (b != 0).then(|| a % b)),
            BinOp::BitAnd => ("&", Some(a & b)),
            BinOp::BitOr => ("|", Some(a | b)),
            BinOp::BitXor => ("^", Some(a ^ b)),
            BinOp::Shr => (">>", amount_ok.then(|| a >> b)),
            _ => ("<<", amount_ok.then(|| a.checked_mul(1i128 << b)).flatten()),
        };
        let Some(m) = exact else {
            // a shift amount outside 0..=63 is judged by the generic constant fold, a zero divisor
            // by its own check; a left shift whose exact value overflows i128 certainly drops bits
            if op == BinOp::Shl && amount_ok {
                self.report_narrow_shl(a, b, &ty_name, (min, max), span);
            }
            return;
        };
        if op == BinOp::Shl {
            if m < word_lo || m > word_hi {
                self.report_narrow_shl(a, b, &ty_name, (min, max), span);
                return;
            }
            let read = if min < 0 && m > max { m - (1i128 << bits) } else { m };
            self.narrow_konsts.insert(span, (read, ty));
            return;
        }
        if m < min || m > max {
            if self.lit_range_reported.insert(span) {
                let wrap = match op {
                    BinOp::Add => Some("wrapping_add"),
                    BinOp::Sub => Some("wrapping_sub"),
                    BinOp::Mul => Some("wrapping_mul"),
                    _ => None,
                };
                let mut fix = format!(
                    "to fix it: reorder the operations so that no intermediate step leaves `{ty_name}`, or compute it in a wider type (`{a} as i64`)"
                );
                match wrap {
                    Some(w) => fix.push_str(&format!(
                        "; or, if wrap-around is intended, do it on a non-constant value with `{w}` (an i64 function) and an `as {ty_name}` cast"
                    )),
                    None => fix.push_str("; or, if wrap-around is intended, do it on a non-constant value with an `as` cast"),
                }
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "this arithmetic operation will overflow: `{a} {sym} {b}` overflows `{ty_name}` (valid range: {min}..={max})"
                    ))
                    .with_label(span, "this step overflows")
                    .with_note(format!(
                        "constants are folded exactly, step by step, in the type the operation computes in (`{ty_name}` here) and are never silently wrapped"
                    ))
                    .with_note(fix)
                    .with_code(kryos_errors::codes::E0115),
                );
            }
            return;
        }
        self.narrow_konsts.insert(span, (m, ty));
    }

    fn report_narrow_shl(&mut self, v: i128, n: i128, ty_name: &str, (min, max): (i128, i128), span: Span) {
        if !self.lit_range_reported.insert(span) {
            return;
        }
        self.diagnostics.push(
            Diagnostic::error(format!(
                "this shift loses bits: `{v} << {n}` does not fit `{ty_name}` ({min}..={max}) in a constant expression"
            ))
            .with_label(span, "set bits shifted out of the type")
            .with_note(format!(
                "use a wider type (`{v} as i64`), or shift on a non-constant value if truncation is intended"
            ))
            .with_code(kryos_errors::codes::E0115),
        );
    }

    /// A narrow integer compared with a constant outside its range (`x < 300` with `x: u8`): the
    /// comparison widens and is the same for every value of `x`. Warned (never an error: the
    /// widened comparison is well defined). `lit_left`: the constant is the left operand.
    fn warn_cmp_never(&mut self, op: BinOp, lit_left: bool, ty: &Type, iv: &Iv) {
        if !self.lit_range_reported.insert(iv.lo_sp) {
            return;
        }
        let Some((min, max)) = range::int_range(ty) else { return };
        // A long chain of such tests must not bury the errors: the first few are shown, one note says the rest are not.
        self.cmp_never_warned += 1;
        if self.cmp_never_warned > 8 {
            if self.cmp_never_warned == 9 {
                self.diagnostics.push(
                    Diagnostic::warning("more always-true / always-false comparisons follow; they are not listed")
                        .with_label(iv.lo_sp, "the same kind of comparison")
                        .with_note("compare against a value in range, as the first warnings say".to_string()),
                );
            }
            return;
        }
        // Judged as `x OP lit`: a left constant mirrors the operator.
        let op = match (op, lit_left) {
            (BinOp::Lt, true) => BinOp::Gt,
            (BinOp::Gt, true) => BinOp::Lt,
            (BinOp::LtEq, true) => BinOp::GtEq,
            (BinOp::GtEq, true) => BinOp::LtEq,
            (o, _) => o,
        };
        let above = iv.lo > max;
        let always = match (op, above) {
            (BinOp::Neq, _) => true,
            (BinOp::Eq, _) => false,
            (BinOp::Lt | BinOp::LtEq, above) => above,
            (_, above) => !above,
        };
        let ty_name = format!("{ty:?}").to_lowercase();
        self.diagnostics.push(
            Diagnostic::warning(format!(
                "this comparison is always {always}: the constant `{}` is outside the range of `{ty_name}` ({min}..={max})",
                iv.lo
            ))
            .with_label(iv.lo_sp, "constant outside the operand's range")
            .with_note(format!("a `{ty_name}` can never equal or reach it; compare against a value in range, or widen the operand with `as`")),
        );
    }

    /// R5: a comparison of a 64-bit operand against a literal no value of that type can equal.
    /// The one exception to "comparisons never error" (a 64-bit compare converts nothing).
    fn check_cmp_iv(&mut self, other_ty: &Type, iv: &Iv) {
        let Some((min, max)) = range::int_range(other_ty) else { return };
        for (v, sp) in [(iv.lo, iv.lo_sp), (iv.hi, iv.hi_sp)] {
            if v < min || v > max {
                if !self.lit_range_reported.insert(sp) {
                    return;
                }
                let ty_name = format!("{other_ty:?}").to_lowercase();
                let hint = if matches!(other_ty, Type::U64) {
                    "compare as `i64` (`x as i64`) or drop the comparison"
                } else {
                    "compare as `u64` (`x as u64`) or drop the comparison"
                };
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "integer literal `{v}` is out of range for `{ty_name}` (valid range: {min}..={max}) and for every other 64-bit integer type that could hold it next to a `{ty_name}`: a comparison with a `{ty_name}` value can never be equal to or ordered against it by value"
                    ))
                    .with_label(sp, "comparison literal outside the operand's range")
                    .with_note(hint.to_string())
                    .with_code(kryos_errors::codes::E0111),
                );
                return;
            }
        }
    }

    /// Substitute generic-param type variables in a struct field's type with
    /// the instance's concrete generics (StructDef.generic_var_ids are 1:1
    /// with the decl's generic params; instance generics are positional).
    /// `Boxed<str>.value` resolves to `str`, not the registration-time var.
    fn substitute_struct_generics(&mut self, name: &str, instance_generics: &[Type], fty: &Type) -> Type {
        if instance_generics.is_empty() {
            return fty.clone();
        }
        let Some(def) = self.env.lookup_struct(name) else {
            return fty.clone();
        };
        if def.generic_var_ids.is_empty() {
            return fty.clone();
        }
        let map: std::collections::HashMap<u32, Type> = def
            .generic_var_ids
            .iter()
            .copied()
            .zip(instance_generics.iter().cloned())
            .collect();
        fn walk(t: &Type, map: &std::collections::HashMap<u32, Type>) -> Type {
            match t {
                Type::Var(id) => map.get(id).cloned().unwrap_or_else(|| t.clone()),
                Type::Array { element, size } => Type::Array {
                    element: Box::new(walk(element, map)),
                    size: *size,
                },
                Type::Tuple { elements } => Type::Tuple {
                    elements: elements.iter().map(|e| walk(e, map)).collect(),
                },
                Type::Map { key, value } => Type::Map {
                    key: Box::new(walk(key, map)),
                    value: Box::new(walk(value, map)),
                },
                Type::Option { inner } => Type::Option {
                    inner: Box::new(walk(inner, map)),
                },
                Type::Result { ok, err } => Type::Result {
                    ok: Box::new(walk(ok, map)),
                    err: Box::new(walk(err, map)),
                },
                Type::Struct { name, generics } => Type::Struct {
                    name: name.clone(),
                    generics: generics.iter().map(|g| walk(g, map)).collect(),
                },
                Type::Enum { name, generics } => Type::Enum {
                    name: name.clone(),
                    generics: generics.iter().map(|g| walk(g, map)).collect(),
                },
                Type::Function { params, ret, caps } => Type::Function {
                    params: params.iter().map(|p| walk(p, map)).collect(),
                    ret: Box::new(walk(ret, map)),
                    // Capability row is untouched by ORDINARY generic
                    // substitution (it has nothing to do with `T`/`U`) --
                    // carried through unchanged, same as e.g. a field's
                    // `mutable`/`size` flag on the arms around this one.
                    caps: caps.clone(),
                },
                Type::Reference { inner, mutable } => Type::Reference {
                    inner: Box::new(walk(inner, map)),
                    mutable: *mutable,
                },
                Type::Shared { inner } => Type::Shared {
                    inner: Box::new(walk(inner, map)),
                },
                other => other.clone(),
            }
        }
        walk(fty, &map)
    }

    /// Enum sibling of `substitute_struct_generics`: given an enum's declared
    /// variant-field type `fty` (which may reference the enum's own generic
    /// type-variable ids) and the concrete `instance_generics` a particular
    /// value was constructed/annotated with, substitute the type variables
    /// with their concrete bindings.
    fn substitute_enum_generics(&mut self, name: &str, instance_generics: &[Type], fty: &Type) -> Type {
        if instance_generics.is_empty() {
            return fty.clone();
        }
        let Some(def) = self.env.lookup_enum(name) else {
            return fty.clone();
        };
        if def.generic_var_ids.is_empty() {
            return fty.clone();
        }
        let map: std::collections::HashMap<u32, Type> = def
            .generic_var_ids
            .iter()
            .copied()
            .zip(instance_generics.iter().cloned())
            .collect();
        fn walk(t: &Type, map: &std::collections::HashMap<u32, Type>) -> Type {
            match t {
                Type::Var(id) => map.get(id).cloned().unwrap_or_else(|| t.clone()),
                Type::Array { element, size } => Type::Array {
                    element: Box::new(walk(element, map)),
                    size: *size,
                },
                Type::Tuple { elements } => Type::Tuple {
                    elements: elements.iter().map(|e| walk(e, map)).collect(),
                },
                Type::Map { key, value } => Type::Map {
                    key: Box::new(walk(key, map)),
                    value: Box::new(walk(value, map)),
                },
                Type::Option { inner } => Type::Option {
                    inner: Box::new(walk(inner, map)),
                },
                Type::Result { ok, err } => Type::Result {
                    ok: Box::new(walk(ok, map)),
                    err: Box::new(walk(err, map)),
                },
                Type::Struct { name, generics } => Type::Struct {
                    name: name.clone(),
                    generics: generics.iter().map(|g| walk(g, map)).collect(),
                },
                Type::Enum { name, generics } => Type::Enum {
                    name: name.clone(),
                    generics: generics.iter().map(|g| walk(g, map)).collect(),
                },
                Type::Function { params, ret, caps } => Type::Function {
                    params: params.iter().map(|p| walk(p, map)).collect(),
                    ret: Box::new(walk(ret, map)),
                    // Capability row is untouched by ORDINARY generic
                    // substitution (it has nothing to do with `T`/`U`) --
                    // carried through unchanged, same as e.g. a field's
                    // `mutable`/`size` flag on the arms around this one.
                    caps: caps.clone(),
                },
                Type::Reference { inner, mutable } => Type::Reference {
                    inner: Box::new(walk(inner, map)),
                    mutable: *mutable,
                },
                Type::Shared { inner } => Type::Shared {
                    inner: Box::new(walk(inner, map)),
                },
                other => other.clone(),
            }
        }
        walk(fty, &map)
    }

    /// True if `ty` is, or (recursively, through struct/enum fields/variant
    /// payloads and `Option`/`Result`/tuple wrappers) contains, an array or
    /// map type. Used to reject `==`/`!=` on a struct/enum whose structural
    /// comparison is not yet implemented for array/map-shaped fields (see
    /// the `BinOp::Eq | BinOp::Neq` arm in `check_binary_op`), rather than
    /// let it through to codegen where it previously either silently
    /// compared handles (Cranelift JIT) or failed the AOT LLVM build.
    /// `visited` guards against infinite recursion on a self-referential
    /// struct/enum definition.
    fn contains_array_or_map(
        &mut self,
        ty: &Type,
        visited: &mut std::collections::HashSet<String>,
    ) -> bool {
        let ty = self.engine.resolve(ty);
        match &ty {
            Type::Array { .. } | Type::Map { .. } => true,
            Type::Option { inner } => self.contains_array_or_map(inner, visited),
            Type::Result { ok, err } => {
                self.contains_array_or_map(ok, visited) || self.contains_array_or_map(err, visited)
            }
            Type::Tuple { elements } => elements
                .iter()
                .any(|e| self.contains_array_or_map(e, visited)),
            Type::Struct { name, generics } => {
                if !visited.insert(format!("struct:{name}")) {
                    return false;
                }
                let Some(def) = self.env.lookup_struct(name).cloned() else {
                    return false;
                };
                let generics = generics.clone();
                for (_, fty) in def.fields {
                    let substituted = self.substitute_struct_generics(name, &generics, &fty);
                    if self.contains_array_or_map(&substituted, visited) {
                        return true;
                    }
                }
                false
            }
            Type::Enum { name, generics } => {
                if !visited.insert(format!("enum:{name}")) {
                    return false;
                }
                let Some(def) = self.env.lookup_enum(name).cloned() else {
                    return false;
                };
                let generics = generics.clone();
                for (_, fields) in def.variants {
                    for fty in fields {
                        let substituted = self.substitute_enum_generics(name, &generics, &fty);
                        if self.contains_array_or_map(&substituted, visited) {
                            return true;
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    /// The stdlib bridge enums `Result`/`Option` are declared non-generic
    /// with `any` payloads; their constructors used to produce a bare
    /// `Enum{Result, []}` that unified with ANY `Result<T, E>` annotation,
    /// so `fn f() -> Result<i64, str> { return Err(42) }` type-checked
    /// clean and then segfaulted when the i64 payload was read through the
    /// str-typed match binding (backlog #13/#19). Synthesize payload-bearing
    /// generics from the constructed variant so the annotation bridge in
    /// `unify` can check them. The un-constrained slot gets a fresh var.
    /// The name of an actor held INSIDE a container in `ty` (array, map, set,
    /// Option, Result, tuple, or a generic argument of a struct / enum).
    fn actor_in_container(&self, ty: &Type, inside: bool, depth: usize) -> Option<String> {
        if depth > 16 {
            return None;
        }
        let ty = self.engine.resolve(ty);
        let rec = |t: &Type| self.actor_in_container(t, true, depth + 1);
        match &ty {
            Type::Struct { name, generics } => {
                if inside && generics.is_empty() && self.actor_names.contains(name) {
                    return Some(name.clone());
                }
                generics.iter().find_map(rec)
            }
            Type::Enum { generics, .. } => generics.iter().find_map(rec),
            Type::Array { element, .. } | Type::Set { element } | Type::Option { inner: element } => rec(element),
            Type::Map { key, value } => rec(key).or_else(|| rec(value)),
            Type::Result { ok, err } => rec(ok).or_else(|| rec(err)),
            Type::Tuple { elements } => elements.iter().find_map(rec),
            _ => None,
        }
    }

    /// Fresh generics for a nullary variant (or namespace use) of `edef`. The
    /// stdlib `Option` is declared without generics (an `any` payload); its
    /// `None` is `Option<?T>` like the bridged `None()` call, not a bare
    /// `Option`, which is judged as `Option<any>` (G4 round 10).
    fn nullary_enum_generics(&mut self, edef: &EnumDef) -> Vec<Type> {
        if edef.name == "Option" && edef.generic_var_ids.is_empty() {
            return vec![self.engine.fresh_var()];
        }
        edef.generic_var_ids.iter().map(|_| self.engine.fresh_var()).collect()
    }

    fn stdlib_bridge_generics(
        &mut self,
        enum_name: &str,
        variant: &str,
        arg_tys: &[Type],
    ) -> Vec<Type> {
        let payload = arg_tys.first().cloned().unwrap_or(Type::Error);
        match (enum_name, variant) {
            ("Result", "Ok") => {
                let open = self.engine.fresh_var();
                if let Type::Var(id) = &open {
                    self.bridge_open_vars.push(*id);
                }
                vec![payload, open]
            }
            ("Result", "Err") => {
                let open = self.engine.fresh_var();
                if let Type::Var(id) = &open {
                    self.bridge_open_vars.push(*id);
                }
                vec![open, payload]
            }
            ("Option", "Some") => vec![payload],
            ("Option", "None") => vec![self.engine.fresh_var()],
            _ => Vec::new(),
        }
    }

    /// Is `e` an expression whose checked type the MIR cannot recompute from
    /// its parts (a call, a literal aggregate, a block-valued `if` / `match`)?
    fn is_exportable_expr(e: &Expr) -> bool {
        matches!(
            e,
            Expr::FnCall { .. }
                | Expr::MethodCall { .. }
                | Expr::StaticMethodCall { .. }
                | Expr::TupleLiteral { .. }
                | Expr::ArrayLiteral { .. }
                | Expr::IfExpr { .. }
                | Expr::MatchExpr { .. }
                | Expr::Block { .. }
                | Expr::UnsafeBlock { .. }
        )
    }

    /// Does matching against `p` read or bind anything of an enum payload (a
    /// name, a literal, a nested aggregate)? `_` and a payload-less variant do not.
    fn pattern_reads_payload(p: &Pattern) -> bool {
        match p {
            Pattern::Wildcard { .. } => false,
            Pattern::Ident { name, .. } => name != "None",
            Pattern::Enum { fields, .. } => fields.iter().any(Self::pattern_reads_payload),
            Pattern::Or { patterns, .. } => patterns.iter().any(Self::pattern_reads_payload),
            _ => true,
        }
    }

    /// Tag OR-ed into the file id under which an expression's checked type is exported to the
    /// MIR (see `exported_expr_types`); keeps those records apart from the `let` records, which
    /// share the map, while the module's own file id keeps two modules apart.
    pub const EXPR_TYPE_FILE: u32 = 1 << 31;

    /// Tag OR-ed into the file id under which the type of a call used as a method receiver is exported.
    pub const RECV_TYPE_FILE: u32 = 1 << 30;

    /// Tag OR-ed into the file id under which an `if` / `match` whose integer type the context
    /// gives is marked (follow-up 17, see `ctx_join_keys`).
    pub const JOIN_CTX_FILE: u32 = 1 << 29;

    /// Tag OR-ed into the file id under which an unannotated parameter's
    /// inferred type is exported (G4 round 28, written back into the AST).
    pub const PARAM_TYPE_FILE: u32 = 1 << 28;

    /// The map key of an exported record for the expression at `sp` under `tag`.
    pub fn export_key(tag: u32, sp: Span) -> Span {
        Span::new(sp.file_id | tag, sp.start, sp.end)
    }

    /// `std::result::to_array(r)` returns `[T]` with `T` in no parameter (its `r`
    /// is a bare `Result`), so nothing binds `T` -- but the argument's own
    /// `Result<T, E>` says what it is. Bind it, so an index / `for` / formatter
    /// over the result is typed, not an erased i64 element that prints as a raw
    /// pointer. The `let`-binding form stays rejected (E0110, see
    /// `report_unbindable_generic_call`): only a use of the call's value is typed here.
    fn bind_to_array_element(&mut self, expr: &Expr, ty: &Type) {
        let arg = match expr {
            Expr::FnCall { callee, args, .. } if args.len() == 1 => match callee.as_ref() {
                Expr::Identifier { name, .. } if name == "to_array" => &args[0],
                _ => return,
            },
            Expr::StaticMethodCall { method, args, .. } if method == "to_array" && args.len() == 1 => {
                &args[0]
            }
            _ => return,
        };
        if !is_stdlib_fn("to_array") {
            return;
        }
        let arg_ty = match arg {
            Expr::Identifier { name, .. } => self.env.lookup_var(name).cloned(),
            Expr::FieldAccess { .. } | Expr::IndexAccess { .. } => {
                self.access_types.get(&arg.span()).cloned()
            }
            _ => self.call_types.get(&arg.span()).map(|(t, _)| t.clone()),
        };
        let (Some(arg_ty), Type::Array { element, .. }) = (arg_ty, self.engine.resolve(ty)) else {
            return;
        };
        if !matches!(*element, Type::Var(_)) {
            return;
        }
        if let Type::Result { ok, .. } = self.engine.resolve(&arg_ty) {
            if !matches!(self.engine.resolve(&ok), Type::Var(_) | Type::Error)
                && self.engine.unify(&element, &ok, expr.span()).is_ok()
            {
                self.forced_export_spans.insert(expr.span());
                self.exported_expr_types
                    .push((expr.span(), ty.clone(), self.generic_scope_depth > 0));
            }
        }
    }

    /// Builtin method sugar: `recv.f(args)` on a builtin receiver is the call
    /// `f(recv, args)` of the global builtin `f` (see `builtin_methods.rs`).
    /// Returns the call's type when the sugar applies, and records the call site
    /// so `elaborate_builtin_methods` rewrites it; `None` leaves the method call to
    /// the ordinary resolution and its E0107.
    ///
    /// The receiver was typed once by the caller. The call is checked by the one
    /// code path every call goes through, by synthesizing the ordinary call and
    /// handing it the receiver's type for its first argument, so the argument
    /// rules, the capability row, the `@pure` rule and the exported types are the
    /// global call's own, not a second implementation of them.
    fn try_builtin_method_sugar(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[Expr],
        span: Span,
        recv: &Type,
    ) -> Option<Type> {
        if !is_builtin_method_name(method) || !builtin_accepts_receiver(method, recv) {
            return None;
        }
        // A builtin that carries authority is never spelled as a method: the
        // sugar must not be a way to reach one. (None of the list does; this is
        // the guard for the next edit of the list.)
        if kryos_capabilities::required_capability_for_builtin(method).is_some() {
            return None;
        }
        // The receiver's own method wins. A method declared for a builtin type
        // cannot be called with method syntax yet, so the spelling steps aside
        // (E0107 with a note) rather than call the builtin where the program
        // wrote its own method.
        if self.user_impl_for_builtin_receiver(method, recv).is_some() {
            return None;
        }
        // The plain name must still mean the builtin here. A variable of that
        // name, a function declared or imported with it, or an enum variant named
        // so (a bare `f(..)` is lowered as the variant) would capture the
        // rewritten call: that is E0107 with a note, not a different call.
        if self.builtin_name_shadow(method).is_some() {
            return None;
        }
        let param_count = match self.env.lookup_function(method) {
            Some(sig) if sig.own_cap_var == self.builtin_cap_var => sig.params.len(),
            _ => return None,
        };
        if param_count == 0 {
            return None;
        }
        if args.len() + 1 != param_count {
            let want = param_count - 1;
            self.error(
                format!(
                    "method `{method}` expects {want} argument{}, found {}",
                    if want == 1 { "" } else { "s" },
                    args.len()
                ),
                span,
            );
            return Some(Type::Error);
        }
        let mut call_args: Vec<Expr> = Vec::with_capacity(args.len() + 1);
        call_args.push(object.clone());
        call_args.extend(args.iter().cloned());
        let first_arg_addr = call_args.as_ptr() as usize;
        let call = Expr::FnCall {
            callee: Box::new(Expr::Identifier {
                name: method.to_string(),
                span: callee_span(span),
            }),
            args: call_args,
            span,
        };
        let outer_pending = self
            .pretyped_first_arg
            .replace((first_arg_addr, recv.clone()));
        let ty = self.infer_expr(&call);
        self.pretyped_first_arg = outer_pending;
        self.builtin_sugar.insert(SugarKey {
            decl: self.cur_decl_addr,
            span,
            method: method.to_string(),
            nargs: args.len(),
        });
        Some(ty)
    }

    /// The note an E0107 on a builtin's method spelling carries: why this receiver
    /// does not get the sugar.
    fn builtin_method_refusal(&self, method: &str, recv: &Type) -> String {
        if matches!(recv, Type::Struct { .. } | Type::Enum { .. }) {
            return format!(
                "`{method}` is a global builtin; its method spelling exists only on builtin receivers (str, arrays, maps, numbers), and `{recv}` is a user type -- define a `{method}` method on it, or call a function that takes it"
            );
        }
        if matches!(recv, Type::Var(_)) {
            return format!(
                "the receiver's type is not known here, so `{method}` cannot be resolved as the builtin -- annotate the receiver (for example `s: str`), or write `{method}(value, ...)`"
            );
        }
        if let Some(target) = self.user_impl_for_builtin_receiver(method, recv) {
            return format!(
                "`{recv}` has a method `{method}` declared in this program (`impl .. for {target}`), and a method declared on a builtin type cannot be called with method syntax yet; the builtin `{method}` is deliberately not used in its place -- call the builtin as `{method}(value, ...)`, or rename the method"
            );
        }
        if builtin_accepts_receiver(method, recv) {
            match self.builtin_name_shadow(method) {
                Some(NameShadow::Variable) => {
                    return format!(
                        "`{method}` is shadowed here by a variable of that name; the method spelling means the builtin only while the builtin is not shadowed -- rename the variable"
                    );
                }
                Some(NameShadow::Variant(en)) => {
                    return format!(
                        "`{method}` is shadowed here by the enum variant `{en}.{method}`: a bare `{method}(..)` is lowered as that variant, so the builtin cannot be reached by this name in this program -- rename the variant"
                    );
                }
                Some(NameShadow::Function) | None => {}
            }
            return format!(
                "`{method}` is shadowed here by a function of that name declared or imported in this program; the method spelling means the builtin only while the builtin is not shadowed -- rename or do not import that function, or call it as `{method}(value, ...)`"
            );
        }
        let takes = match method {
            "len" | "contains" => "a str, an array or a map",
            "push" | "pop" | "sort" | "reverse" => "an array",
            "join" => "an array of str",
            "abs" => "a number",
            "to_string" => "a str, a number, a bool, a char, an array, a map or a tuple",
            _ => "a str",
        };
        format!(
            "the builtin `{method}` takes {takes} as its first argument, not `{recv}`, so `{method}(value, ...)` is rejected too"
        )
    }

    /// The target name of an `impl` block (inherent, or for a trait) of this
    /// program that declares a method called `method` for the builtin receiver
    /// type `recv`, if there is one.
    ///
    /// A method declared for a builtin type cannot be called with method syntax
    /// yet (`impl i64 { fn double(self) .. }` then `n.double()` is E0107, as is
    /// every other name), so the builtin spelling must not take its place for the
    /// names it shares with a builtin: `impl Meas for str { fn len(self) .. }` and
    /// `s.len()` would otherwise call the builtin `len` where the program wrote
    /// its own method, with no error at all. The match is by the kind of type the
    /// impl names: `str` and its aliases `string` / `String`, a number, `bool` or
    /// `char` by name, `map` / `Map`, and a `type` alias of any of them (the only
    /// way to name an array or a tuple). A struct or enum of that name is a user
    /// type, not a builtin receiver.
    fn user_impl_for_builtin_receiver(&self, method: &str, recv: &Type) -> Option<String> {
        self.env
            .impl_targets_with_method(method)
            .into_iter()
            .find(|target| {
                if self.env.lookup_struct(target).is_some()
                    || self.env.lookup_enum(target).is_some()
                {
                    return false;
                }
                match self.builtin_type_of_impl_target(target) {
                    Some(named) => same_receiver_kind(&named, recv),
                    // A target that names no struct, enum, alias or builtin is a
                    // type parameter (`impl<T> Meas for T`, bounded or not) or
                    // something else that may cover the receiver. Fail closed:
                    // never guess whether the bound holds.
                    None => true,
                }
            })
    }

    /// The builtin type an `impl` target name stands for, if it stands for one.
    fn builtin_type_of_impl_target(&self, target: &str) -> Option<Type> {
        if self.env.lookup_struct(target).is_some() || self.env.lookup_enum(target).is_some() {
            return None;
        }
        if let Some(aliased) = self.type_alias_types.get(target) {
            return Some(self.engine.resolve(aliased));
        }
        match target {
            "Map" | "map" => Some(Type::Map {
                key: Box::new(Type::Error),
                value: Box::new(Type::Error),
            }),
            _ => Type::from_name(target),
        }
    }

    /// What, if anything, makes the plain name `method` mean something other
    /// than the global builtin at a call: a variable, a function declared or
    /// imported with that name (the program has one flat namespace), or an enum
    /// variant (a bare `method(..)` is lowered as the variant's constructor).
    fn builtin_name_shadow(&self, method: &str) -> Option<NameShadow> {
        if self.env.lookup_var(method).is_some() {
            return Some(NameShadow::Variable);
        }
        if let Some(sig) = self.env.lookup_function(method) {
            if sig.own_cap_var != self.builtin_cap_var {
                return Some(NameShadow::Function);
            }
        }
        if is_shadowed_builtin(method) {
            return Some(NameShadow::Function);
        }
        self.env
            .find_enum_by_variant(method)
            .map(|def| NameShadow::Variant(def.name.clone()))
    }

    /// The recorded range of the expression at `span` (`Unk` when there is none).
    fn rv_at(&self, span: Span) -> RVal {
        if let Some(rv) = self.ranges.get(&span) {
            return rv.clone();
        }
        // No literal in it: any value of its integer type (the D1 type of a binary operation
        // first: `u8 + 1` is a `u8` here although the type engine says `i64`).
        let r = match self.d1_types.get(&span) {
            Some(t) => range::int_range(t),
            None => self.int_tys.get(&span).copied(),
        };
        match r {
            Some(r) => RVal::UnkInt(r),
            // A container with no literal in it: any value of its own type, element by element
            // (a call's `(i64, i64)` result inside `{"k": big()}` or `Some(big())`).
            None => match self.cont_tys.get(&span) {
                Some(t) => Self::rv_of_type(&self.engine.resolve(t), 0),
                None => RVal::Unk,
            },
        }
    }

    fn int_val(&self, span: Span) -> Option<Iv> {
        match self.ranges.get(&span) {
            Some(RVal::Int(iv)) => Some(iv.clone()),
            _ => None,
        }
    }

    /// The value of a block: its last statement when that is an expression (`Unk` when the
    /// expression has no recorded range), a trailing `if` / `else` or `try` / `catch` statement
    /// (the join of its branches: such a tail is a statement node, never typed as an expression),
    /// `None` for a block that ends in another statement or diverges.
    /// The widest literal type at a join (array elements, `if` / `match` arms): when the value
    /// joined into `slot` carries a literal above i64::MAX (a u64 by its own value), every i64
    /// position of `slot` that `next` has as a u64 becomes u64, structurally (`[i64]` + `[u64]`,
    /// `Option<i64>` + `Option<u64>`). A join with no such literal keeps the first arm's type.
    fn widen_join(&mut self, slot: &Type, next: &Type, next_rv: &Option<RVal>) -> Type {
        if !next_rv.as_ref().is_some_and(range::has_big) {
            return slot.clone();
        }
        self.widen_big(slot, next)
    }

    fn record_let_type(&mut self, span: Span, ty: Type) {
        if let Some(prev) = self.resolved_let_types.insert(span, ty) {
            self.let_type_collisions.push((span, prev));
        }
    }

    /// Follow-ups 15 and 17: the integer type of a join (array elements, `if` branches, `match`
    /// arms) is order-independent. The parts that are not literal-only decide it and the
    /// literal-only parts take it (each literal must fit, E0111), so `[1, b]`, `[b, 1]`,
    /// `if c { 5 } else { b }` and `if c { b } else { 5 }` with `b: u8` are all u8. Two different
    /// integer types among the deciding parts, with no annotation, is E0100. `None`: no typed
    /// integer part, or the error was reported.
    fn typed_int_join(&mut self, kind: JoinKind, parts: &[JoinPart<'_>], tys: &[Type]) -> Option<Type> {
        let mut found: Option<(Type, Span)> = None;
        for (p, t) in parts.iter().zip(tys.iter()) {
            if p.is_int_literal_like() {
                continue;
            }
            let r = self.engine.resolve(t);
            if !r.is_integer() {
                continue;
            }
            match &found {
                None => found = Some((r, p.span())),
                Some((f, fsp)) if *f != r => {
                    let (a, b) = (format!("{f:?}").to_lowercase(), format!("{r:?}").to_lowercase());
                    let (what, one, target) = match kind {
                        JoinKind::Array => ("array elements", "element", "the array's element type"),
                        JoinKind::If => ("`if` branches", "branch", "the binding's type"),
                        JoinKind::Match => ("`match` arms", "arm", "the binding's type"),
                    };
                    let note = match kind {
                        JoinKind::Array => format!(
                            "write the element type (`let xs: [{a}] = ...` or `let xs: [{b}] = ...`), or convert one element with `as`"
                        ),
                        _ => format!(
                            "write the type (`let x: {a} = ...` or `let x: {b} = ...`), or convert one {one} with `as`"
                        ),
                    };
                    self.diagnostics.push(
                        Diagnostic::error(format!(
                            "type mismatch: {what} have different integer types `{a}` and `{b}`; annotate {target}"
                        ))
                        .with_label(p.span(), format!("this {one} is `{b}`"))
                        .with_label(*fsp, format!("this {one} is `{a}`"))
                        .with_note(note)
                        .with_code(kryos_errors::codes::E0100),
                    );
                    return None;
                }
                Some(_) => {}
            }
        }
        let (t, _) = found?;
        for p in parts {
            if p.is_int_literal_like() {
                match p {
                    JoinPart::Expr(e) => self.check_int_literal_range(&t, e, e.span()),
                    JoinPart::Block(b) => self.check_block_lit_range(&t, b),
                }
            }
        }
        Some(t)
    }

    /// E0111 for the literal value of a literal-only block that takes the integer type `t`.
    fn check_block_lit_range(&mut self, t: &Type, b: &Block) {
        match b.stmts.last() {
            Some(Stmt::Expr { expr, .. }) => self.check_int_literal_range(t, expr, expr.span()),
            Some(Stmt::If { then_block, elif_clauses, else_block: Some(else_block), .. }) => {
                self.check_block_lit_range(t, then_block);
                for (_, eb) in elif_clauses {
                    self.check_block_lit_range(t, eb);
                }
                self.check_block_lit_range(t, else_block);
            }
            _ => {}
        }
    }

    fn widen_big(&self, slot: &Type, next: &Type) -> Type {
        let a = self.engine.resolve(slot);
        let b = self.engine.resolve(next);
        match (&a, &b) {
            (Type::I64, Type::U64) => Type::U64,
            (Type::Array { element: e1, size }, Type::Array { element: e2, .. }) => {
                Type::Array { element: Box::new(self.widen_big(e1, e2)), size: *size }
            }
            (Type::Set { element: e1 }, Type::Set { element: e2 }) => {
                Type::Set { element: Box::new(self.widen_big(e1, e2)) }
            }
            (Type::Option { inner: i1 }, Type::Option { inner: i2 }) => {
                Type::Option { inner: Box::new(self.widen_big(i1, i2)) }
            }
            (Type::Result { ok: o1, err: r1 }, Type::Result { ok: o2, err: r2 }) => Type::Result {
                ok: Box::new(self.widen_big(o1, o2)),
                err: Box::new(self.widen_big(r1, r2)),
            },
            (Type::Tuple { elements: x }, Type::Tuple { elements: y }) if x.len() == y.len() => Type::Tuple {
                elements: x.iter().zip(y.iter()).map(|(p, q)| self.widen_big(p, q)).collect(),
            },
            (Type::Map { key: k1, value: v1 }, Type::Map { key: k2, value: v2 }) => Type::Map {
                key: Box::new(self.widen_big(k1, k2)),
                value: Box::new(self.widen_big(v1, v2)),
            },
            (Type::Enum { name: n1, generics: g1 }, Type::Enum { name: n2, generics: g2 })
                if n1 == n2 && g1.len() == g2.len() =>
            {
                Type::Enum {
                    name: n1.clone(),
                    generics: g1.iter().zip(g2.iter()).map(|(p, q)| self.widen_big(p, q)).collect(),
                }
            }
            (Type::Struct { name: n1, generics: g1 }, Type::Struct { name: n2, generics: g2 })
                if n1 == n2 && g1.len() == g2.len() =>
            {
                Type::Struct {
                    name: n1.clone(),
                    generics: g1.iter().zip(g2.iter()).map(|(p, q)| self.widen_big(p, q)).collect(),
                }
            }
            _ => slot.clone(),
        }
    }

    fn block_rv(&mut self, block: &Block) -> Option<RVal> {
        if block_diverges(block) {
            return None;
        }
        match block.stmts.last()? {
            Stmt::Expr { expr, .. } => Some(self.rv_at(expr.span())),
            Stmt::If { then_block, elif_clauses, else_block: Some(else_blk), .. } => {
                let mut acc = self.block_rv(then_block);
                for (_, b) in elif_clauses {
                    let v = self.block_rv(b);
                    acc = Self::join_opt(acc, v);
                }
                let v = self.block_rv(else_blk);
                Self::join_opt(acc, v)
            }
            Stmt::TryCatch { try_block, catch_block, .. } => {
                let a = self.block_rv(try_block);
                let b = self.block_rv(catch_block);
                Self::join_opt(a, b)
            }
            _ => None,
        }
    }

    fn join_opt(acc: Option<RVal>, next: Option<RVal>) -> Option<RVal> {
        match (acc, next) {
            (Some(a), Some(b)) => Some(range::join(a, b)),
            (a, None) => a,
            (None, b) => b,
        }
    }

    /// THE range rule (see `range.rs`): record, bottom-up, the literal-derived values the freshly
    /// typed expression can produce. The kinds that carry a value: literals, `-`, containers, struct
    /// literals, constructors, blocks, `if` / `match` (the join of their arms), a call of a generic
    /// function (its arguments pass through), an index / field read of such a value. Binary
    /// operators record theirs in `check_binary_op`, which knows the operand types. Everything else
    /// (variables, other calls, an `as` cast: explicit truncation) has no range: any value of its
    /// type.
    fn record_range(&mut self, expr: &Expr) {
        let rv: Option<RVal> = match expr {
            Expr::IntLiteral { value, span } => {
                let mut iv = Iv::lit((*value as u64) as i128, *span);
                // the magnitude under a unary minus (`-9223372036854775808`) is no u64 value
                if self.neg_literal == Some(*span) {
                    (iv.fix, iv.big) = (None, false);
                }
                Some(RVal::Int(iv))
            }
            Expr::UnaryOp { op: UnOp::Neg, operand, span } => match { self.neg_u64_cast(operand, *span); self.narrow_neg(operand, *span); self.ranges.get(&operand.span()).cloned() } {
                // The negation of a constant operation, or of a negated constant, is a constant
                // operation too (`-(-9223372036854775808)` overflows i64). A negated literal
                // (`-9223372036854775808`) is how a negative constant is written: its value.
                Some(RVal::Int(iv)) if iv.k.is_some() || iv.fix.is_some() || (iv.neg && iv.konst().is_some()) => {
                    range::fold_unary(range::KOp::Neg, &iv, *span).map(|k| self.konst_rv(k, &[&iv]))
                }
                Some(RVal::Int(iv)) => Some(RVal::Int(Iv {
                    lo: -iv.hi,
                    hi: -iv.lo,
                    lo_sp: iv.hi_sp,
                    hi_sp: iv.lo_sp,
                    direct: iv.direct,
                    any: iv.any,
                    urange: iv.urange.map(|(l, h)| (-h, -l)),
                    neg: true,
                    k: None,
                    fix: iv.fix,
                    big: iv.big,
                })),
                _ => None,
            },
            Expr::Lambda { body, .. } => self.ranges.get(&body.span()).cloned().map(|r| RVal::Closure(Box::new(r))),
            // A top-level integer constant is a constant operand of its declared type.
            Expr::Identifier { name, span } if self.env.is_global_var(name) => {
                self.global_konsts.get(name).map(|&(v, u)| RVal::Int(Iv::of_const(v, u, *span)))
            }
            // A binary operator's range is computed where its operand types are known.
            Expr::BinaryOp { .. } => return,
            Expr::TupleLiteral { elements, .. } => {
                Some(RVal::Tup(elements.iter().map(|e| self.rv_at(e.span())).collect()))
            }
            Expr::ArrayLiteral { elements, .. } => {
                let mut acc: Option<RVal> = None;
                for e in elements {
                    acc = Self::join_opt(acc, Some(self.rv_at(e.span())));
                }
                Some(RVal::Arr(Box::new(acc.unwrap_or(RVal::Unk))))
            }
            Expr::MapLiteral { entries, .. } => {
                let (mut k, mut v): (Option<RVal>, Option<RVal>) = (None, None);
                for (ke, ve) in entries {
                    k = Self::join_opt(k, Some(self.rv_at(ke.span())));
                    v = Self::join_opt(v, Some(self.rv_at(ve.span())));
                }
                Some(RVal::Map(Box::new(k.unwrap_or(RVal::Unk)), Box::new(v.unwrap_or(RVal::Unk))))
            }
            Expr::StructLiteral { name, fields, .. } => Some(RVal::Struct(
                name.clone(),
                fields.iter().map(|(n, e)| (n.clone(), self.rv_at(e.span()))).collect(),
            )),
            Expr::FnCall { callee, args, .. } => {
                let argv: Vec<RVal> = args.iter().map(|e| self.rv_at(e.span())).collect();
                match callee.as_ref() {
                    // A call through a function VALUE (a local, a parameter, a field
                    // read into a local) is no constructor: its result is any value of
                    // its return type, so `let y: u8 = g(200)` with `g: fn(i64) -> i64`
                    // is judged like `dbl(200)` (it printed 144, ledger G1-verify-2 #3).
                    Expr::Identifier { name, .. }
                        if self.env.lookup_var(name).is_some()
                            && !matches!(name.as_str(), "Some" | "some" | "Ok" | "Err") =>
                    {
                        None
                    }
                    Expr::Identifier { name, .. } => {
                        if matches!(name.as_str(), "Some" | "some" | "Ok" | "Err")
                            || self.env.lookup_function(name).is_none()
                        {
                            Some(RVal::Ctor(name.clone(), argv))
                        } else if let Some(rv) = self.fold_builtin(name, &argv, expr.span()) {
                            Some(rv)
                        } else {
                            self.passthrough(name, &argv)
                        }
                    }
                    Expr::FieldAccess { object, field, .. }
                        if matches!(field.as_str(), "Some" | "Ok" | "Err")
                            && matches!(object.as_ref(), Expr::Identifier { name, .. } if name == "Option" || name == "Result") =>
                    {
                        Some(RVal::Ctor(field.clone(), argv))
                    }
                    _ => None,
                }
            }
            Expr::StaticMethodCall { method, args, .. } => {
                Some(RVal::Ctor(method.clone(), args.iter().map(|e| self.rv_at(e.span())).collect()))
            }
            // `Enum.Variant(x)` parses as a method call on the capitalized enum name.
            Expr::MethodCall { object, method, args, .. }
                if matches!(object.as_ref(), Expr::Identifier { name, .. } if name.starts_with(|c: char| c.is_ascii_uppercase())) =>
            {
                Some(RVal::Ctor(method.clone(), args.iter().map(|e| self.rv_at(e.span())).collect()))
            }
            // The builtin method spelling of a passthrough builtin (`x.abs()` is `abs(x)`,
            // `x.min(y)` is `min(x, y)`): the receiver's range is the call's.
            Expr::MethodCall { object, method, args, .. }
                if matches!(self.ranges.get(&object.span()), Some(RVal::Int(_)))
                    && ((method == "abs" && args.is_empty()) || (matches!(method.as_str(), "min" | "max") && args.len() == 1)) =>
            {
                let mut rv = self.rv_at(object.span());
                let mut argv = vec![rv.clone()];
                argv.extend(args.iter().map(|a| self.rv_at(a.span())));
                if let Some(k) = self.fold_builtin_konst(method, &argv, expr.span()) {
                    rv = k;
                } else if method == "abs" {
                    if let RVal::Int(iv) = &rv {
                        rv = RVal::Int(range::abs_iv(iv));
                    }
                } else {
                    let other = self.rv_at(args[0].span());
                    rv = match (&rv, &other) {
                        (RVal::Int(a), RVal::Int(b)) => match range::minmax_iv(method == "min", a, b) {
                            Some(iv) => RVal::Int(iv),
                            None => range::join(rv, other),
                        },
                        _ => range::join(rv, other),
                    };
                }
                Some(rv)
            }
            Expr::Block { block, .. } | Expr::UnsafeBlock { body: block, .. } => self.block_rv(block),
            Expr::IfExpr { then_branch, else_branch: Some(else_blk), .. } => {
                Self::join_opt(self.block_rv(then_branch), self.block_rv(else_blk))
            }
            Expr::MatchExpr { arms, .. } => {
                let mut acc: Option<RVal> = None;
                for a in arms {
                    if arm_body_diverges(&a.body) {
                        continue;
                    }
                    acc = Self::join_opt(acc, Some(self.rv_at(a.body.span())));
                }
                acc
            }
            Expr::IndexAccess { object, .. } => self.ranges.get(&object.span()).and_then(proj_elem),
            Expr::FieldAccess { object, field, .. } => {
                self.ranges.get(&object.span()).and_then(|rv| proj_field(rv, field))
            }
            _ => None,
        };
        // A negative constant joined with a literal above i64::MAX at one position (array
        // element, `if` / `match` arm): no integer type holds both.
        if let (Some(rv), true) = (
            &rv,
            matches!(expr, Expr::ArrayLiteral { .. } | Expr::IfExpr { .. } | Expr::MatchExpr { .. }),
        ) {
            if range::mixes_neg_big(rv) {
                let kid_rvs: Vec<Option<RVal>> = match expr {
                    Expr::ArrayLiteral { elements, .. } => {
                        elements.iter().map(|e| self.ranges.get(&e.span()).cloned()).collect()
                    }
                    Expr::IfExpr { then_branch, else_branch: Some(else_blk), .. } => {
                        vec![self.block_rv(then_branch), self.block_rv(else_blk)]
                    }
                    Expr::MatchExpr { arms, .. } => {
                        arms.iter().map(|a| self.ranges.get(&a.body.span()).cloned()).collect()
                    }
                    _ => Vec::new(),
                };
                let kids_mix = kid_rvs.iter().any(|k| k.as_ref().is_some_and(range::mixes_neg_big));
                if !kids_mix && self.lit_range_reported.insert(expr.span()) {
                    self.diagnostics.push(
                        Diagnostic::error(
                            "type mismatch: a negative constant is joined with an integer literal above i64::MAX (a u64): no integer type holds both (out of range for `u64` and for `i64`)".to_string(),
                        )
                        .with_label(expr.span(), "negative value and u64 literal in one join")
                        .with_note("give every element / branch the same signedness: drop the minus, or use a value that fits i64".to_string())
                        .with_code(kryos_errors::codes::E0111),
                    );
                }
            }
        }
        match rv {
            Some(RVal::Unk) | None => {
                self.ranges.remove(&expr.span());
            }
            Some(rv) => {
                self.ranges.insert(expr.span(), rv);
            }
        }
    }

    /// The value of a call of the generic function `name`: each generic parameter `T` of the
    /// declaration is bound to the join of what the arguments pass for it (directly, or through
    /// array / tuple / map / `Option` / `Result` elements), and the return type is rebuilt from
    /// those bindings (`fn pass<T>(x: T) -> T`, `fn lst<T>(xs: [T]) -> T`, `min` / `max`).
    fn passthrough(&self, name: &str, argv: &[RVal]) -> Option<RVal> {
        let sig = self.env.lookup_function(name)?;
        if sig.generic_var_ids.is_empty() {
            return None;
        }
        let gen = sig.generic_var_ids.clone();
        let ret = sig.ret.clone();
        let mut binds: std::collections::HashMap<u32, RVal> = std::collections::HashMap::new();
        for (i, (_, pt)) in sig.params.iter().enumerate() {
            if let Some(rv) = argv.get(i) {
                extract_binds(pt, rv, &gen, &mut binds);
            }
        }
        build_ret(&ret, &binds)
    }

    /// The integer width rule at its one place: the expression at `span` flows into a slot of
    /// type `slot`. Its recorded range is compared to the slot type; an integer value that does not
    /// fit a narrower slot is E0111, wherever the slot is (tuple element, array / map element,
    /// struct field, payload, argument, return, operand). Walks the recorded shape against the
    /// slot's shape with an explicit worklist, so no nesting depth can overflow the native stack
    /// or be skipped.
    fn flow_lit(&mut self, slot: &Type, span: Span) {
        // v1.4 decision 1: a value with no literal in it carries its whole type's range, so a
        // slot that cannot hold every value of that type is an implicit narrowing (E0100).
        let root = match self.ranges.get(&span) {
            Some(rv) => rv.clone(),
            None if self.lit_like_spans.contains(&span) || self.builtin_arg_spans.contains(&span) => return,
            None => self.rv_at(span),
        };
        // A container value: every element position with no literal range is any value of its
        // element type, so `(u64, u64)` into `(i64, i64)` is the same narrowing as a scalar.
        let root = match self.cont_tys.get(&span).map(|t| self.engine.resolve(t)) {
            Some(t) => Self::fill_rv(root, &t, 0),
            None => root,
        };
        let mut work: Vec<(Type, &RVal)> = vec![(slot.clone(), &root)];
        while let Some((t, rv)) = work.pop() {
            let slot = self.engine.resolve(&t);
            match rv {
                RVal::UnkInt(r) => self.check_narrowing(&slot, *r, span),
                RVal::Unk | RVal::Closure(_) => {}
                RVal::Int(iv) => {
                    // v1.4 decision 1: the non-literal part of a join (`if c { x } else { 1 }`) is
                    // any value of its own type, judged like any other value.
                    if let (true, Some(u)) = (iv.any, iv.urange) {
                        self.check_narrowing(&slot, u, span);
                    }
                    self.check_iv(&slot, iv)
                }
                RVal::Alt(alts) => {
                    for a in alts {
                        work.push((slot.clone(), a));
                    }
                }
                RVal::Arr(e) => {
                    if let Type::Array { element, .. } = &slot {
                        work.push(((**element).clone(), e));
                    }
                }
                RVal::Tup(elems) => match &slot {
                    Type::Tuple { elements } if elements.len() == elems.len() => {
                        for (t, e) in elements.iter().zip(elems.iter()) {
                            work.push((t.clone(), e));
                        }
                    }
                    Type::Array { element, .. } => {
                        for e in elems.iter() {
                            work.push(((**element).clone(), e));
                        }
                    }
                    _ => {}
                },
                RVal::Map(k, v) => {
                    if let Type::Map { key, value } = &slot {
                        work.push(((**key).clone(), k));
                        work.push(((**value).clone(), v));
                    }
                }
                RVal::Struct(name, fields) => {
                    if let Type::Struct { name: sn, generics } = &slot {
                        if sn == name && !generics.is_empty() {
                            let def_fields: Vec<(String, Type)> =
                                self.env.lookup_struct(name).map(|d| d.fields.clone()).unwrap_or_default();
                            for (fname, fv) in fields.iter() {
                                if let Some((_, fty)) = def_fields.iter().find(|(n, _)| n == fname) {
                                    let inst = self.substitute_struct_generics(name, generics, fty);
                                    work.push((inst, fv));
                                }
                            }
                        }
                    }
                }
                RVal::Ctor(variant, args) => {
                    let inner = match (&slot, variant.as_str()) {
                        (Type::Option { inner }, "Some" | "some") => Some((**inner).clone()),
                        (Type::Result { ok, .. }, "Ok") => Some((**ok).clone()),
                        (Type::Result { err, .. }, "Err") => Some((**err).clone()),
                        _ => None,
                    };
                    if let (Some(t), Some(a)) = (inner, args.first()) {
                        work.push((t, a));
                    } else if let Type::Enum { name, generics } = &slot {
                        // A user (or stdlib) enum payload constructor: each argument meets its
                        // payload type under the slot's instance.
                        let variant = variant.rsplit("::").next().unwrap_or(variant).to_string();
                        let ftys: Option<Vec<Type>> = self
                            .env
                            .lookup_enum(name)
                            .and_then(|d| d.variants.iter().find(|(vn, _)| *vn == variant).map(|(_, f)| f.clone()));
                        if let Some(ftys) = ftys {
                            if ftys.len() == args.len() {
                                for (fty, a) in ftys.iter().zip(args.iter()) {
                                    let inst = self.substitute_enum_generics(name, generics, fty);
                                    work.push((inst, a));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// D1 for one binary operator: judge each literal-derived operand against the other operand's
    /// type, and compute the range of an arithmetic result. The result type follows D1: a literal
    /// that fits the narrow operand keeps its width (ordinary arithmetic: no range, it wraps like
    /// any `u8` sum); one that does not fit widens the operation to 64 bits, so the result is the
    /// interval of the operands' values, which the slot check compares to the slot. Two
    /// literal-derived operands combine exactly. A result no `i64` holds is ordinary 64-bit overflow.
    fn binop_range(&mut self, op: BinOp, span: Span, l: Span, r: Span, lt: &Type, rt: &Type) -> Option<RVal> {
        let cmp = matches!(op, BinOp::Eq | BinOp::Neq | BinOp::Lt | BinOp::Gt | BinOp::LtEq | BinOp::GtEq);
        let aop = match op {
            BinOp::Add => Some(Arith::Add),
            BinOp::Sub => Some(Arith::Sub),
            BinOp::Mul => Some(Arith::Mul),
            BinOp::Div => Some(Arith::Div),
            BinOp::Mod => Some(Arith::Mod),
            BinOp::BitAnd => Some(Arith::And),
            BinOp::BitOr => Some(Arith::Or),
            BinOp::BitXor => Some(Arith::Xor),
            BinOp::Shl => Some(Arith::Shl),
            BinOp::Shr => Some(Arith::Shr),
            _ => None,
        };
        let shift = matches!(aop, Some(Arith::Shl | Arith::Shr));
        // v1.4 decision 1: only a comparison widens past a narrow operand (`a == 300` is a
        // 64-bit compare); arithmetic with a literal that does not fit the operand is E0111
        // (`x + 300` with `x: u8`), never a silent widening.
        let widenable = cmp;
        let lt = match self.d1_types.get(&l) {
            Some(t) => t.clone(),
            None => self.engine.resolve(lt),
        };
        let rt = match self.d1_types.get(&r) {
            Some(t) => t.clone(),
            None => self.engine.resolve(rt),
        };
        let mut li = self.int_val(l);
        let mut ri = self.int_val(r);
        // v1.4 decision 1: two typed integer operands meet in the wider type only when that
        // type holds every value of both (`i8 + i64`, `u8 + i64`); `u64 + i64` or `i8 + u16`
        // has no such type and would silently reinterpret one side (E0100).
        if !shift && (cmp || aop.is_some()) && li.is_none() && ri.is_none() {
            if let (Some(a), Some(b)) = (range::int_range(&lt), range::int_range(&rt)) {
                if !range::fits(a, b) && !range::fits(b, a) && self.lit_range_reported.insert(span) {
                    self.diagnostics.push(
                        Diagnostic::error(format!(
                            "type mismatch: `{lt}` and `{rt}` operands have no common integer type (each has values the other cannot hold)"
                        ))
                        .with_label(span, format!("`{lt}` combined with `{rt}`"))
                        .with_note("convert one side explicitly with `as`, choosing the type the operation should use".to_string())
                        .with_code(kryos_errors::codes::E0100),
                    );
                }
            }
        }
        let is_k = |iv: &Option<Iv>| iv.as_ref().is_some_and(|i| i.konst().is_some());
        let both_konst = aop.is_some() && is_k(&li) && is_k(&ri);
        if !both_konst {
            // A constant operation next to a varying operand takes that operand's type: computed
            // as u64 beside a u64 (`x + 18446744073709551615 / 2`, `x == ..`), as i64 otherwise.
            // A shift's AMOUNT beside a u64 value is a u64 operation too (`x >> (2^64-1 % 64)`);
            // the shifted value never takes the amount's type. From here on it is its value.
            for (side, (iv, other_ty)) in [(&mut li, &rt), (&mut ri, &lt)].into_iter().enumerate() {
                let Some(k) = iv.as_ref().and_then(|i| i.k) else { continue };
                let key = (self.cur_decl_addr, k.root);
                let unsigned = (!shift || side == 1) && matches!(other_ty, Type::U64);
                let v = self.resolve_konst(key, &k, unsigned);
                if let Some(i) = iv.as_mut() {
                    if let Some(v) = v {
                        (i.lo, i.hi) = (v, v);
                    }
                    i.k = None;
                }
            }
        }
        // The D1 type of an arithmetic result (as the MIR types it): a literal-derived operand
        // that fits the other (narrow) operand's type adapts to it, otherwise the wider operand.
        if aop.is_some() && !shift {
            let bits = |t: &Type| match t {
                Type::I8 | Type::U8 => 8u8,
                Type::I16 | Type::U16 => 16,
                Type::I32 | Type::U32 => 32,
                Type::I64 | Type::U64 => 64,
                _ => 0,
            };
            let adapts = |iv: &Option<Iv>, t: &Type| match (iv, range::int_range(t)) {
                (Some(i), Some(tr)) if !i.any => range::fits(tr, (i.lo, i.hi)),
                _ => false,
            };
            // An operand that joins literals with a narrow typed value (`if c { 200 } else { x }`,
            // `x: u8`) is that narrow type when the literals fit it, whatever the engine says.
            let joined_ty = |iv: &Option<Iv>, t: &Type| -> Type {
                if let Some(i) = iv {
                    if let (true, Some(u)) = (i.any, i.urange) {
                        let hull = (i.lo.min(u.0), i.hi.max(u.1));
                        for c in [Type::I8, Type::U8, Type::I16, Type::U16, Type::I32, Type::U32] {
                            if range::int_range(&c).is_some_and(|r| range::fits(r, hull)) {
                                return c;
                            }
                        }
                    }
                }
                t.clone()
            };
            let (lt, rt) = (joined_ty(&li, &lt), joined_ty(&ri, &rt));
            let res = if range::is_narrow(&lt) && adapts(&ri, &lt) {
                Some(lt.clone())
            } else if range::is_narrow(&rt) && adapts(&li, &rt) {
                Some(rt.clone())
            } else if bits(&lt) > 0 && bits(&rt) > 0 {
                Some(if bits(&rt) > bits(&lt) { rt.clone() } else { lt.clone() })
            } else {
                None
            };
            if let Some(t) = res {
                self.d1_types.insert(span, t);
            }
        }
        if li.is_none() && ri.is_none() {
            return None;
        }
        // Every operand a known constant: a constant operation, folded in both types it can be
        // computed in; the context it lands in picks one (`resolve_konst`).
        if both_konst {
            if let (Some(o), Some(a), Some(b)) = (aop, li.as_ref(), ri.as_ref()) {
                let k = range::fold_konst(o, a, b, span)?;
                return Some(self.konst_rv(k, &[a, b]));
            }
        }
        for (side, (iv, other_ty, other_iv)) in [(&li, &rt, &ri), (&ri, &lt, &li)].into_iter().enumerate() {
            let Some(iv) = iv else { continue };
            // A shift result has the type of the value being shifted: only its amount is judged
            // against that type (`a << 300` with `a: u8`), never the shifted literal against the amount's.
            if shift && side == 0 {
                continue;
            }
            if other_iv.is_some() {
                // Two literal-derived operands: no 64-bit type holds a value past the `i64` range
                // (a u64 constant beside them is a u64 comparison).
                let both = if iv.fix == Some(true) || other_iv.as_ref().and_then(|o| o.fix) == Some(true) { Type::U64 } else { Type::I64 };
                self.check_iv(&both, iv);
            } else if range::is_narrow(other_ty) {
                let t = range::int_range(other_ty)?;
                let h = (iv.lo, iv.hi);
                if cmp && iv.konst().is_some() && !range::fits(t, h) && range::fits(range::I64_RANGE, h) {
                    self.warn_cmp_never(op, side == 0, other_ty, iv);
                }
                // A literal above i64::MAX is a u64 (its own type): it widens the operation to
                // u64, the wider operand, exactly as a literal above the narrow range widens it to i64.
                let own_u64 = matches!(if side == 0 { &lt } else { &rt }, Type::U64)
                    && range::int_range(&Type::U64).is_some_and(|u| range::fits(u, h));
                if !widenable || !(range::fits(t, h) || range::fits(range::I64_RANGE, h) || own_u64) {
                    self.check_iv(other_ty, iv);
                }
            } else if matches!(other_ty, Type::I64 | Type::U64) {
                if cmp {
                    // A top-level constant of the other 64-bit type (`K > a`, `K: u64`, `a: i64`) is a
                    // value of its own type, not a literal that must fit this operand: left unjudged as before.
                    if iv.fix.is_some_and(|u| u != matches!(other_ty, Type::U64)) && !iv.big {
                        continue;
                    }
                    self.check_cmp_iv(other_ty, iv);
                } else {
                    self.check_iv(other_ty, iv);
                }
            }
        }
        // A constant shift amount (a literal or a folded constant) beside a varying value must be
        // within 0..=63, exactly as in a fully constant shift: the operation computes at 64 bits,
        // and a larger amount has no defined result (the hardware masks it).
        if shift {
            if let Some(v) = ri.as_ref().and_then(Iv::konst) {
                if !(0..=63).contains(&v) && self.lit_range_reported.insert(r) {
                    self.diagnostics.push(
                        Diagnostic::error(format!(
                            "shift amount `{v}` is out of range for a 64-bit shift (valid range: 0..=63)"
                        ))
                        .with_label(r, "shift amount outside 0..=63")
                        .with_note("a shift computes at 64 bits; shift by an amount below 64".to_string())
                        .with_code(kryos_errors::codes::E0115),
                    );
                }
            }
        }
        if cmp {
            return None;
        }
        let aop = aop?;
        if shift {
            return None;
        }
        // The narrow range of an operand's "any value" part, when it has one: an operand with no
        // literal in it is its type; one that joins a literal with other values is that other part.
        let narrow_rng = |iv: &Option<Iv>, t: &Type| -> Option<(i128, i128)> {
            let from_ty = || if range::is_narrow(t) { range::int_range(t) } else { None };
            match iv {
                None => from_ty(),
                Some(i) if i.any => match i.urange {
                    Some(u) if range::fits((i32::MIN as i128, u32::MAX as i128), u) => Some(u),
                    Some(_) => None,
                    None => from_ty(),
                },
                Some(_) => None,
            }
        };
        let (nl_r, nr_r) = (narrow_rng(&li, &lt), narrow_rng(&ri, &rt));
        let eff = |iv: &Option<Iv>, t: &Type, nar: Option<(i128, i128)>| -> Option<(i128, i128)> {
            match iv {
                None => nar.or_else(|| range::int_range(t)),
                Some(i) => {
                    let h = (i.lo, i.hi);
                    if !i.any {
                        return Some(h);
                    }
                    match i.urange.or(nar).or_else(|| range::int_range(t)) {
                        Some(u) => Some((h.0.min(u.0), h.1.max(u.1))),
                        None => Some(h),
                    }
                }
            }
        };
        // A hull that does not fit the narrow range it sits next to widens the operation (D1).
        let out_of = |iv: &Option<Iv>, nar: Option<(i128, i128)>| -> bool {
            match (iv, nar) {
                (Some(v), Some(n)) => !range::fits(n, (v.lo, v.hi)) && range::fits(range::I64_RANGE, (v.lo, v.hi)),
                _ => false,
            }
        };
        let (own_l, own_r) = (out_of(&li, nl_r), out_of(&ri, nr_r));
        let src = if nl_r.is_some() && nr_r.is_none() {
            if !(out_of(&ri, nl_r) || own_l) {
                return None;
            }
            if own_l && !out_of(&ri, nl_r) { li.as_ref()? } else { ri.as_ref()? }
        } else if nr_r.is_some() && nl_r.is_none() {
            if !(out_of(&li, nr_r) || own_r) {
                return None;
            }
            if own_r && !out_of(&li, nr_r) { ri.as_ref()? } else { li.as_ref()? }
        } else if nl_r.is_some() && nr_r.is_some() {
            if !(own_l || own_r) {
                return None;
            }
            if own_l { li.as_ref()? } else { ri.as_ref()? }
        } else if li.is_some() && ri.is_some() {
            li.as_ref()?
        } else {
            return None;
        };
        let (lo, hi) = range::interval(aop, eff(&li, &lt, nl_r)?, eff(&ri, &rt, nr_r)?)?;
        Some(RVal::Int(Iv { lo, hi, lo_sp: src.lo_sp, hi_sp: src.hi_sp, direct: false, any: false, urange: None, neg: false, k: None, fix: None, big: false }))
    }

    /// The integer-arithmetic builtins (`wrapping_*`, `saturating_*`,
    /// `*_overflows`) take two integers of one type: a float, a bool, a str or
    /// a container is E0100 (the builtin itself, not a user function that
    /// shadows the name). A generic `T` is judged at its instantiation.
    /// A map or set key is hashed and compared as one 64-bit word: an integer, bool,
    /// char or float by value, a str by content. Any other key (a tuple, array,
    /// struct, enum, option, ...) is a heap handle, so two equal keys were two
    /// different addresses and a lookup silently missed (ledger Z07). Reported once
    /// per key type, at its first use.
    fn check_map_key_types(&mut self) {
        let mut seen = std::collections::HashSet::new();
        // `any` is the `Type::Error` sentinel: an `any` key carries no tag, so an
        // array held in it compared by address too. After a real error the
        // sentinel is the cascade, not a key choice.
        let had_errors = self.diagnostics.iter().any(|d| d.is_error());
        for (span, key) in std::mem::take(&mut self.map_key_tys) {
            let key = self.engine.resolve(&key);
            let ok = key.is_integer()
                || matches!(
                    key,
                    Type::Bool | Type::Char | Type::Str | Type::F32 | Type::F64 | Type::USize | Type::ISize | Type::Var(_) | Type::Never
                )
                || (matches!(key, Type::Error) && had_errors);
            if ok || !seen.insert(key.to_string()) {
                continue;
            }
            self.error_with_code(
                format!(
                    "`{key}` cannot be a map or set key: keys are compared as integers, bool, char, float or str only. Use a str or integer key built from its parts"
                ),
                span,
                kryos_errors::codes::E0100,
            );
        }
    }

    fn check_int_arith_builtin(&mut self, name: &str, args: &[Expr], span: Span) {
        let tys: Vec<Option<Type>> = args
            .iter()
            .map(|a| self.int_arith_args.remove(&a.span()).flatten())
            .collect();
        if !self.env.lookup_function(name).is_some_and(|s| s.own_cap_var == self.builtin_cap_var) || args.len() != 2 {
            return;
        }
        // Two typed integer arguments of different types (`wrapping_add(u8, i64)`) have no one
        // type to wrap in: E0100, as for std::num checked_*. A literal adapts to the other side.
        let typed: Vec<Type> = args
            .iter()
            .zip(tys.iter())
            .filter(|(a, _)| !self.lit_like_spans.contains(&a.span()))
            .filter_map(|(_, t)| t.as_ref().map(|t| self.engine.resolve(t)))
            .filter(|t| range::int_range(t).is_some())
            .collect();
        if let [a, b] = typed.as_slice() {
            if a != b {
                self.error_with_code(
                    format!("`{name}` takes two integers of one type, but got `{a}` and `{b}`; convert one with `as`"),
                    span,
                    kryos_errors::codes::E0100,
                );
                return;
            }
        }
        // G4 round 12: an allowlist (the old denylist let structs, enums and
        // fns through), and a generic `T` operand is required to be an integer
        // at every instantiation: `fn add<T>(a: T, b: T) -> T { wrapping_add(a, b) }`
        // called with two arrays computed a handle the caller chose.
        let static_name: &'static str = match name {
            "wrapping_add" => "wrapping_add",
            "wrapping_sub" => "wrapping_sub",
            "wrapping_mul" => "wrapping_mul",
            "saturating_add" => "saturating_add",
            "saturating_sub" => "saturating_sub",
            "saturating_mul" => "saturating_mul",
            "add_overflows" => "add_overflows",
            "sub_overflows" => "sub_overflows",
            _ => "mul_overflows",
        };
        for (arg, t) in args.iter().zip(tys.into_iter()) {
            let Some(t) = t else { continue };
            let t = self.engine.resolve(&t);
            if matches!(t, Type::Var(_)) {
                self.note_generic_req(&t, GenReqKind::Integer(static_name), arg.span());
                continue;
            }
            if !t.is_integer() && !t.is_error() {
                self.error_with_code(
                    format!("`{name}` takes two integers of one type (i8..i64, u8..u64), not `{t}`"),
                    span,
                    kryos_errors::codes::E0100,
                );
                return;
            }
        }
    }

    /// The builtin `min` / `max` (not a user function of the same name).
    fn is_builtin_minmax(&self, name: Option<&str>) -> bool {
        matches!(name, Some("min" | "max"))
            && self.env.lookup_function(name.unwrap_or("")).is_some_and(|s| s.own_cap_var == self.builtin_cap_var)
    }

    /// Type one argument of a call. The first argument of a sugared builtin
    /// method call (`xs.len()` checked as `len(xs)`) was typed already, as the
    /// receiver; take that type instead of typing the same expression again.
    /// Anything else is typed as usual.
    /// Infer `expr` where a value of type `slot` is expected: the ONE entry every position that
    /// expects a type goes through (`let`, assignment, `return`, a fn's tail, an argument, a field).
    fn infer_expr_in(&mut self, expr: &Expr, slot: &Type) -> Type {
        self.seed_slot(expr, slot);
        self.infer_expr(expr)
    }

    /// Hand the expected type `slot` down to the generic calls `expr` is made of, before it is
    /// inferred: through `if` / `match` / block tails, arithmetic operands and array / tuple
    /// elements to each call, which `call_slots` records. A call's own arguments are handed their
    /// slot where the call is inferred (a nested generic call gets the slot of its own `T`).
    fn seed_slot(&mut self, expr: &Expr, slot: &Type) {
        let slot = self.engine.resolve(slot);
        if matches!(slot, Type::Var(_) | Type::Error) {
            return;
        }
        let int = range::int_range(&slot).is_some();
        match expr {
            Expr::FnCall { span, .. } | Expr::StructLiteral { span, .. } => {
                self.call_slots.insert(*span, slot);
            }
            Expr::Block { block, .. } => self.seed_block(block, &slot),
            Expr::IfExpr { then_branch, else_branch, span, .. } => {
                if int {
                    self.typed_join_lits.insert(*span);
                    self.ctx_join_keys.insert(then_branch.span);
                }
                self.seed_block(then_branch, &slot);
                if let Some(b) = else_branch {
                    self.seed_block(b, &slot);
                }
            }
            Expr::MatchExpr { arms, span, .. } => {
                if int {
                    self.typed_join_lits.insert(*span);
                    if let Some(a) = arms.first() {
                        self.ctx_join_keys.insert(a.span);
                    }
                }
                for a in arms {
                    self.seed_slot(&a.body, &slot);
                }
            }
            Expr::BinaryOp { op, left, right, .. } if int => match op {
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod | BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor => {
                    self.seed_slot(left, &slot);
                    self.seed_slot(right, &slot);
                }
                BinOp::Shl | BinOp::Shr => self.seed_slot(left, &slot),
                _ => {}
            },
            Expr::ArrayLiteral { elements, span } => {
                if let Type::Array { element, .. } = &slot {
                    if self.engine.resolve(element).is_integer() {
                        self.typed_join_lits.insert(*span);
                    }
                    for e in elements {
                        self.seed_slot(e, element);
                    }
                }
            }
            Expr::TupleLiteral { elements, .. } => {
                if let Type::Tuple { elements: tys } = &slot {
                    for (e, t) in elements.iter().zip(tys.iter()) {
                        self.seed_slot(e, t);
                    }
                }
            }
            _ => {}
        }
    }

    fn seed_block(&mut self, block: &Block, slot: &Type) {
        match block.stmts.last() {
            Some(Stmt::Expr { expr, .. }) => self.seed_slot(expr, slot),
            // A trailing `if ... else ...` is the block's value; it is typed as the IfExpr it
            // synthesizes (same span), so the slot reaches its join the same way.
            Some(st) => {
                if let Some(e) = st.as_value_if_expr() {
                    self.seed_slot(&e, slot);
                }
            }
            None => {}
        }
    }

    fn infer_call_arg(&mut self, arg: &Expr) -> Type {
        let pending = self.pretyped_first_arg.as_ref().map(|(addr, _)| *addr);
        if pending == Some(arg as *const Expr as usize) {
            if let Some((_, ty)) = self.pretyped_first_arg.take() {
                return ty;
            }
        }
        self.infer_expr(arg)
    }

    /// G4 round 30: a write inside a threaded `parallel for` body to a
    /// variable declared outside it (assignment, or `push` / `pop` / `sort` /
    /// `reverse` / `insert` / `map_delete` on it) went to the worker's snapshot
    /// and was lost (E0110).
    fn note_parallel_write(&mut self, target: &Expr, span: Span, in_place: bool) {
        // G4 round 34: how the reference is written (see `sh_marks`). A map store by key, an
        // in-place builtin or a store below the first level reaches the shared value; `x = ..`,
        // `s.f = ..` and `xs[i] = ..` rebind (a closure doing it captures by move).
        {
            let mut r = target;
            let mut n = 0usize;
            let mut index = false;
            while let Expr::FieldAccess { object, .. } | Expr::IndexAccess { object, .. } = r {
                index = matches!(r, Expr::IndexAccess { .. });
                n += 1;
                r = object;
            }
            if let Expr::Identifier { name, span: rs } = r {
                let is_map = n == 1
                    && index
                    && self.env.lookup_var(name).is_some_and(|t| matches!(self.engine.resolve(t), Type::Map { .. }));
                let kind = if in_place || n >= 2 || is_map { 1 } else { 2 };
                let e = self.sh_marks.entry((rs.file_id, rs.start)).or_insert(0);
                *e = (*e).max(kind);
            }
        }
        let mut root = target;
        let mut through_index = false;
        while let Expr::FieldAccess { object, .. } | Expr::IndexAccess { object, .. } = root {
            through_index |= matches!(root, Expr::IndexAccess { .. });
            root = object;
        }
        // G4 round 31: what a caller sees -- an in-place builtin or a store through an index
        // (a whole-variable or field assignment writes the callee's own copy).
        if in_place || through_index {
            if let Expr::Identifier { name, .. } = root {
                if let Some(f) = self.current_function_name.clone() {
                    self.pw_facts.insert((f, name.clone()));
                }
                if let Some(d) = self.env.var_depth(name) {
                    for l in self.pw_lambdas.iter_mut() {
                        if d < l.0 {
                            l.2 = true;
                        } else if d == l.0 {
                            // A write to the closure's own parameter.
                            if let Some(k) = &l.1 {
                                self.pw_facts.insert((k.clone(), name.clone()));
                            }
                        }
                    }
                }
            }
        }
        let Some(&outer) = self.parallel_for_depths.last() else { return };
        if let Expr::Identifier { name, .. } = root {
            if self.env.var_depth(name).is_some_and(|d| d < outer) {
                self.error_with_code(
                    format!("`{name}` is declared outside this `parallel for`, whose body runs on worker threads over copies of the variables it uses, so this write would be lost; collect the results through a channel, an atomic or an actor, or use a plain `for`"),
                    span,
                    kryos_errors::codes::E0110,
                );
            }
        }
    }

    /// G4 round 34: `push(h, a)` / `h.insert(k, a)` store `a` into `h` (see `sh_lets`).
    fn note_store_into(&mut self, target: &Expr, vals: &[Expr]) {
        let mut r = target;
        while let Expr::FieldAccess { object, .. } | Expr::IndexAccess { object, .. } = r {
            r = object;
        }
        let Expr::Identifier { name, .. } = r else { return };
        let (Some(f), Some(d)) = (self.current_function_name.clone(), self.env.var_depth(name)) else { return };
        for v in vals {
            self.sh_lets.push((f.clone(), name.clone(), d, v.span()));
        }
    }

    /// G4 round 31: record a call's argument flow for `check_parallel_indirect_writes`:
    /// argument `arg` lands in the callee's parameter `pname`.
    fn note_param_flow(&mut self, callee: &str, pname: &str, arg: &Expr, span: Span) {
        if let Expr::Lambda { span: ls, .. } = arg {
            self.sh_lamflows.push((*ls, (callee.to_string(), pname.to_string())));
        }
        let mut root = arg;
        while let Expr::FieldAccess { object, .. } | Expr::IndexAccess { object, .. } = root {
            root = object;
        }
        let Expr::Identifier { name, span: rsp } = root else { return };
        let to = (callee.to_string(), pname.to_string());
        self.sh_argflows.push(((rsp.file_id, rsp.start), to.clone()));
        if let Some(f) = self.current_function_name.clone() {
            self.pw_edges.push(((f, name.clone()), to.clone()));
        }
        let d = self.env.var_depth(name);
        for l in &self.pw_lambdas {
            if let (Some(c), Some(d)) = (&l.1, d) {
                if d < l.0 {
                    self.pw_closure_edges.push((c.clone(), to.clone()));
                } else if d == l.0 {
                    self.pw_edges.push(((c.clone(), name.clone()), to.clone()));
                }
            }
        }
        if let (Some(&outer), Some(d)) = (self.parallel_for_depths.last(), d) {
            if d < outer {
                self.pw_checks.push((callee.to_string(), pname.to_string(), span, name.clone()));
            }
        }
    }

    /// G4 round 32: the key of the closure / function alias bound to `name` in scope `depth`.
    fn pw_key(&self, name: &str, depth: usize) -> String {
        format!("|{}|{name}|{depth}", self.current_function_name.as_deref().unwrap_or(""))
    }

    /// G4 round 32: could a callee write through this argument (an array, map, struct,
    /// tuple, set or enum, or a type not known yet)?
    fn pw_arg_is_aggregate(&mut self, arg: &Expr) -> bool {
        let mut steps: Vec<bool> = Vec::new();
        let mut root = arg;
        loop {
            match root {
                Expr::IndexAccess { object, .. } => {
                    steps.push(true);
                    root = object;
                }
                Expr::FieldAccess { object, .. } => {
                    steps.push(false);
                    root = object;
                }
                _ => break,
            }
        }
        let Expr::Identifier { name, .. } = root else { return false };
        let Some(t) = self.env.lookup_var(name).cloned() else { return false };
        let mut t = self.engine.resolve(&t);
        for is_index in steps.into_iter().rev() {
            if !is_index {
                return true;
            }
            t = match t {
                Type::Array { element, .. } => self.engine.resolve(&element),
                Type::Map { value, .. } => self.engine.resolve(&value),
                _ => return true,
            };
        }
        matches!(
            t,
            Type::Array { .. }
                | Type::Map { .. }
                | Type::Set { .. }
                | Type::Tuple { .. }
                | Type::Struct { .. }
                | Type::Enum { .. }
                | Type::Option { .. }
                | Type::Result { .. }
                | Type::Var(_)
        )
    }

    /// G4 round 32: a call whose target is not known statically (a function value from a
    /// parameter, a field, an element, a call): every aggregate argument counts as written.
    fn pw_unknown_call(&mut self, args: &[Expr], span: Span) {
        for a in args {
            if self.pw_arg_is_aggregate(a) {
                self.note_parallel_write(a, span, true);
            }
        }
    }

    pub fn infer_expr(&mut self, expr: &Expr) -> Type {
        {
            const WRITES: &[&str] = &["push", "pop", "sort", "reverse", "insert", "map_delete", "map_set"];
            match expr {
                Expr::FnCall { callee, args, span } => {
                    if let Expr::Identifier { name, span: csp } = callee.as_ref() {
                        if let (Some(f), Some(d)) = (self.current_function_name.clone(), self.env.var_depth(name)) {
                            let ty = self.env.lookup_var(name).cloned().unwrap_or(Type::Error);
                            let m = self.env.is_mutable(name);
                            self.sh_refs.push((f.clone(), name.clone(), d, *csp));
                            self.sh_ref_info.push((ty, m));
                            self.sh_callees.insert((csp.file_id, csp.start));
                            self.sh_valcalls.push((f, *span));
                        } else if let Some(f) = self.current_function_name.clone() {
                            self.sh_callees.insert((csp.file_id, csp.start));
                            self.sh_calls.push((f, name.clone(), *span));
                        }
                        if self.env.lookup_var(name).is_some() {
                            // A call through a closure / function variable.
                            let d = self.env.var_depth(name);
                            let key = self.pw_key(name, d.unwrap_or(0));
                            if let Some(fname) = self.pw_fn_alias.get(&key).cloned() {
                                let names: Vec<String> = self
                                    .env
                                    .lookup_function(&fname)
                                    .map(|s| s.params.iter().map(|(n, _)| n.clone()).collect())
                                    .unwrap_or_default();
                                for (a, p) in args.iter().zip(names.iter()) {
                                    self.note_param_flow(&fname, p, a, *span);
                                }
                            } else if let Some(names) = self.pw_closure_params.get(&key).cloned() {
                                if let (Some(&outer), Some(d)) = (self.parallel_for_depths.last(), d) {
                                    if d < outer {
                                        self.pw_closure_checks.push((key.clone(), *span));
                                    }
                                }
                                for l in &self.pw_lambdas {
                                    if let (Some(c), Some(d)) = (&l.1, d) {
                                        if d < l.0 {
                                            self.pw_closure_calls.push((c.clone(), key.clone()));
                                        }
                                    }
                                }
                                for (a, p) in args.iter().zip(names.iter()) {
                                    self.note_param_flow(&key, p, a, *span);
                                }
                            } else {
                                self.pw_unknown_call(args, *span);
                            }
                        } else if WRITES.contains(&name.as_str()) && !args.is_empty() {
                            self.note_parallel_write(&args[0], *span, true);
                            self.note_store_into(&args[0], &args[1..]);
                        } else if let Some(names) = self
                            .env
                            .lookup_function(name)
                            .filter(|s| s.own_cap_var != self.builtin_cap_var)
                            .map(|s| s.params.iter().map(|(n, _)| n.clone()).collect::<Vec<String>>())
                        {
                            for (a, p) in args.iter().zip(names.iter()) {
                                self.note_param_flow(name, p, a, *span);
                            }
                        }
                    } else {
                        // A call of a computed function value (`fs[0](xs)`, `mk()(xs)`).
                        if let Some(f) = self.current_function_name.clone() {
                            self.sh_valcalls.push((f, *span));
                        }
                        self.pw_unknown_call(args, *span);
                    }
                }
                Expr::MethodCall { object, method, args, span, .. } if WRITES.contains(&method.as_str()) => {
                    self.note_parallel_write(object, *span, true);
                    self.note_store_into(object, args);
                }
                Expr::MethodCall { object, method, args, span, .. } => {
                    if let Some(f) = self.current_function_name.clone() {
                        self.sh_calls.push((f, method.clone(), *span));
                    }
                    self.note_param_flow(method, "self", object, *span);
                    // G4 round 32: every impl method of that name (a `dyn` receiver or a
                    // generic bound reaches any of them).
                    let cands = self.env.method_param_names_any(method);
                    if cands.is_empty() {
                        let builtin = self
                            .env
                            .lookup_function(method)
                            .is_some_and(|s| s.own_cap_var == self.builtin_cap_var);
                        let mut r = object.as_ref();
                        while let Expr::FieldAccess { object: o, .. } | Expr::IndexAccess { object: o, .. } = r {
                            r = o;
                        }
                        let on_value = !matches!(r, Expr::Identifier { name, .. } if self.env.lookup_var(name).is_none());
                        if !builtin && on_value {
                            // A function-typed field called as `h.f(xs)` (not `Option.Some(xs)`).
                            if let Some(f) = self.current_function_name.clone() {
                                self.sh_valcalls.push((f, *span));
                            }
                            self.pw_unknown_call(args, *span);
                        }
                    }
                    for names in cands {
                        for (a, p) in args.iter().zip(names.iter()) {
                            self.note_param_flow(method, p, a, *span);
                        }
                    }
                }
                Expr::StaticMethodCall { method, span, .. } => {
                    if let Some(f) = self.current_function_name.clone() {
                        self.sh_calls.push((f, method.clone(), *span));
                    }
                }
                _ => {}
            }
        }
        if let Expr::FnCall { callee, args, .. } = expr {
            if let Expr::Identifier { name, .. } = callee.as_ref() {
                // A builtin's plain integer parameter (`min`, `max`, `abs`, an index) stands for
                // any integer; a generic one (`push(arr, v)`'s `T`) is a real slot and is judged.
                if self.env.lookup_var(name).is_none() {
                    let anyint: Vec<bool> = match self.env.lookup_function(name) {
                        Some(s) if s.own_cap_var == self.builtin_cap_var => {
                            // A bare `T` is "any integer" too (`max(a, b)`), unless `T` is also the
                            // element of a container parameter (`push(arr: [T], v: T)`): then `v` is
                            // stored into that container and must fit its element type.
                            let in_container = |v: u32| {
                                s.params.iter().any(|(_, p)| !matches!(p, Type::Var(_)) && Self::type_mentions_var(p, v))
                            };
                            s.params
                                .iter()
                                .map(|(_, t)| match t {
                                    Type::Var(v) => !in_container(*v),
                                    t => range::int_range(t).is_some(),
                                })
                                .collect()
                        }
                        _ => Vec::new(),
                    };
                    for (a, any) in args.iter().zip(anyint) {
                        if any {
                            self.builtin_arg_spans.insert(a.span());
                        }
                    }
                }
            }
        }
        let arith_call = match expr {
            Expr::FnCall { callee, args, span } => match callee.as_ref() {
                Expr::Identifier { name, .. } if is_int_arith_builtin_name(name) => {
                    for a in args {
                        self.int_arith_args.insert(a.span(), None);
                    }
                    Some((name.clone(), args, *span))
                }
                _ => None,
            },
            _ => None,
        };
        let ty = self.infer_expr_inner(expr);
        if kryos_ast::is_int_literal_like(expr) {
            self.lit_like_spans.insert(expr.span());
        }
        if let Some(slot) = self.int_arith_args.get_mut(&expr.span()) {
            *slot = Some(ty.clone());
        }
        if let Some((name, args, span)) = arith_call {
            self.check_int_arith_builtin(&name, args, span);
        }
        if let Expr::FnCall { callee, args, span } = expr {
            if let Expr::Identifier { name, .. } = callee.as_ref() {
                self.check_generic_int_join(name, args, *span);
            }
        }
        let rty = self.engine.resolve(&ty);
        // G4 round 11: a generic call put an actor into a container the
        // declared-type rule rejects (`wrap<T>(x: T) -> [T]` with an actor,
        // `std::option::some(A())`): the actor id was copied and freed as a
        // struct (rc 139).
        // G4 round 12: an unannotated array / map literal (`[A()]`, `{"k": A()}`)
        // has the same type with no declaration to judge.
        let is_call = matches!(expr, Expr::FnCall { .. } | Expr::MethodCall { .. } | Expr::StaticMethodCall { .. });
        // G4 round 24: an unannotated literal or a call result whose inferred type
        // holds a `dyn` inside a container (`[d, B {..}]`, `(d, 1)`, `Bx { x: d }`,
        // `Some(d)`) let a later element / field store put a raw struct there.
        // A generic call's result instantiated at `dyn` is a supported shape
        // (`gen_wrap(d)`, conf_dyn_ownership); its element / field stores are
        // checked at the store instead.
        if (false
            || matches!(
                expr,
                Expr::ArrayLiteral { .. } | Expr::MapLiteral { .. } | Expr::TupleLiteral { .. } | Expr::StructLiteral { .. }
            ))
            && container_dyn(&rty)
        {
            self.error_with_code(
                format!("`{rty}` holds a `dyn` value inside a container -- trait objects in containers are unimplemented; use an enum with one variant per concrete type and `match`"),
                expr.span(),
                kryos_errors::codes::E0110,
            );
        }
        if self.holds_dyn(&rty, 0) {
            self.dyn_print_spans.insert(expr.span(), rty.clone());
        } else {
            self.dyn_print_spans.remove(&expr.span());
        }
        // G4 round 24: printing / comparing a value that holds a `dyn` printed or
        // compared the box's address.
        let printed: Vec<Span> = match expr {
            Expr::FnCall { callee, args, .. } => match callee.as_ref() {
                Expr::Identifier { name, .. }
                    if matches!(
                        name.as_str(),
                        "println" | "print" | "eprintln" | "eprint" | "to_string" | "assert_eq" | "assert_ne"
                    ) && self.env.lookup_var(name).is_none()
                        && self.env.lookup_function(name).is_some_and(|f| f.own_cap_var == self.builtin_cap_var) =>
                {
                    args.iter().map(|a| a.span()).collect()
                }
                _ => vec![],
            },
            Expr::MethodCall { object, method, .. } if method == "to_string" => {
                match self.dyn_print_spans.get(&object.span()) {
                    Some(Type::DynTrait { trait_name }) => {
                        let has = self
                            .env
                            .lookup_trait(trait_name)
                            .is_some_and(|t| t.methods.iter().any(|m| m.name == "to_string"));
                        if has { vec![] } else { vec![object.span()] }
                    }
                    Some(Type::Struct { name, .. }) | Some(Type::Enum { name, .. }) => {
                        if self.env.lookup_method(name, "to_string").is_some() { vec![] } else { vec![object.span()] }
                    }
                    Some(_) => vec![object.span()],
                    None => vec![],
                }
            }
            _ => vec![],
        };
        if printed.iter().any(|sp| self.dyn_print_spans.contains_key(sp)) {
            self.error_with_code(
                "a value holding a `dyn` cannot be printed or compared (it would show the box's address); print what its trait methods return",
                expr.span(),
                kryos_errors::codes::E0110,
            );
        }
        if is_call || matches!(expr, Expr::ArrayLiteral { .. } | Expr::MapLiteral { .. }) {
            if let Some(an) = self.actor_in_container(&rty, false, 0) {
                let what = if is_call { "this call returns one holding it" } else { "this literal holds it" };
                self.error_with_code(
                    format!(
                        "actor `{an}` cannot be stored in a container yet ({what}) -- an actor in an array / map / Option / tuple / generic is copied and freed as a struct; hold it in a plain local instead"
                    ),
                    expr.span(),
                    kryos_errors::codes::E0110,
                );
            }
        }
        match range::int_range(&rty) {
            Some(r) => {
                self.int_tys.insert(expr.span(), r);
            }
            None => {
                self.int_tys.remove(&expr.span());
            }
        }
        if let Type::Map { key, .. } | Type::Set { element: key } = &rty {
            self.map_key_tys.push((expr.span(), (**key).clone()));
            if matches!(self.engine.resolve(key), Type::Var(_)) {
                let k = (**key).clone();
                self.note_generic_req(&k, GenReqKind::MapKey, expr.span());
            }
        }
        if matches!(rty, Type::Function { .. }) {
            self.fn_tys_by_span.insert(expr.span(), rty.clone());
        }
        // G4 round 26: `std::iter::group_by` keys its map by `to_string(key_fn(x))`,
        // and every `dyn` formats as `<dyn Trait>`: distinct keys merged.
        if let Expr::FnCall { callee, args, .. } = expr {
            if matches!(callee.as_ref(), Expr::Identifier { name, .. } if name == "group_by") && args.len() == 2 {
                if let Some(Type::Function { ret, .. }) = self.fn_tys_by_span.get(&args[1].span()).cloned() {
                    let k = self.engine.resolve(&ret);
                    if matches!(k, Type::Var(_)) {
                        self.note_generic_req(&k, GenReqKind::TextKey, expr.span());
                    } else if self.holds_dyn(&k, 0) {
                        self.error_with_code(
                            format!("`group_by` keys its groups by the key's text, and a `dyn` key (`{k}`) prints as `<dyn Trait>`: distinct keys would merge; return a key computed by the trait's methods"),
                            expr.span(),
                            kryos_errors::codes::E0100,
                        );
                    }
                }
            }
        }
        // G4 round 26: `std::collections` Set / Dict key by `to_string`, and every
        // `dyn` formats as `<dyn Trait>`: distinct elements merged.
        if let Type::Struct { name, generics } = &rty {
            if matches!(name.as_str(), "Set" | "Dict") && generics.first().is_some_and(|g| self.holds_dyn(g, 0)) {
                self.error_with_code(
                    format!("`{rty}` cannot hold `dyn` keys: Set / Dict compare keys by their text, and every `dyn` prints as `<dyn Trait>`"),
                    expr.span(),
                    kryos_errors::codes::E0110,
                );
            }
        }
        if matches!(rty, Type::Tuple { .. } | Type::Array { .. } | Type::Map { .. } | Type::Option { .. } | Type::Result { .. }) {
            self.cont_tys.insert(expr.span(), ty.clone());
        } else {
            self.cont_tys.remove(&expr.span());
        }
        self.record_range(expr);
        if matches!(expr, Expr::FieldAccess { .. } | Expr::IndexAccess { .. }) {
            self.access_types.insert(expr.span(), ty.clone());
        }
        let call_shaped = |e: &Expr| {
            matches!(
                e,
                Expr::FnCall { .. }
                    | Expr::MethodCall { .. }
                    | Expr::StaticMethodCall { .. }
                    | Expr::TupleLiteral { .. }
                    | Expr::ArrayLiteral { .. }
            )
        };
        if matches!(expr, Expr::FnCall { .. } | Expr::MethodCall { .. } | Expr::StaticMethodCall { .. })
            && self.generic_scope_depth == 0
        {
            self.u64_call_spans.push((expr.span(), ty.clone()));
            // A method of a generic instance (`Box<str>.get()`): the MIR types the call from
            // the method's single lowered copy, whose return is a placeholder, so a formatted
            // `str`/`f64`/`bool` result printed as a raw word. Export the instantiated type.
            if let Expr::MethodCall { object, .. } = expr {
                let generic_recv = match self.call_types.get(&object.span()).map(|(t, _)| t.clone())
                    .or_else(|| self.access_types.get(&object.span()).cloned())
                    .or_else(|| match object.as_ref() {
                        Expr::Identifier { name, .. } => self.env.lookup_var(name).cloned(),
                        _ => None,
                    }) {
                    Some(t) => matches!(self.engine.resolve(&t), Type::Struct { generics, .. } | Type::Enum { generics, .. } if !generics.is_empty()),
                    None => false,
                };
                if generic_recv && !matches!(self.engine.resolve(&ty), Type::Var(_) | Type::Error) {
                    self.forced_export_spans.insert(expr.span());
                }
            }
            if let Expr::MethodCall { object, .. } = expr {
                if matches!(object.as_ref(), Expr::FnCall { .. } | Expr::MethodCall { .. } | Expr::StaticMethodCall { .. }) {
                    if let Some((oty, false)) = self.call_types.get(&object.span()).cloned() {
                        self.recv_call_spans.push((object.span(), oty));
                    }
                }
            }
        }
        if call_shaped(expr) {
            self.call_types
                .insert(expr.span(), (ty.clone(), self.generic_scope_depth > 0));
            self.bind_to_array_element(expr, &ty);
            // Arguments of a formatting builtin are consumed by their type.
            if let Expr::FnCall { callee, args, .. } = expr {
                if matches!(callee.as_ref(), Expr::Identifier { name, .. }
                    if matches!(name.as_str(), "to_string" | "println" | "print" | "format"))
                {
                    for arg in args {
                        if call_shaped(arg) {
                            if let Some((aty, in_generic)) = self.call_types.get(&arg.span()).cloned() {
                                self.exported_expr_types.push((arg.span(), aty, in_generic));
                            }
                        }
                    }
                }
                // An argument of a generic function binds its type parameter
                // (`pr(Ok("a"))` binds `T = Result<str, _>`): the MIR instantiates
                // the callee from the argument's type, which for a constructor
                // with an open parameter it types as the payload-less stub.
                else if let Expr::Identifier { name, .. } = callee.as_ref() {
                    if self
                        .env
                        .lookup_function(name)
                        .is_some_and(|sig| !sig.generic_var_ids.is_empty())
                    {
                        for arg in args {
                            if call_shaped(arg) {
                                if let Some((aty, in_generic)) =
                                    self.call_types.get(&arg.span()).cloned()
                                {
                                    self.exported_expr_types.push((arg.span(), aty, in_generic));
                                }
                            }
                        }
                    }
                }
            }
        }
        ty
    }

    fn infer_expr_inner(&mut self, expr: &Expr) -> Type {
        match expr {
            // Literals.
            // A literal is typed from its own value: above i64::MAX (the parser stores such a
            // value bit-cast negative) it is a u64 wherever it appears, so a generic `T`, a
            // comparison or arithmetic beside a u64 all see u64. The operand of a unary minus is
            // read as a magnitude (the i64 MIN is `-9223372036854775808`).
            Expr::IntLiteral { value, span } => {
                if *value < 0 && self.neg_literal != Some(*span) {
                    // The backends type a bare literal i64; the u64 conversion keeps a generic
                    // instantiation (and `/ % >> <`) at u64 (`elaborate_u64_casts`).
                    self.builtin_sugar.insert_u64_cast((self.cur_decl_addr, *span));
                    Type::U64
                } else {
                    Type::I64
                }
            }
            Expr::FloatLiteral { .. } => Type::F64,
            Expr::StringLiteral { .. } => Type::Str,
            Expr::InterpolatedString { parts, .. } => {
                // Type-check every interpolated expression. Previously the
                // parts were never visited, so an undefined identifier in
                // `"{...}"` passed `kryos check` and ran as 0 (backlog #23).
                for part in parts {
                    if let kryos_ast::StringPart::Expr(e) = part {
                        let ty = self.infer_expr(e);
                        if let Some((cty, in_generic)) = self.call_types.get(&e.span()).cloned() {
                            self.exported_expr_types.push((e.span(), cty, in_generic));
                        }
                        // Only scalars and `str` have a built-in string form.
                        // Interpolating an AGGREGATE (struct/enum/array/tuple/
                        // map/set/Option/Result/fn) fell through to the i64/
                        // pointer path -> the raw pointer printed on JIT, and
                        // blank output / an AOT SEGFAULT on LLVM (e.g. through
                        // std::tracked's explain()/to_json()). Reject it with a
                        // clear error. (A generic `T` is an unresolved Var here
                        // and is allowed; only concrete aggregates are caught.)
                        // Arrays, tuples, maps, structs and enums (incl.
                        // Option/Result) format their contents the same way
                        // `to_string` does (kryos-mir `ensure_fmt_helper`).
                        let resolved = self.engine.resolve(&ty);
                        let interpolatable = matches!(
                            resolved,
                            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128
                                | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128
                                | Type::F32 | Type::F64 | Type::Bool | Type::Char | Type::Str
                                | Type::USize | Type::ISize | Type::Var(_) | Type::Error
                                | Type::Struct { .. } | Type::Enum { .. } | Type::Array { .. }
                                | Type::Tuple { .. } | Type::Map { .. } | Type::Option { .. }
                                | Type::Result { .. }
                        );
                        if interpolatable && self.holds_dyn(&resolved, 0) {
                            self.error_with_code(
                                "a value holding a `dyn` cannot be interpolated (it would show the box's address); interpolate what its trait methods return",
                                e.span(),
                                kryos_errors::codes::E0110,
                            );
                        }
                        if !interpolatable {
                            let desc = match &resolved {
                                Type::Struct { name, .. } => name.clone(),
                                Type::Enum { name, .. } => name.clone(),
                                Type::Array { .. } => "array".to_string(),
                                Type::Tuple { .. } => "tuple".to_string(),
                                Type::Map { .. } => "map".to_string(),
                                Type::Set { .. } => "set".to_string(),
                                Type::Option { .. } => "Option".to_string(),
                                Type::Result { .. } => "Result".to_string(),
                                Type::Function { .. } => "function".to_string(),
                                _ => "this type".to_string(),
                            };
                            self.error(
                                format!(
                                    "cannot interpolate a value of type `{desc}` into a string: it has no built-in string representation. Interpolate a field/element (e.g. `{{v.field}}` or `{{v[0]}}`) or convert explicitly with `to_string(v)` / `.to_string()`."
                                ),
                                e.span(),
                            );
                        }
                    }
                }
                Type::Str
            }
            Expr::CharLiteral { .. } => Type::Char,
            Expr::BoolLiteral { .. } => Type::Bool,
            Expr::NoneLiteral { .. } => Type::Option {
                inner: Box::new(self.engine.fresh_var()),
            },

            // Identifier lookup.
            Expr::Identifier { name, span } => {
                if let (Some(f), Some(d)) = (self.current_function_name.clone(), self.env.var_depth(name)) {
                    let ty = self.env.lookup_var(name).cloned().unwrap_or(Type::Error);
                    let m = self.env.is_mutable(name);
                    self.sh_refs.push((f, name.clone(), d, *span));
                    self.sh_ref_info.push((ty, m));
                } else if !self.sh_callees.contains(&(span.file_id, span.start)) && self.env.lookup_function(name).is_some() {
                    self.sh_fnvals.insert(name.clone());
                }
                // A `@pure` call is assumed to depend on its arguments only, so
                // the optimizer reuses one result: reading a mutable global
                // returned the stale value after the global changed (LLVM AOT,
                // ledger M2).
                if self.in_pure_function && self.env.is_global_var(name) && self.env.is_mutable(name) {
                    self.error(
                        format!(
                            "`@pure` function cannot read the mutable global `{name}` (its result would depend on more than its arguments); pass it in as a parameter, or drop `@pure`"
                        ),
                        *span,
                    );
                }
                if let Some(ty) = self.env.lookup_var(name) {
                    let ty = ty.clone();
                    // G4 round 18: inside a trait default method `self` stands for
                    // every implementer. Only its method calls are judged per impl
                    // (`default_self_calls`), so it may not flow anywhere a call
                    // could escape that judgement (an argument to a bounded or
                    // `dyn` function, an array or tuple element, a closure call).
                    if self.current_default_cap.is_some()
                        && matches!(&ty, Type::DynTrait { trait_name } if self.trait_default_self.as_deref() == Some(trait_name.as_str()))
                        && !self.default_self_ok.contains(span)
                    {
                        self.error_with_code(
                            format!("in a trait default method, `{name}` (the implementing value) can only be a method receiver, bound with `let`, or returned"),
                            *span,
                            kryos_errors::codes::E0110,
                        );
                        if let Some(diag) = self.diagnostics.last_mut() {
                            diag.notes.push(
                                "pass it on from the implementing type's own method instead, where its type is known".to_string(),
                            );
                        }
                    }
                    ty
                } else if let Some(sig) = self.env.lookup_function(name) {
                    // Function used as a value - return its function type.
                    // For generic functions, instantiate fresh type variables so
                    // each call site gets independent type inference (prevents
                    // generic type pinning across call sites).
                    let sig = sig.clone();
                    // A compiler builtin has no body whose address a value
                    // could hold: `let f = exit` lowered to a closure over a
                    // function that does not exist (a Cranelift verifier
                    // error / an LLVM undefined-symbol error). Only a direct
                    // call may name one.
                    if sig.own_cap_var == self.builtin_cap_var
                        && self.callee_ident_span != Some(*span)
                    {
                        self.error_with_code(
                            format!(
                                "built-in function `{name}` cannot be used as a value"
                            ),
                            *span,
                            kryos_errors::codes::E0110,
                        );
                        if let Some(diag) = self.diagnostics.last_mut() {
                            diag.notes.push(format!(
                                "a built-in has no function body to refer to; wrap it in a closure instead, e.g. `|x| {name}(x)`"
                            ));
                        }
                        return Type::Error;
                    }
                    // G4 round 17: a generic function named as a value has no
                    // instantiation to point at (lowering only instantiates at
                    // calls): `let f: fn(f64) -> f64 = id` crashed the JIT and
                    // left an undefined symbol in LLVM.
                    if !sig.generic_params.is_empty() && self.callee_ident_span != Some(*span) {
                        self.error_with_code(
                            format!("generic function `{name}` cannot be used as a value"),
                            *span,
                            kryos_errors::codes::E0110,
                        );
                        if let Some(diag) = self.diagnostics.last_mut() {
                            diag.notes.push(format!(
                                "wrap it in a closure that calls it, e.g. `|x| {name}(x)`, so the call is instantiated"
                            ));
                        }
                        return Type::Error;
                    }
                    let (params, ret, var_map, cap_var_map) = self.inst_sig_at(&sig, *span);
                    self.track_unbindable_generics(&sig, &var_map, *span);
                    self.note_any_site(&sig, &var_map, None, *span);
                    // Carry the sig's trait bounds onto the fresh call-site
                    // vars so unify can enforce them (backlog #89).
                    for (old_id, new_id) in &var_map {
                        if let Some(bounds) = self.generic_var_bounds.get(old_id).cloned() {
                            self.engine.set_var_bounds(*new_id, bounds);
                        }
                    }
                    // This reference's own row: resolve the declaration's
                    // OWN capability var (its body's inferred total, which
                    // may itself still mention one of `sig`'s
                    // `generic_cap_var_ids` -- e.g. a HOF whose total
                    // charge IS exactly its callback parameter's row) as
                    // far as currently known, THEN remap whatever's left
                    // through THIS call site's fresh `cap_var_map` -- so a
                    // row-polymorphic function's OWN charge tracks the
                    // SAME freshened var its param type uses, not the
                    // shared template. See `FunctionSig::own_cap_var`'s
                    // doc comment and `docs/capability-effects-spec.md` §4.
                    let (_, ref_caps) = self
                        .engine
                        .reference_row(sig.own_cap_var, &cap_var_map, *span);
                    Type::Function {
                        params,
                        ret: Box::new(ret),
                        caps: ref_caps,
                    }
                } else if let Some(edef) = self.env.lookup_enum(name).cloned() {
                    // Enum name used as a namespace (e.g., `Color` in `Color.Red`).
                    // Instantiate FRESH generics matching the enum's declared
                    // arity here too -- this type flows straight into the dot
                    // FieldAccess arm below for a NULLARY variant (`Box.Empty`),
                    // which used to inherit a hardcoded EMPTY generics vec no
                    // matter the enum's arity. That made `Box.Empty` type as
                    // bare `Box` (0 generics) instead of `Box<?T>`, so it could
                    // never unify with an expected concrete instantiation like
                    // `Box<i64>` (the unify arm below requires equal generics
                    // length) -- a nullary variant of a user generic enum was
                    // wrongly rejected (E0100) in a `let`/return/match context
                    // that the same-shaped `Box::Empty` (qualified path just
                    // below) and bare `Empty` (further down) already handled
                    // correctly via this same fresh-var-per-generic-param
                    // instantiation.
                    let fresh_generics = self.nullary_enum_generics(&edef);
                    Type::Enum {
                        name: name.clone(),
                        generics: fresh_generics,
                    }
                } else if let Some((ename, edef)) = name.split_once("::").and_then(|(e, v)| {
                    // Qualified NULLARY enum variant, e.g. `Opt::None`. The parser
                    // emits this as an `Identifier` named "Opt::None" (the payload
                    // form `Opt::Some(7)` is a StaticMethodCall handled elsewhere).
                    self.env
                        .lookup_enum(e)
                        .filter(|d| d.variants.iter().any(|(vn, _)| vn == v))
                        .map(|d| (e.to_string(), d.clone()))
                }) {
                    let fresh_generics = self.nullary_enum_generics(&edef);
                    Type::Enum {
                        name: ename,
                        generics: fresh_generics,
                    }
                } else if let Some(edef) = self.env.find_enum_by_variant(name).cloned().filter(
                    |edef| {
                        edef.variants
                            .iter()
                            .any(|(v, ftys)| v == name && ftys.is_empty())
                    },
                ) {
                    // Bare (unqualified) NULLARY enum variant used as a value, e.g.
                    // `Nil` / `Done` / `Red`. This mirrors the bare with-args
                    // constructor path in the FnCall arm (`Cons(1, t)` already
                    // resolves by unambiguous variant name) and the MIR lowering,
                    // which already resolves bare nullary variants via
                    // `find_enum_variant`. Only NULLARY variants resolve here - a
                    // with-args variant used bare without a call is not a value.
                    // Closes the inconsistency where `Cons(1, Nil)` rejected only
                    // the `Nil`, forcing recursive/tree enums to qualify every leaf.
                    let fresh_generics = self.nullary_enum_generics(&edef);
                    Type::Enum {
                        name: edef.name.clone(),
                        generics: fresh_generics,
                    }
                } else if matches!(name.as_str(), "env_set" | "exec" | "spawn_process") {
                    // The capability model charges these names `process`, but
                    // none is a callable builtin (process spawning lives in
                    // `std::process::Command`). Say so, rather than calling
                    // them undefined variables.
                    self.error_with_code(
                        format!(
                            "`{name}` is not a callable builtin (it is only recognized by the capability model)"
                        ),
                        *span,
                        kryos_errors::codes::E0114,
                    );
                    if let Some(diag) = self.diagnostics.last_mut() {
                        diag.notes.push(
                            "run other programs with `std::process::Command` (`use std::process`); `env_get` is the only environment builtin"
                                .to_string(),
                        );
                    }
                    Type::Error
                } else {
                    self.error_with_code(
                        format!("undefined variable `{name}`"),
                        *span,
                        kryos_errors::codes::E0102,
                    );
                    // Newcomer hints for names carried over from other
                    // languages beat a Levenshtein suggestion here.
                    let newcomer_note: Option<&str> = match name.as_str() {
                        "null" | "nil" | "undefined" | "NULL" | "nullptr" => Some(
                            "Kryos has no null -- use `Option<T>` from std::option (`Some(x)` / `None()`)",
                        ),
                        "console" => Some("there is no `console` -- print with `println(...)`"),
                        _ => None,
                    };
                    let known = self.env.all_var_names();
                    // An EXACT stdlib export beats any fuzzy guess: the real
                    // problem is almost always a missing `use`, and the old
                    // Levenshtein-only path pointed at unrelated builtins
                    // (`exec` -> "did you mean `exit`?" when the user wanted
                    // std::db's `execute`... or just hadn't imported std::db).
                    let stdlib_hits = crate::suggest::stdlib_modules_exporting(name);
                    if let Some(diag) = self.diagnostics.last_mut() {
                        let mut noted = false;
                        if let Some(note) = newcomer_note {
                            diag.notes.push(note.to_string());
                            noted = true;
                        }
                        if !noted && !stdlib_hits.is_empty() {
                            let uses: Vec<String> = stdlib_hits
                                .iter()
                                .take(2)
                                .map(|m| format!("`use std::{m}`"))
                                .collect();
                            diag.notes.push(format!(
                                "`{name}` is a std function -- add {}",
                                uses.join(" or ")
                            ));
                            noted = true;
                        }
                        if newcomer_note.is_none() {
                            // Keep the fuzzy local suggestion even alongside a
                            // stdlib hit -- the name may equally be a typo of
                            // an in-scope variable, and showing both is never
                            // wrong.
                            if let Some(suggestion) = crate::suggest::closest_match(
                                name,
                                known.iter().map(|s| s.as_str()),
                            ) {
                                diag.notes.push(format!("did you mean `{suggestion}`?"));
                                noted = true;
                            }
                        }
                        if !noted {
                            // No close match, show that variable is not in scope
                            diag.notes.push("this variable is not in scope".to_string());
                        }
                    }
                    Type::Error
                }
            }

            // Field access: object.field.
            Expr::FieldAccess {
                object,
                field,
                span,
            } => {
                let obj_ty = self.infer_expr(object);
                self.note_any_operand(&obj_ty, *span, &format!("the receiver of `.{field}`"));
                let obj_ty = self.engine.resolve(&obj_ty);
                {
                    let inner = match &obj_ty {
                        Type::Reference { inner, .. } | Type::Shared { inner } => self.engine.resolve(inner),
                        t => t.clone(),
                    };
                    if let Type::Struct { name, .. } = &inner {
                        let name = name.clone();
                        self.check_opaque_access(&name, &format!("its field `{field}`"), *span);
                        // C04(2): actor state is private. Reading or writing a
                        // field from outside the actor's own handlers passed
                        // check and failed at run time.
                        let via_self = matches!(object.as_ref(), Expr::Identifier { name: n, .. } if n == "self");
                        self.check_actor_private(&name, &format!("its state field `{field}`"), via_self, *span);
                    }
                }
                // FAIL-CLOSED for fn-bearing ACTOR STATE (LEDGER item 32).
                // An actor's state is mutable storage that any handler may write
                // at any prior dispatch, so which closure sits in a fn-bearing
                // state field at a given read is genuinely not knowable
                // statically. Yield `Unknown` (which erases to `ALL`) rather than
                // the declaration's row var, which would otherwise stay forever
                // unbound and charge nothing. This is the same stance the
                // capability checker already takes for `self.<field>()` in
                // `resolve_actor_self_field_invoke_caps`, applied to the row.
                //
                // Scoped deliberately to `self` inside a handler AND to fields
                // whose type actually contains a function -- an actor's ordinary
                // data state is untouched.
                let is_actor_fn_state = matches!(
                    object.as_ref(),
                    Expr::Identifier { name, .. } if name == "self"
                ) && self.current_actor_fn_state_fields.contains(field);

                match &obj_ty {
                    Type::Struct { name, generics } => {
                        if let Some(fty) = self.env.lookup_field(name, field) {
                            let fty = fty.clone();
                            let out = self.substitute_struct_generics(name, generics, &fty);
                            if is_actor_fn_state {
                                out.with_caps_erased_to_unknown()
                            } else {
                                out
                            }
                        } else {
                            self.error_with_code(
                                format!("no field `{field}` on type `{name}`"),
                                *span,
                                kryos_errors::codes::E0106,
                            );
                            let field_names: Vec<String> = self
                                .env
                                .lookup_struct(name)
                                .map(|d| d.fields.iter().map(|(n, _)| n.clone()).collect())
                                .unwrap_or_default();
                            if let Some(s) = crate::suggest::closest_match(
                                field,
                                field_names.iter().map(|s| s.as_str()),
                            ) {
                                if let Some(diag) = self.diagnostics.last_mut() {
                                    diag.notes.push(format!("did you mean `{s}`?"));
                                }
                            }
                            Type::Error
                        }
                    }
                    Type::Tuple { elements } => {
                        // Tuple field access: t.0, t.1, etc.
                        if let Ok(idx) = field.parse::<usize>() {
                            if idx < elements.len() {
                                elements[idx].clone()
                            } else {
                                self.error(
                                    format!(
                                        "tuple index {idx} out of bounds (length {})",
                                        elements.len()
                                    ),
                                    *span,
                                );
                                Type::Error
                            }
                        } else {
                            self.error(format!("no field `{field}` on tuple type"), *span);
                            Type::Error
                        }
                    }
                    // Auto-deref: access fields through references.
                    Type::Reference { inner, .. } => {
                        if let Type::Struct { name, generics } = inner.as_ref() {
                            if let Some(fty) = self.env.lookup_field(name, field) {
                                let fty = fty.clone();
                                self.substitute_struct_generics(name, generics, &fty)
                            } else {
                                self.error(format!("no field `{field}` on type `{name}`"), *span);
                                Type::Error
                            }
                        } else {
                            self.error(
                                format!("cannot access field `{field}` on type `{obj_ty}`"),
                                *span,
                            );
                            Type::Error
                        }
                    }
                    // Auto-deref through shared (Rc-like) pointer.
                    Type::Shared { inner } => {
                        if let Type::Struct { name, generics } = inner.as_ref() {
                            if let Some(fty) = self.env.lookup_field(name, field) {
                                let fty = fty.clone();
                                self.substitute_struct_generics(name, generics, &fty)
                            } else {
                                self.error(format!("no field `{field}` on type `{name}`"), *span);
                                Type::Error
                            }
                        } else {
                            self.error(
                                format!("cannot access field `{field}` on type `{obj_ty}`"),
                                *span,
                            );
                            Type::Error
                        }
                    }
                    // Enum variant access: Color.Red resolves to the enum type.
                    Type::Enum { name, generics } => {
                        if let Some(edef) = self.env.lookup_enum(name) {
                            if edef.variants.iter().any(|(vname, _)| vname == field) {
                                Type::Enum {
                                    name: name.clone(),
                                    generics: generics.clone(),
                                }
                            } else {
                                let variants: Vec<String> =
                                    edef.variants.iter().map(|(n, _)| n.clone()).collect();
                                self.error(format!("no variant `{field}` on enum `{name}`"), *span);
                                if let Some(s) = crate::suggest::closest_match(
                                    field,
                                    variants.iter().map(|s| s.as_str()),
                                ) {
                                    if let Some(diag) = self.diagnostics.last_mut() {
                                        diag.notes.push(format!("did you mean `{s}`?"));
                                    }
                                }
                                Type::Error
                            }
                        } else {
                            self.error(
                                format!("cannot access field `{field}` on type `{obj_ty}`"),
                                *span,
                            );
                            Type::Error
                        }
                    }
                    Type::Error => Type::Error,
                    _ => {
                        self.error(
                            format!("cannot access field `{field}` on type `{obj_ty}`"),
                            *span,
                        );
                        Type::Error
                    }
                }
            }

            // Index access: object[index].
            Expr::IndexAccess {
                object,
                index,
                span,
            } => {
                let obj_ty = self.infer_expr(object);
                let idx_ty = self.infer_expr(index);
                let obj_ty = self.engine.resolve(&obj_ty);
                match &obj_ty {
                    Type::Array { element, .. } => {
                        // Index must be an integer.
                        if !self.engine.resolve(&idx_ty).is_integer() {
                            if let Err(diag) = self.engine.unify(&Type::I64, &idx_ty, *span) {
                                self.diagnostics.push(diag);
                            }
                        }
                        *element.clone()
                    }
                    Type::Map { key, value } => {
                        if let Err(diag) = self.engine.unify(key, &idx_ty, *span) {
                            self.diagnostics.push(diag);
                        }
                        *value.clone()
                    }
                    // String indexing: str[i] -> str (single character)
                    Type::Str => Type::Str,
                    Type::Error => {
                        self.note_any_operand(&obj_ty, *span, "an indexed value");
                        Type::Error
                    }
                    // Object type not yet resolved -- e.g. a generic HOF param
                    // `T` bound from a `[any]`-returning function (zip/enumerate)
                    // whose element type isn't known when the closure body is
                    // checked. Defer: treat as indexable, yielding a fresh element
                    // var unified by later use, instead of a spurious
                    // "not indexable" error on the common zip-then-map idiom.
                    Type::Var(_) if self.is_rigid_var(&obj_ty) => {
                        self.rigid_container_diag(&obj_ty, *span, "index");
                        Type::Error
                    }
                    Type::Var(_) => {
                        // G4-N1: the container's type is not known yet (an
                        // un-annotated lambda parameter, bound by a later call).
                        // Judge the index once it is (`check_deferred_indexes`).
                        let r = self.engine.fresh_var();
                        self.note_any_operand(&obj_ty, *span, "an indexed value");
                        self.deferred_indexes.push((obj_ty.clone(), idx_ty.clone(), r.clone(), *span));
                        r
                    }
                    _ => {
                        self.error(format!("type `{obj_ty}` is not indexable"), *span);
                        Type::Error
                    }
                }
            }

            // Binary operations.
            Expr::BinaryOp {
                op,
                left,
                right,
                span,
            } => self.check_binary_op(*op, left, right, *span),

            // Unary operations.
            Expr::UnaryOp { op, operand, span } => {
                if let (UnOp::Neg, Expr::IntLiteral { value, span: lit_span }) = (op, operand.as_ref()) {
                    self.neg_literal = Some(*lit_span);
                    // The parser stores a literal above i64::MAX bit-cast negative. Only the
                    // magnitude 9223372036854775808 (the i64 MIN) can sit under a minus: any
                    // larger one is a u64 value, and its negation fits no 64-bit type.
                    if *value < 0 && *value != i64::MIN && self.lit_range_reported.insert(*span) {
                        let mag = *value as u64;
                        self.diagnostics.push(
                            Diagnostic::error(format!(
                                "type mismatch: `-{mag}` negates an integer literal above i64::MAX, so it is a u64 and cannot be negated (out of range for `i64`, valid range: {}..={})",
                                i64::MIN,
                                i64::MAX
                            ))
                            .with_label(*span, "negated u64 literal")
                            .with_note("only `-9223372036854775808` (the i64 minimum) can follow a minus sign; use a smaller magnitude".to_string())
                            .with_code(kryos_errors::codes::E0111),
                        );
                    }
                }
                let operand_ty = self.infer_expr(operand);
                self.neg_literal = None;
                match op {
                    UnOp::Neg => {
                        let resolved = self.engine.resolve(&operand_ty);
                        if resolved.is_numeric() || resolved.is_error() {
                            operand_ty
                        } else if self.is_rigid_generic(&resolved) {
                            // G3-N4: checked at each instantiation instead.
                            self.note_generic_req(&resolved, GenReqKind::Numeric("unary -"), *span);
                            operand_ty
                        } else {
                            self.error(format!("cannot negate type `{resolved}`"), *span);
                            Type::Error
                        }
                    }
                    UnOp::Not => {
                        if let Err(diag) = self.engine.unify(&Type::Bool, &operand_ty, *span) {
                            self.diagnostics.push(diag);
                        }
                        Type::Bool
                    }
                    UnOp::BitNot => {
                        let resolved = self.engine.resolve(&operand_ty);
                        if resolved.is_integer() || resolved.is_error() {
                            operand_ty
                        } else {
                            self.error(format!("cannot bitwise-not type `{resolved}`"), *span);
                            Type::Error
                        }
                    }
                }
            }

            // Function call.
            Expr::FnCall { callee, args, span } => {
                if let Expr::Identifier { span: cspan, name: cname } = callee.as_ref() {
                    self.call_callee_spans.insert(*cspan);
                    // `len(f(..))` never observes the element type, so an
                    // unbound return-only generic of `f` cannot misprint there.
                    if cname == "len" && args.len() == 1 {
                        match &args[0] {
                            Expr::FnCall { callee: inner, .. } => {
                                if let Expr::Identifier { span: ispan, .. } = inner.as_ref() {
                                    self.unbindable_reported.insert(*ispan);
                                }
                            }
                            Expr::StaticMethodCall { span: ispan, .. } => {
                                self.unbindable_reported.insert(*ispan);
                            }
                            _ => {}
                        }
                    }
                }
                // Extract callee name for attribute checks.
                let callee_name_str = match callee.as_ref() {
                    Expr::Identifier { name, .. } => Some(name.clone()),
                    _ => None,
                };
                // The declared slot this call's result lands in, if any (read before the
                // arguments are inferred: a nested `let` inside one would replace it).
                let expected_slot: Option<Type> = self.call_slots.get(span).cloned();

                // Capability-row inference (Stage 1): a direct call to a
                // GATED BUILTIN charges its capability bit by NAME (the
                // builtin's own `FunctionSig` always carries the shared,
                // permanently-empty `builtin_cap_var` -- see its doc
                // comment -- so this name-based check is the actual
                // source of truth for a builtin call, exactly mirroring
                // `kryos_capabilities::checker`'s own `collect_caps_expr`).
                if let Some(ref cname) = callee_name_str {
                    self.accumulate_builtin_call(cname);
                }

                // @deprecated: warn when calling a deprecated function.
                if let Some(ref name) = callee_name_str {
                    if self.deprecated_functions.contains(name) {
                        self.warning(format!("use of deprecated function `{name}`"), *span);
                    }
                }

                // @pure enforcement: pure functions cannot call non-pure functions or I/O builtins.
                if self.in_pure_function {
                    if let Some(ref name) = callee_name_str {
                        self.check_pure_free_call(name, *span);
                    } else {
                        // A callee that is not a plain name -- an inline/returned
                        // closure or an indexed/field function value invoked
                        // directly -- is an indirect call whose purity cannot be
                        // verified. Reject it in a @pure fn (same reasoning as a
                        // fn-typed variable in check_pure_free_call).
                        self.error(
                            "`@pure` function cannot call through an unnamed function value -- the callee's purity cannot be verified".to_string(),
                            *span,
                        );
                    }
                }

                // Bare (unqualified) enum-variant constructor: `Some(42)`,
                // `Ok(v)`, `Rect(3, 5)`. If the callee is a plain identifier
                // that is not a value/function in scope but IS an enum variant,
                // type the call as enum construction (mirrors the qualified
                // `Enum.Variant(..)` path; the MIR lowering already handles bare
                // construction via find_enum_variant).
                if let Some(ref cname) = callee_name_str {
                    if self.env.lookup_var(cname).is_none()
                        && self.env.lookup_function(cname).is_none()
                    {
                        if let Some(edef) = self.env.find_enum_by_variant(cname).cloned() {
                            if let Some((_, field_types)) =
                                edef.variants.iter().find(|(v, _)| v == cname)
                            {
                                self.check_variant_construct_arity(
                                    cname,
                                    field_types.len(),
                                    args.len(),
                                    *span,
                                );
                                let mut var_map = std::collections::HashMap::new();
                                let mut fresh_generics =
                                    Vec::with_capacity(edef.generic_var_ids.len());
                                for &old_id in &edef.generic_var_ids {
                                    let fresh = self.engine.fresh_var();
                                    if let Type::Var(new_id) = &fresh {
                                        var_map.insert(old_id, *new_id);
                                    }
                                    fresh_generics.push(fresh);
                                }
                                let mut arg_tys = Vec::with_capacity(args.len());
                                for (arg, expected_ty) in args.iter().zip(field_types.iter()) {
                                    let arg_ty = self.infer_expr_in(arg, expected_ty);
                                    let expected_instantiated = if var_map.is_empty() {
                                        expected_ty.clone()
                                    } else {
                                        self.engine.instantiate(expected_ty, &var_map)
                                    };
                                    // LEDGER item 6: the bridge enums `Result`/`Option` carry an `any` payload
                                    // by design (typed through `stdlib_bridge_generics`); any other enum's
                                    // `any` payload is a slot like every other.
                                    if edef.name != "Result" && edef.name != "Option" {
                                        self.note_any_store(
                                            &expected_instantiated,
                                            &arg_ty,
                                            arg.span(),
                                            AnyStore::Variant,
                                        );
                                    }
                                    if let Err(diag) =
                                        self.engine.unify(&expected_instantiated, &arg_ty, *span)
                                    {
                                        self.diagnostics.push(diag);
                                    }
                                    arg_tys.push(arg_ty);
                                }
                                let generics = if fresh_generics.is_empty() {
                                    self.stdlib_bridge_generics(&edef.name, cname, &arg_tys)
                                } else {
                                    fresh_generics
                                };
                                return Type::Enum {
                                    name: edef.name.clone(),
                                    generics,
                                };
                            }
                        }
                    }
                }

                let prev_callee_span = self.callee_ident_span;
                self.callee_ident_span = match callee.as_ref() {
                    Expr::Identifier { span, .. } => Some(*span),
                    _ => None,
                };
                let callee_diags = self.diagnostics.len();
                let callee_ty = self.infer_expr(callee);
                self.callee_ident_span = prev_callee_span;
                let callee_ty = self.engine.resolve(&callee_ty);

                match &callee_ty {
                    Type::Function { params, ret, caps } => {
                        // Every call site charges whatever the CALLEE'S
                        // OWN TYPE carries -- direct call, call through a
                        // parameter, local, container element, or actor-
                        // state field/alias, all resolve here uniformly,
                        // because `callee_ty` is the ordinary already-
                        // resolved type the checker computed above, not a
                        // re-derivation from this call expression's own
                        // syntax. See `docs/capability-effects-spec.md` §6.
                        self.accumulate_caps(caps);
                        // Special handling for assert(): accept 1 or 2 args.
                        // assert(condition) uses a default message at codegen time.
                        let is_assert_1arg = matches!(&callee_name_str, Some(n) if n == "assert")
                            && args.len() == 1
                            && params.len() == 2;

                        // Opaque any-callable shape produced by bare `fn`
                        // type annotations: `fn(any) -> any`. Skip arity and
                        // parameter-type checking entirely. We still infer
                        // each argument so its own type errors surface.
                        let is_opaque_callable = params.len() == 1
                            && matches!(&params[0], Type::Error)
                            && matches!(ret.as_ref(), Type::Error);
                        if is_opaque_callable {
                            // map_keys matches the opaque shape (one lenient
                            // param, Error ret) but its return IS knowable:
                            // the MAP'S KEY-typed array. The Error placeholder
                            // broke the natural `let keys = map_keys(m)
                            // for k in keys { m[k] }` idiom with a bogus E0100
                            // on the re-index (workaround was annotating
                            // `let keys: [str]`).
                            if matches!(&callee_name_str, Some(n) if n == "map_keys" || n == "keys") {
                                if let Some(arg0) = args.first() {
                                    let arg0_ty = self.infer_expr(arg0);
                                    let mt = self.engine.resolve(&arg0_ty);
                                    match mt {
                                        Type::Map { key, .. } => {
                                            return Type::Array {
                                                element: key,
                                                size: None,
                                            };
                                        }
                                        Type::Var(_) => {
                                            let fname = if matches!(&callee_name_str, Some(n) if n == "keys") { "keys" } else { "map_keys" };
                                            self.note_generic_req(&mt, GenReqKind::Shape(fname, ShapeNeed::Map), arg0.span());
                                            // The keys of an unknown map: an
                                            // array (so `len` of it checks),
                                            // elements `any`.
                                            if self.is_rigid_var(&mt) {
                                                return Type::Array { element: Box::new(Type::Error), size: None };
                                            }
                                        }
                                        Type::Error => {}
                                        // G4-V2: an integer or another handle
                                        // passed as the map was dereferenced
                                        // by the runtime (segfault).
                                        other => {
                                            let fname = callee_name_str.as_deref().unwrap_or("");
                                            self.error(
                                                format!("`{fname}` expects a map; found `{other}`"),
                                                arg0.span(),
                                            );
                                            return Type::Error;
                                        }
                                    }
                                }
                            }
                            // The global `reverse`/`sort` array builtins have
                            // the opaque (any->any) shape, so they hit this
                            // early return before the len-style arg gate. They
                            // operate on a KryosArray in place: a str (or any
                            // non-array) arg dereferences a KryosString as a
                            // KryosArray -> SEGFAULT, and the untyped `any`
                            // RETURN makes `let r = sort(a)  r[0]` index a
                            // non-array (crash). Reject non-array args here and
                            // return the arg's real ARRAY type so the result
                            // indexes correctly.
                            // reverse/sort mutate the array IN PLACE and
                            // return VOID (kryos_builtin_sort/reverse are
                            // `-> ()`). Reject a non-array arg (a str reached
                            // the array codegen and dereferenced a KryosString
                            // as a KryosArray -> SEGFAULT), and type the result
                            // Void so capturing it (`let r = sort(a)` /
                            // `a = sort(a)`) is a clean compile error steering
                            // to the in-place `sort(a)` form rather than a
                            // crash on a garbage void slot.
                            if matches!(&callee_name_str, Some(n) if n == "reverse" || n == "sort") {
                                if let Some(arg0) = args.first() {
                                    let arg0_ty = self.infer_call_arg(arg0);
                                    let at = self.engine.resolve(&arg0_ty);
                                    let fname = callee_name_str.as_deref().unwrap_or("");
                                    match &at {
                                        Type::Var(_) => {
                                            let f = if fname == "sort" { "sort" } else { "reverse" };
                                            self.note_generic_req(&at, GenReqKind::Shape(f, ShapeNeed::Array), arg0.span());
                                            return Type::Void;
                                        }
                                        Type::Array { element, .. } => {
                                            // `sort` compares numbers, bools and
                                            // strings; an aggregate element was
                                            // ordered by its heap ADDRESS (a wrong
                                            // order that also discloses addresses,
                                            // G4 round 8).
                                            let el = self.engine.resolve(element);
                                            let orderable = el.is_numeric()
                                                || matches!(el, Type::Bool | Type::Char | Type::Str | Type::Var(_) | Type::Error);
                                            if fname == "sort" && !orderable {
                                                self.error_with_code(
                                                    format!(
                                                        "`sort` orders numbers, bools and strings; found an array of `{el}` -- sort an array of keys, or write the comparison"
                                                    ),
                                                    args[0].span(),
                                                    "E0110",
                                                );
                                                return Type::Error;
                                            }
                                            return Type::Void;
                                        }
                                        Type::Error => {
                                            return Type::Void;
                                        }
                                        other => {
                                            let hint = if *other == Type::Str && fname == "reverse" {
                                                " -- for a string use `std::string::reverse(s)`"
                                            } else {
                                                ""
                                            };
                                            self.error(
                                                format!(
                                                    "`{fname}` expects an array; found `{other}`{hint}"
                                                ),
                                                args[0].span(),
                                            );
                                            return Type::Error;
                                        }
                                    }
                                }
                            }
                            // LEDGER item 6: the opaque shape is `fn(any) -> any`, so every
                            // argument is a store into an `any` parameter slot, exactly as for
                            // any other callee. A polymorphic builtin or a stdlib bridge
                            // function shares the shape and stays a non-slot; a user function,
                            // a closure local, a fn-typed parameter, field, element or returned
                            // function does not (`note_arg_store` tells them apart).
                            for (i, arg) in args.iter().enumerate() {
                                let arg_ty = self.infer_expr(arg);
                                self.note_arg_store(
                                    &params[0],
                                    &arg_ty,
                                    arg.span(),
                                    callee_name_str.as_deref().map(|n| (n, i)),
                                );
                            }
                            return *ret.clone();
                        }

                        if !is_assert_1arg && args.len() != params.len() {
                            let fn_name = match callee_name_str {
                                Some(ref n) => format!("`{n}`"),
                                None => "this function".to_string(),
                            };
                            self.error(
                                format!(
                                    "function {} expects {} argument{}, found {}",
                                    fn_name,
                                    params.len(),
                                    if params.len() == 1 { "" } else { "s" },
                                    args.len(),
                                ),
                                *span,
                            );
                        } else {
                            // First argument's type, kept for the builtin
                            // `contains` shape gate after its needle is typed.
                            let mut contains_first: Option<Type> = None;
                            let mut deferred_konst: Vec<(usize, Type, Type, Type, Vec<Span>)> = Vec::new();
                            for (i, (arg, param_ty)) in
                                args.iter().zip(params.iter()).enumerate()
                            {
                                // Bidirectional inference: if arg is an un-annotated
                                // Lambda and param_ty resolves to a Function type with
                                // matching arity, push the expected param/return types
                                // down so the Lambda body can be typed against them.
                                if let Expr::Lambda {
                                    params: lparams,
                                    span: lspan,
                                    ..
                                } = arg
                                {
                                    let resolved_pty = self.engine.resolve(param_ty);
                                    if let Type::Function {
                                        params: eps,
                                        ret: er,
                                        ..
                                    } = &resolved_pty
                                    {
                                        if eps.len() == lparams.len() {
                                            self.lambda_expected_types.insert(
                                                *lspan,
                                                (eps.clone(), (**er).clone()),
                                            );
                                            // LEDGER item 6: a builtin's or the stdlib's opaque
                                            // callback parameter is the `any` bridge.
                                            if callee_name_str
                                                .as_deref()
                                                .is_some_and(|n| self.callee_is_bridge(n))
                                            {
                                                self.lambda_bridge.insert(*lspan);
                                            }
                                        }
                                    }
                                }
                                // See `dyn_container_reject_params`: a
                                // heterogeneous array literal passed DIRECTLY
                                // as a call argument for a param already
                                // rejected as `[dyn Trait]` (E0110 at the
                                // callee's own declaration) must not ALSO
                                // raise the array literal's own pairwise
                                // element-unify E0100 -- same fix as the
                                // `let x: [dyn Trait] = [A{}, B{}]` case,
                                // extended to the call-site shape the `let`
                                // fix could not reach (`FunctionSig` only
                                // keeps the resolved `Type::Error`, not the
                                // raw annotation this table stands in for).
                                if let (Some(ref cname), Expr::ArrayLiteral { span: arr_span, .. }) =
                                    (&callee_name_str, arg)
                                {
                                    if self
                                        .dyn_container_reject_params
                                        .contains(&(cname.clone(), i))
                                    {
                                        self.suppress_array_elem_unify.insert(*arr_span);
                                    }
                                }
                                // The slot this call's result lands in decides an undecided `T`;
                                // an argument that is itself a generic call lands in `T`'s slot, so
                                // it inherits that slot (at any nesting depth: each level hands
                                // the next one the slot its own parameter has).
                                let unbound_param = matches!(param_ty, Type::Var(_)) && matches!(self.engine.resolve(param_ty), Type::Var(_));
                                if unbound_param {
                                    if let Some(es) = expected_slot.as_ref() {
                                        let es = self.engine.resolve(es);
                                        if let Some(t) = Self::bind_from(ret, &es, param_ty) {
                                            self.seed_slot(arg, &t);
                                        }
                                    }
                                } else {
                                    self.seed_slot(arg, param_ty);
                                }
                                let arg_ty = self.infer_call_arg(arg);
                                // LEDGER root R4 (spawn family). MIR `lower_coop_spawn` RUNS a
                                // closure-literal argument's body on the cooperative task, so like
                                // `spawn <lambda>` its row is charged to the enclosing frame (a plain
                                // value argument is only a closure value and charges nothing).
                                if matches!(&callee_name_str, Some(n) if n == "coop_spawn")
                                    && matches!(arg, Expr::Lambda { .. })
                                {
                                    if let Type::Function { caps, .. } = self.engine.resolve(&arg_ty) {
                                        self.accumulate_caps(&caps);
                                    }
                                }
                                // G4 round 12: the builtin `min` / `max` compares the raw 64-bit
                                // values, so a `str` / array / struct argument was ordered by its
                                // ADDRESS (`min("zzz", "aaa")` gave "zzz") and printed one.
                                // Numbers, `char` and `bool` only; a generic `T` is judged at each
                                // instantiation. `std::iter::min` / `max` compare contents.
                                // `abs` likewise (a generic `abs(a)` on an array returned the handle).
                                let is_builtin_abs = callee_name_str.as_deref() == Some("abs")
                                    && self.env.lookup_function("abs").is_some_and(|s| s.own_cap_var == self.builtin_cap_var);
                                if self.is_builtin_minmax(callee_name_str.as_deref()) || is_builtin_abs {
                                    let resolved = self.engine.resolve(&arg_ty);
                                    let which: &'static str = match callee_name_str.as_deref() {
                                        Some("min") => "min",
                                        Some("max") => "max",
                                        _ => "abs",
                                    };
                                    if matches!(resolved, Type::Var(_)) {
                                        self.note_generic_req(&resolved, GenReqKind::ScalarCast(which), arg.span());
                                    } else if !(resolved.is_numeric()
                                        || resolved.is_error()
                                        || matches!(resolved, Type::Bool | Type::Char | Type::USize | Type::ISize))
                                    {
                                        self.error_with_code(
                                            format!("the builtin `{which}` takes numbers (or `char` / `bool`), not `{resolved}`; for contents use `std::iter::min` / `max` or compare explicitly"),
                                            arg.span(),
                                            kryos_errors::codes::E0100,
                                        );
                                    }
                                }
                                // D1: a literal argument of the builtin `min` / `max` that does not
                                // fit the other (narrow) argument widens the call -- the builtin
                                // compares at 64 bits -- so it is not checked against the narrow
                                // parameter type; the call's RESULT carries it to the slot it
                                // flows into (`passthrough`).
                                let widen_arg = self.is_builtin_minmax(callee_name_str.as_deref())
                                    && matches!(self.ranges.get(&arg.span()), Some(RVal::Int(_)));
                                // A constant argument of a bare generic parameter `T` that nothing
                                // decided yet: its literal type (i64) must not decide `T` before the
                                // other arguments and the result's slot have had their say.
                                if let Some((var, konsts)) = (!widen_arg)
                                    .then(|| self.undecided_generic_konst(callee_name_str.as_deref(), param_ty, arg, &arg_ty))
                                    .flatten()
                                {
                                    deferred_konst.push((i, param_ty.clone(), arg_ty.clone(), var, konsts));
                                    continue;
                                }
                                let held = if widen_arg { self.ranges.remove(&arg.span()) } else { None };
                                // LEDGER items 40 / 6: last point a concrete type exists before `any` erasure.
                                self.note_arg_store(
                                    param_ty,
                                    &arg_ty,
                                    arg.span(),
                                    callee_name_str.as_deref().map(|n| (n, i)),
                                );
                                if let Some(sh) = held {
                                    self.ranges.insert(arg.span(), sh);
                                }
                                // G4 round 22: a call through a function VALUE (a closure,
                                // a fn-typed local / field) does not box a struct argument
                                // into a `dyn` parameter; only a call naming a declared
                                // function does.
                                let indirect = match callee.as_ref() {
                                    Expr::Identifier { name, .. } => {
                                        self.env.lookup_var(name).is_some() || self.env.lookup_function(name).is_none()
                                    }
                                    _ => true,
                                };
                                let unified = if indirect {
                                    self.unify_no_dyn(param_ty, &arg_ty, arg.span())
                                } else {
                                    self.engine.unify(param_ty, &arg_ty, arg.span())
                                };
                                if let Err(diag) = unified {
                                    self.diagnostics.push(diag);
                                }
                                if !widen_arg {
                                    self.check_int_literal_range(param_ty, arg, arg.span());
                                }
                                // A polymorphic builtin's opaque `Type::Error`
                                // param is DESIGNED to unify with any real
                                // value type (`unify`'s "Error unifies with
                                // anything" error-recovery escape hatch,
                                // kryos-types/src/infer.rs) -- but that escape
                                // hatch was never taught to exclude `Void`,
                                // which is not a real value at all. Passing a
                                // void-returning call's "result" as an
                                // argument to any such builtin (`to_string`,
                                // `abs`, `min`, `max`, `sort`, `reverse`, ...)
                                // silently type-checked and read whatever the
                                // erased void slot held at runtime -- verified
                                // live: `to_string(side_effect())` printed
                                // `"0"`, `abs(side_effect())` printed `0`, on
                                // both backends, zero diagnostic either way.
                                // Same shape as the `len`-specific struct/enum
                                // guard immediately below, generalized to
                                // every opaque-Error-param builtin since Void
                                // is never legitimate for any of them. A user
                                // function shadowing one of these names has
                                // typed params and never hits this arm.
                                // EXCEPTION: `coop_spawn(taskExpr)` deliberately
                                // shares the same opaque Type::Error param
                                // shape but its argument is a TASK EXPRESSION
                                // handled specially at MIR lowering (mirrors
                                // `spawn { .. }`), not a value read at the
                                // call site -- a void-returning task function
                                // is the normal, correct case there (found via
                                // `examples/async_io.kry` regressing when this
                                // check was first added; see the signature's
                                // own comment a few hundred lines below).
                                if matches!(param_ty, Type::Error)
                                    && matches!(self.engine.resolve(&arg_ty), Type::Void)
                                    && !matches!(&callee_name_str, Some(n) if n == "coop_spawn")
                                {
                                    let fn_name = callee_name_str
                                        .as_deref()
                                        .map(|n| format!("`{n}`"))
                                        .unwrap_or_else(|| "this function".to_string());
                                    self.error(
                                        format!(
                                            "cannot use the result of a void-returning call as an argument to {fn_name} -- the callee has no return value"
                                        ),
                                        arg.span(),
                                    );
                                }
                                // The builtin `len` signature accepts any type
                                // (its param is Type::Error) because it is
                                // polymorphic over str/array/map. That let a
                                // struct/enum/number slip through and read a
                                // garbage "length" from the value's first
                                // 8 bytes at runtime (a CsvRow passed to len
                                // printed a pointer). Gate the builtin only --
                                // a user function shadowing `len` has typed
                                // params and never hits this arm.
                                if matches!(&callee_name_str, Some(n) if n == "len")
                                    && matches!(param_ty, Type::Error)
                                {
                                    let resolved = self.engine.resolve(&arg_ty);
                                    self.note_generic_req(&resolved, GenReqKind::Shape("len", ShapeNeed::Sized), arg.span());
                                    let ok = matches!(
                                        resolved,
                                        Type::Str
                                            | Type::Array { .. }
                                            | Type::Map { .. }
                                            | Type::Tuple { .. }
                                            | Type::Error
                                            | Type::Var(_)
                                    );
                                    if !ok {
                                        self.error(
                                            format!(
                                                "`len` expects a str, array, or map; found `{resolved}`"
                                            ),
                                            arg.span(),
                                        );
                                    }
                                }
                                // The builtin `contains` takes its params as
                                // Type::Error (it is polymorphic over str, map and
                                // array), so nothing checked the SHAPE: an array or
                                // a number reached the string `contains` and read
                                // the handle as a KryosString (segfault on both
                                // backends). Gate the builtin only -- a user
                                // function named `contains` has typed params.
                                if matches!(&callee_name_str, Some(n) if n == "contains")
                                    && matches!(param_ty, Type::Error)
                                {
                                    if i == 0 {
                                        let first = self.engine.resolve(&arg_ty);
                                        self.note_generic_req(&first, GenReqKind::Shape("contains", ShapeNeed::Searchable), arg.span());
                                        contains_first = Some(first);
                                    } else if let Some(first) = contains_first.take() {
                                        let needle = self.engine.resolve(&arg_ty);
                                        self.check_contains_shape(&first, &needle, args[0].span(), arg.span());
                                    }
                                }
                            }
                            self.settle_generic_konsts(&deferred_konst, args, ret, expected_slot.as_ref(), callee_name_str.as_deref());
                        }
                        *ret.clone()
                    }
                    Type::Error => {
                        // LEDGER item 6: a value typed `any` (a parameter, an `[any]` element,
                        // an `-> any` result) called as a function is an erased callee: its
                        // parameters are `any` slots, so each argument is judged like the
                        // arguments of an opaque `fn(any) -> any`. A callee whose own inference
                        // already failed was reported, and its arguments stay unjudged.
                        if !self.diagnostics[callee_diags..].iter().any(|d| d.is_error()) {
                            for arg in args.iter() {
                                let arg_ty = self.infer_expr(arg);
                                self.note_arg_store(&Type::Error, &arg_ty, arg.span(), None);
                            }
                        }
                        Type::Error
                    }
                    _ => {
                        self.error(format!("type `{callee_ty}` is not callable"), *span);
                        Type::Error
                    }
                }
            }

            // Method call.
            Expr::MethodCall {
                object,
                method,
                args,
                span,
            } => {
                if self.current_default_cap.is_some() {
                    if let Expr::Identifier { span: os, .. } = object.as_ref() {
                        self.default_self_ok.insert(*os);
                    }
                }
                // If the receiver is a bare identifier that names a struct or
                // enum (not a value in scope), treat the call as a static
                // method/associated-function call. This makes `List.new()`,
                // `Map.new()` etc. work the same as `List::new()`.
                if let Expr::Identifier { name: ident, .. } = object.as_ref() {
                    let is_var = self.env.lookup_var(ident).is_some();
                    let is_type = self.env.lookup_struct(ident).is_some()
                        || self.env.lookup_enum(ident).is_some();
                    if !is_var && is_type {
                        let static_call = Expr::StaticMethodCall {
                            type_name: ident.clone(),
                            method: method.clone(),
                            args: args.clone(),
                            span: *span,
                        };
                        return self.infer_expr(&static_call);
                    }
                }
                // This node may already have been accepted as builtin method sugar
                // by an earlier pass over the same declaration; this pass's own
                // decision replaces that one.
                if !self.builtin_sugar.is_empty() {
                    self.builtin_sugar.remove(&SugarKey {
                        decl: self.cur_decl_addr,
                        span: *span,
                        method: method.clone(),
                        nargs: args.len(),
                    });
                }
                // @pure enforcement: a pure function may not use instance-method
                // dispatch. The concrete callee's purity cannot be verified here
                // (impl-method @pure is not tracked, and a name-based check would
                // be unsound across same-named methods on different types), so
                // any side effect it performs would be silently dropped by the
                // @pure CSE/dead-call optimization. Reject outright.
                let pure_method_diag = self.in_pure_function.then(|| self.diagnostics.len());
                if self.in_pure_function {
                    self.error(
                        format!(
                            "`@pure` function cannot call method `{method}` \
                             (purity of a method call cannot be verified; \
                             extract the side-effect-free computation into a \
                             top-level `@pure` function, or drop `@pure`)"
                        ),
                        *span,
                    );
                }
                let obj_ty = self.infer_expr(object);
                self.note_any_operand(&obj_ty, *span, &format!("the receiver of `.{method}()`"));
                let obj_ty = self.engine.resolve(&obj_ty);

                // Builtin method sugar: `xs.len()` on a builtin receiver is the call
                // `len(xs)` of the global builtin (builtin_methods.rs). Only a
                // builtin receiver type can reach it, so every other resolution
                // below (generic bounds, `dyn`, a user type's methods, a fn-typed
                // field) is untouched. The call is then the ordinary call, so the
                // `@pure` rule is the one that call gets from `check_pure_free_call`,
                // not the method-dispatch rejection filed above.
                if let Some(ty) = self.try_builtin_method_sugar(object, method, args, *span, &obj_ty) {
                    if let Some(idx) = pure_method_diag {
                        if idx < self.diagnostics.len() {
                            self.diagnostics.remove(idx);
                        }
                    }
                    return ty;
                }

                // Resolve method calls on a generic type variable through its
                // declared trait bounds. For `fn announce<T: Showable>(x: T)`,
                // `x.show()` typechecks because `T`'s bound is `Showable` and
                // `Showable::show(self) -> str` is in scope. Each impl resolves
                // the actual function during monomorphization in MIR lowering.
                if let Type::Var(id) = &obj_ty {
                    if let Some(bounds) = self.generic_var_bounds.get(id).cloned() {
                        for trait_name in &bounds {
                            if let Some(trait_def) =
                                self.env.lookup_trait(trait_name).cloned()
                            {
                                if let Some(sig) =
                                    trait_def.methods.iter().find(|m| m.name == *method)
                                {
                                    // LEDGER item 6: the callee is the bound trait's impl for
                                    // whatever this parameter is instantiated with.
                                    if self.current_any_scope.is_some() {
                                        self.any_dispatches.push(AnyDispatch {
                                            method: method.clone(),
                                            recv: obj_ty.clone(),
                                            scope: self.current_any_scope,
                                            span: *span,
                                        });
                                    }
                                    // Freshen the trait signature's row vars for THIS call, as
                                    // every other reference does: unifying the arguments with the
                                    // signature's own params would bind the vars the default body
                                    // (which owns them) is written in to this caller's.
                                    let (inst_params, inst_ret, _vm, cap_var_map) =
                                        self.inst_sig_at(sig, *span);
                                    let expected_params: Vec<(String, Type)> = {
                                        let skip = usize::from(
                                            sig.params.first().map(|(n, _)| n.as_str())
                                                == Some("self"),
                                        );
                                        sig.params
                                            .iter()
                                            .zip(inst_params.iter())
                                            .skip(skip)
                                            .map(|((n, _), t)| (n.clone(), t.clone()))
                                            .collect()
                                    };
                                    if args.len() != expected_params.len() {
                                        self.error(
                                            format!(
                                                "method `{method}` expects {} arguments, found {}",
                                                expected_params.len(),
                                                args.len()
                                            ),
                                            *span,
                                        );
                                    } else {
                                        for (arg, (_, param_ty)) in
                                            args.iter().zip(expected_params.iter())
                                        {
                                            let arg_ty = self.infer_expr_in(arg, param_ty);
                                            // LEDGER item 40: last point a concrete type exists before `any` erasure.
                                            self.note_arg_store(param_ty, &arg_ty, arg.span(), None);
                                            if let Err(diag) =
                                                self.engine.unify(param_ty, &arg_ty, arg.span())
                                            {
                                                self.diagnostics.push(diag);
                                            }
                                        }
                                    }
                                    // A generic bound only tells us WHICH TRAIT the
                                    // call site's concrete `T` implements, not which
                                    // impl: `sig` is the trait's own signature. The
                                    // callee is the default body of the method, when the
                                    // trait has one, or the method of one of the impls of
                                    // the trait, so reference every one of them with this
                                    // call's arguments (`reference_trait_dispatch`):
                                    // charge what they charge and return what they
                                    // return. The earlier rule charged `Unknown` and
                                    // erased every row in the returned type, which made a
                                    // `deny!` that iterates a closure container returned
                                    // through a bound reject every program.
                                    let bound_charge = self.reference_trait_dispatch(
                                        trait_name,
                                        method,
                                        sig,
                                        &inst_params,
                                        &inst_ret,
                                        &cap_var_map,
                                        *span,
                                    );
                                    self.accumulate_caps(&bound_charge);
                                    return inst_ret;
                                }
                            }
                        }
                    }
                }

                // Handle method calls on dyn Trait objects via trait definition lookup.
                if let Type::DynTrait { ref trait_name } = obj_ty {
                    if let Some(trait_def) = self.env.lookup_trait(trait_name).cloned() {
                        if let Some(sig) = trait_def.methods.iter().find(|m| m.name == *method) {
                            // `self.m()` inside a default method body of THIS trait:
                            // `self` is typed as the trait only because the body is
                            // checked once for every implementer. It is not a `dyn`
                            // value, so neither the by-value-aggregate ABI limit nor
                            // an unknown callee applies (LEDGER item 122).
                            let self_in_default = self.trait_default_self.as_deref()
                                == Some(trait_name.as_str())
                                && matches!(object.as_ref(), Expr::Identifier { name, .. } if name == "self");
                            // G4 round 18: record the call for ANY receiver of the
                            // default's `Self` type (`let s = self; s.sz()`, a closure
                            // parameter typed `Self`), not only the identifier `self`.
                            let self_typed_in_default = self.trait_default_self.as_deref()
                                == Some(trait_name.as_str());
                            if self_typed_in_default {
                                if let Some(cap) = self.current_default_cap {
                                    let v = self.default_self_calls.entry(cap).or_default();
                                    if !v.contains(method) {
                                        v.push(method.clone());
                                    }
                                }
                            }
                            // Freshen the trait signature's row vars for THIS call (see
                            // the generic-bound arm above).
                            let (inst_params, inst_ret, _vm, cap_var_map) =
                                self.inst_sig_at(sig, *span);
                            // Skip 'self' parameter (first param) if present.
                            let expected_params: Vec<(String, Type)> = {
                                let skip = usize::from(
                                    sig.params.first().map(|(n, _)| n.as_str()) == Some("self"),
                                );
                                sig.params
                                    .iter()
                                    .zip(inst_params.iter())
                                    .skip(skip)
                                    .map(|((n, _), t)| (n.clone(), t.clone()))
                                    .collect()
                            };
                            if args.len() != expected_params.len() {
                                self.error(
                                    format!(
                                        "method `{method}` expects {} arguments, found {}",
                                        expected_params.len(),
                                        args.len()
                                    ),
                                    *span,
                                );
                            } else {
                                for (arg, (_, param_ty)) in args.iter().zip(expected_params.iter())
                                {
                                    let arg_ty = self.infer_expr_in(arg, param_ty);
                                    // LEDGER item 40: last point a concrete type exists before `any` erasure.
                                    self.note_arg_store(param_ty, &arg_ty, arg.span(), None);
                                    if let Err(diag) =
                                        self.engine.unify(param_ty, &arg_ty, arg.span())
                                    {
                                        self.diagnostics.push(diag);
                                    }
                                    self.check_int_literal_range(param_ty, arg, arg.span());
                                }
                            }
                            let dispatch_charge = self.reference_trait_dispatch(
                                trait_name,
                                method,
                                sig,
                                &inst_params,
                                &inst_ret,
                                &cap_var_map,
                                *span,
                            );
                            // A `dyn` method returning a by-value AGGREGATE
                            // (tuple, enum, Option, Result, or a multi-field
                            // struct) cannot be dispatched: the uniform i64
                            // dyn-thunk ABI passes ONE i64 slot back, so a
                            // multi-slot aggregate truncates to its first field.
                            // On AOT this previously emitted invalid LLVM IR
                            // (`add %Agg, 0`) -- a cryptic build failure; on the
                            // JIT it silently truncated. Reject here with a clear
                            // diagnostic + workaround so both backends agree.
                            // Scalars and heap handles (str/array/map) pass fine.
                            let ret_is_byval_agg = match &sig.ret {
                                Type::Tuple { .. }
                                | Type::Option { .. }
                                | Type::Result { .. }
                                | Type::Enum { .. } => true,
                                Type::Struct { name, .. } => self
                                    .env
                                    .lookup_struct(name)
                                    .map(|sd| sd.fields.len() > 1)
                                    .unwrap_or(false),
                                _ => false,
                            };
                            if ret_is_byval_agg && !self_in_default {
                                self.error_with_code(
                                    format!(
                                        "`dyn {trait_name}` method `{method}` returns a by-value aggregate (`{}`), which trait-object dispatch cannot pass through its uniform handle ABI yet -- it truncates to the first field. Return a scalar or a heap handle (str/array/map), return the fields individually, or call the method via static dispatch (a concrete-typed receiver, not `dyn`).",
                                        sig.ret
                                    ),
                                    *span,
                                    kryos_errors::codes::E0110,
                                );
                                return Type::Error;
                            }
                            // Row-propagation stage gap 1
                            // (docs/capability-effects-spec.md): a `dyn
                            // Trait` VALUE could be holding any concrete
                            // implementer of `trait_name` at runtime (that
                            // is the entire point of a trait object) --
                            // `sig` is only the TRAIT's own declared
                            // signature. Every candidate was referenced
                            // above with this call's arguments (stores and
                            // `deny!` obligations see them), and the call
                            // itself is charged as `Unknown` (never silently
                            // free) with every capability row reachable
                            // inside the trait's declared return type
                            // stamped `Unknown` too: a returned closure
                            // could have come from ANY implementing type.
                            // `self` inside a default body of the trait is
                            // the exception below, where the callee set is
                            // exactly the candidates.
                            if self_in_default {
                                // The callee is the default body or one of the impls'
                                // methods, each referenced above with this call's
                                // arguments: charge what they charge, return what
                                // they return.
                                self.accumulate_caps(&dispatch_charge);
                                return inst_ret;
                            }
                            self.accumulate_caps(&crate::ty::CapRow::unknown());
                            // A container handed back is one of the candidates' own
                            // (each was referenced above with this call's arguments,
                            // and the storage rows of `inst_ret` are tied to the rows
                            // they return): its storage row stays, so a store through
                            // it reaches theirs. A closure handed back is erased.
                            return inst_ret.with_value_caps_erased_to_unknown();
                        }
                    }
                    self.error(
                        format!("no method `{method}` found on `dyn {trait_name}`"),
                        *span,
                    );
                    return Type::Error;
                }

                let type_name = match &obj_ty {
                    Type::Struct { name, .. } => Some(name.clone()),
                    Type::Enum { name, .. } => Some(name.clone()),
                    Type::Error => return Type::Error,
                    _ => None,
                };

                // Reject calling an actor handler that declares a non-void
                // return type -- actor sends are fire-and-forget (no reply
                // channel exists in the runtime), so the value can never
                // reach the caller. Loud failure here beats the old silent-0
                // (or f64-crash) behavior. See `actor_nonvoid_handlers` above.
                if let Some(ref tname) = type_name {
                    if let Some(ret_ty) = self
                        .actor_nonvoid_handlers
                        .get(&(tname.clone(), method.clone()))
                        .cloned()
                    {
                        self.error(
                            format!(
                                "actor handler `{method}` declares return type `{ret_ty}`, \
                                 but actor sends are asynchronous fire-and-forget: there is no \
                                 synchronous reply channel, so the return value can never reach \
                                 this call site (see docs/09-concurrency.md). Request-response \
                                 actors are not supported yet -- declare `{method}` with no \
                                 return type (fire-and-forget) instead."
                            ),
                            *span,
                        );
                        return Type::Error;
                    }
                }

                if let Some(ref tname) = type_name {
                    // Check if this is an enum variant constructor (e.g. Shape.Circle(3)).
                    if let Some(edef) = self.env.lookup_enum(tname).cloned() {
                        if let Some((_, field_types)) =
                            edef.variants.iter().find(|(vname, _)| vname == method)
                        {
                            self.check_variant_construct_arity(
                                method,
                                field_types.len(),
                                args.len(),
                                *span,
                            );
                            // Per-use monomorphization: fresh vars for each generic param.
                            let mut var_map = std::collections::HashMap::new();
                            let mut fresh_generics = Vec::with_capacity(edef.generic_var_ids.len());
                            for &old_id in &edef.generic_var_ids {
                                let fresh = self.engine.fresh_var();
                                if let Type::Var(new_id) = &fresh {
                                    var_map.insert(old_id, *new_id);
                                }
                                fresh_generics.push(fresh);
                            }
                            let mut arg_tys = Vec::with_capacity(args.len());
                            for (arg, expected_ty) in args.iter().zip(field_types.iter()) {
                                let arg_ty = self.infer_expr_in(arg, expected_ty);
                                let expected_instantiated = if var_map.is_empty() {
                                    expected_ty.clone()
                                } else {
                                    self.engine.instantiate(expected_ty, &var_map)
                                };
                                // LEDGER item 6: the bridge enums `Result`/`Option` carry an `any` payload
                                // by design (typed through `stdlib_bridge_generics`); any other enum's
                                // `any` payload is a slot like every other.
                                if edef.name != "Result" && edef.name != "Option" {
                                    self.note_any_store(
                                        &expected_instantiated,
                                        &arg_ty,
                                        arg.span(),
                                        AnyStore::Variant,
                                    );
                                }
                                if let Err(diag) =
                                    self.engine
                                        .unify(&expected_instantiated, &arg_ty, arg.span())
                                {
                                    self.diagnostics.push(diag);
                                }
                                arg_tys.push(arg_ty);
                            }
                            let generics = if fresh_generics.is_empty() {
                                self.stdlib_bridge_generics(tname, method, &arg_tys)
                            } else {
                                fresh_generics
                            };
                            return Type::Enum {
                                name: tname.clone(),
                                generics,
                            };
                        }
                    }

                    if let Some(sig) = self.env.lookup_method(tname, method).cloned() {
                        // Instantiate the method signature with FRESH type vars
                        // per call, then bind them to the receiver's concrete
                        // type arguments by unifying the freshened `self`
                        // parameter against the receiver type. This fixes two
                        // problems that the old `sig.ret.clone()` had:
                        //   1. Contamination -- the impl's return var was shared
                        //      across every call, so `.get()` on Box<str> then
                        //      `let x: f64 = box_f64.get()` errored "found str".
                        //   2. Erasure -- `to_string(box_f64.get())` reported the
                        //      i64 slot and printed raw bits; the self-unify now
                        //      resolves the return to the real f64.
                        let (inst_params, inst_ret, var_map, cap_var_map) =
                            self.inst_sig_at(&sig, *span);
                        self.note_any_site(&sig, &var_map, Some(&obj_ty), *span);
                        if matches!(&obj_ty, Type::Struct { generics, .. } | Type::Enum { generics, .. } if !generics.is_empty()) {
                            self.recv_method_calls.push((
                                sig.own_cap_var,
                                method.clone(),
                                obj_ty.clone(),
                                self.current_any_scope,
                                *span,
                            ));
                        }
                        for (old_id, new_id) in &var_map {
                            if let Some(bounds) = self.generic_var_bounds.get(old_id).cloned() {
                                self.engine.set_var_bounds(*new_id, bounds);
                            }
                        }
                        let has_self =
                            sig.params.first().map(|(n, _)| n.as_str()) == Some("self");
                        let expected_params: Vec<Type> = if has_self {
                            // Unify only when the freshened self is a same-named
                            // struct/enum with matching generic arity -- an
                            // unannotated `self` (empty generics) or a shape
                            // mismatch must not inject a spurious error.
                            if let Some(self_ty) = inst_params.first() {
                                let compatible = match (self_ty, &obj_ty) {
                                    (
                                        Type::Struct { name: a, generics: ga },
                                        Type::Struct { name: b, generics: gb },
                                    )
                                    | (
                                        Type::Enum { name: a, generics: ga },
                                        Type::Enum { name: b, generics: gb },
                                    ) => a == b && ga.len() == gb.len() && !ga.is_empty(),
                                    _ => false,
                                };
                                if compatible {
                                    // LEDGER item 6: `w.set("hi")` on a `W<any>` binds the
                                    // impl's `T` to `any` through the receiver.
                                    self.note_arg_witnesses(self_ty, &obj_ty, *span);
                                    let _ = self.engine.unify(self_ty, &obj_ty, *span);
                                } else if let (
                                    Type::Struct { name: a, generics: ga },
                                    Type::Struct { name: b, generics: gb },
                                )
                                | (
                                    Type::Enum { name: a, generics: ga },
                                    Type::Enum { name: b, generics: gb },
                                ) = (self_ty, &obj_ty)
                                {
                                    // A bare `self` of `impl<T> Box<T>` carries no generics
                                    // (the AST keeps no impl target arguments), so the impl's
                                    // `T` was never bound to the receiver's and `-> T` came
                                    // back an open variable. The impl generics line up
                                    // positionally with the receiver's type arguments.
                                    if a == b
                                        && ga.is_empty()
                                        && !gb.is_empty()
                                        && sig.generic_var_ids.len() == gb.len()
                                    {
                                        for (old, arg) in sig.generic_var_ids.iter().zip(gb.iter()) {
                                            if let Some(new) = var_map.get(old) {
                                                let _ = self.engine.unify(&Type::Var(*new), arg, *span);
                                            }
                                        }
                                    }
                                }
                            }
                            inst_params.iter().skip(1).cloned().collect()
                        } else {
                            inst_params.clone()
                        };

                        if args.len() != expected_params.len() {
                            self.error(
                                format!(
                                    "method `{method}` expects {} arguments, found {}",
                                    expected_params.len(),
                                    args.len()
                                ),
                                *span,
                            );
                        } else {
                            for (arg, param_ty) in args.iter().zip(expected_params.iter()) {
                                let arg_ty = self.infer_expr_in(arg, param_ty);
                                // LEDGER item 40: last point a concrete type exists before `any` erasure.
                                self.note_arg_store(param_ty, &arg_ty, arg.span(), None);
                                if let Err(diag) = self.engine.unify(param_ty, &arg_ty, arg.span())
                                {
                                    self.diagnostics.push(diag);
                                }
                            }
                        }
                        // Charge the callee's OWN row at this call site. This site
                        // resolves BOTH impl methods and ACTOR HANDLERS (an actor
                        // registers handlers through the same `lookup_method`), and
                        // it was the only major dispatch path that dropped the row --
                        // the `cap_var_map` it already computed was bound to `_` and
                        // discarded. Measured: an actor handler calling `file_read`
                        // accumulated `{fs:read}` while the `main` invoking it
                        // accumulated `{}`, so any leak behind a handler call was
                        // invisible to enforcement.
                        //
                        // ORDER MATTERS, and getting it wrong is silent: this must
                        // run AFTER the argument unification above. A handler that is
                        // row-POLYMORPHIC in a fn-typed parameter (`fn receive(self,
                        // f: fn() -> str)`) has a row that mentions that parameter's
                        // own var, and that var only binds when the argument is
                        // unified against the parameter. Charging first resolves the
                        // row while it is still open and charges nothing at all.
                        {
                            let (own_row, ref_caps) = self
                                .engine
                                .reference_row(sig.own_cap_var, &cap_var_map, *span);
                            if std::env::var("KRYOS_ROW_TRACE").is_ok() {
                                eprintln!(
                                    "[row] dispatch {}::{} own={} inst={} genvars={:?} map={:?}",
                                    tname,
                                    method,
                                    own_row.display(),
                                    self.engine.resolve_cap_row(&ref_caps).display(),
                                    sig.generic_cap_var_ids,
                                    cap_var_map
                                );
                            }
                            self.accumulate_caps(&ref_caps);
                        }
                        return self.engine.resolve(&inst_ret);
                    }

                    // Check if this is a Function-typed struct field being called
                    // (e.g. `t.transform(5)` where `transform: fn(i64) -> i64`).
                    //
                    // For a generic struct (`struct Box<T> { f: T }`), the field's
                    // RAW declared type is the bare generic param var (`Type::Var`),
                    // not yet substituted with the concrete type argument carried by
                    // `obj_ty`'s generics (e.g. `Box<fn() -> i64>`). Substitute the
                    // struct's declared generic vars with the receiver's concrete
                    // generic args before checking for `Type::Function`, mirroring
                    // the freshen-then-unify-then-resolve pattern the generic METHOD
                    // path above already uses for `self`.
                    let field_ty = self.env.lookup_field(tname, method).cloned().map(|raw| {
                        if let Type::Struct {
                            generics: obj_generics,
                            ..
                        } = &obj_ty
                        {
                            if let Some(def) = self.env.lookup_struct(tname) {
                                if !def.generic_var_ids.is_empty() && !obj_generics.is_empty() {
                                    let mut var_map = std::collections::HashMap::new();
                                    let mut fresh_vars =
                                        Vec::with_capacity(def.generic_var_ids.len());
                                    for &old_id in &def.generic_var_ids {
                                        let fresh = self.engine.fresh_var();
                                        if let Type::Var(new_id) = &fresh {
                                            var_map.insert(old_id, *new_id);
                                        }
                                        fresh_vars.push(fresh);
                                    }
                                    let instantiated = self.engine.instantiate(&raw, &var_map);
                                    for (fresh, concrete) in
                                        fresh_vars.iter().zip(obj_generics.iter())
                                    {
                                        let _ = self.engine.unify(fresh, concrete, *span);
                                    }
                                    return self.engine.resolve(&instantiated);
                                }
                            }
                        }
                        raw
                    });

                    if let Some(Type::Function {
                        params: fn_params,
                        ret: fn_ret,
                        caps: fn_caps,
                    }) = field_ty
                    {
                        // A call through a fn-typed struct/actor-state FIELD
                        // (`t.f()`, `self.b.f()`, an aliased `let c = b;
                        // c.f()`, or a `for x in [self.b] { x.f() }` loop
                        // variable -- this ONE resolution path is reached by
                        // every one of those syntactic routes uniformly,
                        // because none of them change `field_ty`'s STATIC
                        // TYPE, which is all this arm ever consults). Union
                        // the field's inferred row into whatever enclosing
                        // function/lambda body is making this call -- see
                        // `docs/capability-effects-spec.md` §6, the two live
                        // repros this closes: attack_container_param_alias_
                        // defeats_hotparam.kry / attack_actor_state_forloop_
                        // alias.kry.
                        self.accumulate_caps(&fn_caps);
                        // Opaque callable (bare `fn` type) accepts any arity.
                        let is_opaque = fn_params.len() == 1
                            && matches!(&fn_params[0], Type::Error)
                            && matches!(fn_ret.as_ref(), Type::Error);
                        if is_opaque {
                            // LEDGER item 6: a call through a fn-typed field stores each
                            // argument into the callee's `any` parameter, like any call.
                            for arg in args.iter() {
                                let arg_ty = self.infer_expr(arg);
                                self.note_arg_store(&fn_params[0], &arg_ty, arg.span(), None);
                            }
                            return *fn_ret;
                        }
                        if args.len() != fn_params.len() {
                            self.error(
                                format!(
                                    "closure field `{method}` expects {} arguments, found {}",
                                    fn_params.len(),
                                    args.len()
                                ),
                                *span,
                            );
                        } else {
                            for (arg, param_ty) in args.iter().zip(fn_params.iter()) {
                                let arg_ty = self.infer_expr_in(arg, param_ty);
                                // LEDGER item 40: last point a concrete type exists before `any` erasure.
                                self.note_arg_store(param_ty, &arg_ty, arg.span(), None);
                                if let Err(diag) = self.engine.unify(param_ty, &arg_ty, arg.span())
                                {
                                    self.diagnostics.push(diag);
                                }
                            }
                        }
                        return *fn_ret;
                    }
                }

                self.error_with_code(
                    format!("no method `{method}` found for type `{obj_ty}`"),
                    *span,
                    kryos_errors::codes::E0107,
                );
                // A builtin that has a method spelling, called on a receiver that
                // does not get it: say why (a user type, a type not known here, a
                // name that is shadowed, or a receiver the builtin does not take).
                if is_builtin_method_name(method) {
                    let note = self.builtin_method_refusal(method, &obj_ty);
                    if let Some(diag) = self.diagnostics.last_mut() {
                        diag.notes.push(note);
                    }
                }
                if let Type::Struct { name, .. } | Type::Enum { name, .. } = &obj_ty {
                    let methods = self.env.all_method_names(name);
                    if let Some(s) =
                        crate::suggest::closest_match(method, methods.iter().map(|s| s.as_str()))
                    {
                        if let Some(diag) = self.diagnostics.last_mut() {
                            diag.notes.push(format!("did you mean `{s}`?"));
                        }
                    }
                }
                Type::Error
            }

            Expr::StaticMethodCall {
                type_name,
                method,
                args,
                span,
            } => {
                // Enum variant constructor via `::` syntax (e.g. `Maybe::Some(10)`).
                if let Some(edef) = self.env.lookup_enum(type_name).cloned() {
                    if let Some((_, field_types)) =
                        edef.variants.iter().find(|(vname, _)| vname == method)
                    {
                        self.check_variant_construct_arity(
                            method,
                            field_types.len(),
                            args.len(),
                            *span,
                        );
                        let mut var_map = std::collections::HashMap::new();
                        let mut fresh_generics = Vec::with_capacity(edef.generic_var_ids.len());
                        for &old_id in &edef.generic_var_ids {
                            let fresh = self.engine.fresh_var();
                            if let Type::Var(new_id) = &fresh {
                                var_map.insert(old_id, *new_id);
                            }
                            fresh_generics.push(fresh);
                        }
                        let mut arg_tys = Vec::with_capacity(args.len());
                        for (arg, expected_ty) in args.iter().zip(field_types.iter()) {
                            let arg_ty = self.infer_expr_in(arg, expected_ty);
                            let expected_instantiated = if var_map.is_empty() {
                                expected_ty.clone()
                            } else {
                                self.engine.instantiate(expected_ty, &var_map)
                            };
                            // LEDGER item 6: the bridge enums `Result`/`Option` carry an `any` payload
                            // by design (typed through `stdlib_bridge_generics`); any other enum's
                            // `any` payload is a slot like every other.
                            if edef.name != "Result" && edef.name != "Option" {
                                self.note_any_store(
                                    &expected_instantiated,
                                    &arg_ty,
                                    arg.span(),
                                    AnyStore::Variant,
                                );
                            }
                            if let Err(diag) =
                                self.engine
                                    .unify(&expected_instantiated, &arg_ty, arg.span())
                            {
                                self.diagnostics.push(diag);
                            }
                            arg_tys.push(arg_ty);
                        }
                        let generics = if fresh_generics.is_empty() {
                            self.stdlib_bridge_generics(type_name, method, &arg_tys)
                        } else {
                            fresh_generics
                        };
                        return Type::Enum {
                            name: type_name.clone(),
                            generics,
                        };
                    }
                }
                // Look up the method on the type (mangled as TypeName__method).
                if let Some(sig) = self.env.lookup_method(type_name, method).cloned() {
                    // @pure enforcement: same as instance-method dispatch above --
                    // an associated/static method's purity cannot be verified, so
                    // calling one from a @pure function is rejected (enum-variant
                    // construction returned earlier and is unaffected).
                    if self.in_pure_function {
                        self.error(
                            format!(
                                "`@pure` function cannot call static method \
                                 `{type_name}::{method}` (purity of a method call \
                                 cannot be verified; extract the side-effect-free \
                                 computation into a top-level `@pure` function, or \
                                 drop `@pure`)"
                            ),
                            *span,
                        );
                    }
                    // Instantiate with FRESH type vars per call site, mirroring
                    // the instance-method fix above (and the free-function /
                    // module-qualified-call paths). Without this, a generic
                    // associated/static fn (no `self` receiver, e.g. `Box::new`)
                    // reused the impl's shared generic vars across every call:
                    // the first call's concrete type bound them permanently, so
                    // a second call at a different concrete type unified against
                    // an already-bound var and was wrongly rejected with E0100.
                    let (inst_params, inst_ret, var_map, cap_var_map) =
                        self.inst_sig_at(&sig, *span);
                    self.note_any_site(&sig, &var_map, None, *span);
                    for (old_id, new_id) in &var_map {
                        if let Some(bounds) = self.generic_var_bounds.get(old_id).cloned() {
                            self.engine.set_var_bounds(*new_id, bounds);
                        }
                    }
                    // Static call - skip 'self' parameter.
                    let expected_params: Vec<Type> =
                        if sig.params.first().map(|(n, _)| n.as_str()) == Some("self") {
                            inst_params.iter().skip(1).cloned().collect()
                        } else {
                            inst_params.clone()
                        };
                    if args.len() != expected_params.len() {
                        self.error(
                            format!(
                                "static method `{type_name}::{method}` expects {} arguments, found {}",
                                expected_params.len(),
                                args.len()
                            ),
                            *span,
                        );
                    } else {
                        for (arg, param_ty) in args.iter().zip(expected_params.iter()) {
                            let arg_ty = self.infer_expr_in(arg, param_ty);
                            // LEDGER item 40: last point a concrete type exists before `any` erasure.
                            self.note_arg_store(param_ty, &arg_ty, arg.span(), None);
                            if let Err(diag) = self.engine.unify(param_ty, &arg_ty, arg.span()) {
                                self.diagnostics.push(diag);
                            }
                        }
                    }
                    // Charge the callee's own row AFTER the arguments are
                    // unified, for the same reason as instance dispatch: a
                    // static method that is row-polymorphic in a fn-typed
                    // parameter (`Type::run(f)`) carries a row mentioning that
                    // parameter's var, and the var only binds when the argument
                    // is unified against it. Charging first -- which is what this
                    // site used to do -- resolves a still-open row and charges
                    // nothing, so a privileged closure handed to a static method
                    // was never accounted for (LEDGER item 35). The failure is
                    // SILENT: the call is checked, it simply costs zero.
                    {
                        let (_, ref_caps) = self
                            .engine
                            .reference_row(sig.own_cap_var, &cap_var_map, *span);
                        self.accumulate_caps(&ref_caps);
                    }
                    self.engine.resolve(&inst_ret)
                } else if self.env.lookup_struct(type_name).is_none()
                    && self.env.lookup_enum(type_name).is_none()
                    && self.env.lookup_function(method).is_some()
                {
                    // MODULE-qualified call: `util::add(2, 3)` (or via an
                    // alias, `u::add(..)`). `type_name` is not a type, and the
                    // module's functions are imported under their plain names
                    // -- type this as a call of the plain function. The MIR
                    // lowering already resolves it the same way; only the
                    // checker rejected it ("no method `add` on type `util`").
                    // @pure enforcement: this is a free-function call in disguise,
                    // so apply the same name-based purity check as a bare call.
                    self.check_pure_free_call(method, *span);
                    let sig = self.env.lookup_function(method).cloned().unwrap();
                    let (params, ret, var_map, cap_var_map) = self.inst_sig_at(&sig, *span);
                    self.call_callee_spans.insert(*span);
                    self.track_unbindable_generics(&sig, &var_map, *span);
                    self.note_any_site(&sig, &var_map, None, *span);
                    for (old_id, new_id) in &var_map {
                        if let Some(bounds) = self.generic_var_bounds.get(old_id).cloned() {
                            self.engine.set_var_bounds(*new_id, bounds);
                        }
                    }
                    {
                        let (_, ref_caps) = self
                            .engine
                            .reference_row(sig.own_cap_var, &cap_var_map, *span);
                        self.accumulate_caps(&ref_caps);
                    }
                    if args.len() != params.len() {
                        self.error(
                            format!(
                                "function `{method}` expects {} arguments, found {}",
                                params.len(),
                                args.len()
                            ),
                            *span,
                        );
                    } else {
                        for (i, (arg, param_ty)) in args.iter().zip(params.iter()).enumerate() {
                            let arg_ty = self.infer_expr_in(arg, param_ty);
                            // LEDGER item 40: last point a concrete type exists before `any` erasure.
                            // A module-qualified call names the plain function, so the stdlib's own
                            // `any` bridge API (`result::unwrap_or(r, "d")`) is classified as such.
                            self.note_arg_store(param_ty, &arg_ty, arg.span(), Some((method.as_str(), i)));
                            if let Err(diag) = self.engine.unify(param_ty, &arg_ty, arg.span()) {
                                self.diagnostics.push(diag);
                            }
                        }
                    }
                    ret
                } else {
                    self.error(
                        format!("no method `{method}` found on type `{type_name}`"),
                        *span,
                    );
                    let methods = self.env.all_method_names(type_name);
                    if let Some(s) =
                        crate::suggest::closest_match(method, methods.iter().map(|s| s.as_str()))
                    {
                        if let Some(diag) = self.diagnostics.last_mut() {
                            diag.notes.push(format!("did you mean `{s}`?"));
                        }
                    }
                    Type::Error
                }
            }

            // Literals: array, tuple, map, struct.
            Expr::ArrayLiteral { elements, span } => {
                if elements.is_empty() {
                    Type::Array {
                        element: Box::new(self.engine.fresh_var()),
                        size: Some(0),
                    }
                } else {
                    let first_ty = self.infer_expr(&elements[0]);
                    // See `suppress_array_elem_unify`: when the enclosing
                    // declared/parameter type for THIS literal already
                    // resolved to Type::Error (e.g. `[dyn Handler]`,
                    // rejected by `reject_dyn_in_container` with E0110),
                    // forcing every element to unify with the first one is
                    // redundant noise on top of the real diagnostic -- still
                    // infer each element (so ITS OWN errors, if any, still
                    // surface), just skip the cross-element unify.
                    let skip_unify = self.suppress_array_elem_unify.contains(span);
                    // The literal's element type is a SLOT: it was typed by
                    // the first element alone, so `[pure, reader]` carried
                    // the pure row and the privileged element's row was
                    // dropped (LEDGER root R2). Every element unifies into
                    // the slot and widens it.
                    let mut first_ty = if skip_unify {
                        first_ty
                    } else {
                        self.engine.literal_slot_type(&first_ty)
                    };
                    let mut elem_tys = vec![first_ty.clone()];
                    // Two integer elements that do not unify are held back: the element-type
                    // check below reports them once, asking for an annotation (follow-up 16).
                    let mut int_mismatches = Vec::new();
                    for elem in &elements[1..] {
                        let elem_ty = self.infer_expr(elem);
                        elem_tys.push(elem_ty.clone());
                        if !skip_unify {
                            if let Err(diag) = self.engine.unify(&first_ty, &elem_ty, *span) {
                                if self.engine.resolve(&first_ty).is_integer() && self.engine.resolve(&elem_ty).is_integer() {
                                    int_mismatches.push(diag);
                                } else {
                                    self.diagnostics.push(diag);
                                }
                            }
                            // the widest literal type wins: `[5, 18446744073709551615]` is `[u64]`
                            let erv = Some(self.rv_at(elem.span()));
                            first_ty = self.widen_join(&first_ty, &elem_ty, &erv);
                        }
                    }
                    let before = self.diagnostics.len();
                    if !skip_unify && !self.typed_join_lits.contains(span) {
                        let parts: Vec<JoinPart<'_>> = elements.iter().map(JoinPart::Expr).collect();
                        if let Some(t) = self.typed_int_join(JoinKind::Array, &parts, &elem_tys) {
                            first_ty = t;
                        }
                    }
                    if self.diagnostics.len() == before {
                        self.diagnostics.extend(int_mismatches);
                    }
                    Type::Array {
                        element: Box::new(first_ty),
                        size: Some(elements.len() as u64),
                    }
                }
            }
            Expr::TupleLiteral { elements, .. } => Type::Tuple {
                elements: elements.iter().map(|e| self.infer_expr(e)).collect(),
            },
            Expr::MapLiteral { entries, span } => {
                if entries.is_empty() {
                    Type::Map {
                        key: Box::new(self.engine.fresh_var()),
                        value: Box::new(self.engine.fresh_var()),
                    }
                } else {
                    let (first_key, first_val) = &entries[0];
                    let key_ty = self.infer_expr(first_key);
                    let val_ty = self.infer_expr(first_val);
                    // The value type is a slot, exactly like an array
                    // literal's element type (LEDGER root R2).
                    let val_ty = self.engine.literal_slot_type(&val_ty);
                    for (k, v) in &entries[1..] {
                        let kt = self.infer_expr(k);
                        let vt = self.infer_expr(v);
                        if let Err(diag) = self.engine.unify(&key_ty, &kt, *span) {
                            self.diagnostics.push(diag);
                        }
                        if let Err(diag) = self.engine.unify(&val_ty, &vt, *span) {
                            self.diagnostics.push(diag);
                        }
                    }
                    Type::Map {
                        key: Box::new(key_ty),
                        value: Box::new(val_ty),
                    }
                }
            }
            Expr::StructLiteral { name, fields, span } => {
                self.check_opaque_access(name, "a struct literal", *span);
                // Duplicate field in the LITERAL (`Point { x: 1.0, x: 2.0 }`)
                // -- classic copy-paste typo; which value won was
                // implementation-defined before this check.
                {
                    let mut seen_fields = std::collections::HashSet::new();
                    for (fname, _) in fields {
                        if !seen_fields.insert(fname.as_str()) {
                            self.error(
                                format!(
                                    "duplicate field `{fname}` in `{name}` literal -- each field may be set only once"
                                ),
                                *span,
                            );
                        }
                    }
                }
                if self.actor_names.contains(name) {
                    self.error(
                        format!(
                            "`{name}` is an actor; construct it with `{name}()` -- actor state is private and initializes to zero"
                        ),
                        *span,
                    );
                    for (_f, e) in fields {
                        let _ = self.infer_expr(e);
                    }
                    return Type::Struct {
                        name: name.clone(),
                        generics: vec![],
                    };
                }
                if let Some(def) = self.env.lookup_struct(name).cloned() {
                    // Per-use monomorphization: build a var_map from the def's
                    // generic var IDs to fresh vars, then instantiate each
                    // field's expected type before unifying.
                    let mut var_map = std::collections::HashMap::new();
                    let mut fresh_generics = Vec::with_capacity(def.generic_var_ids.len());
                    for &old_id in &def.generic_var_ids {
                        let fresh = self.engine.fresh_var();
                        if let Type::Var(new_id) = &fresh {
                            var_map.insert(old_id, *new_id);
                        }
                        fresh_generics.push(fresh);
                    }
                    // Field lookup used to be an O(fields) linear scan PER
                    // literal field (`def.fields.iter().find(...)`), making the
                    // whole literal O(n^2) in its field count -- a ~50,000-field
                    // struct literal measured ~8.8s vs ~1.8s of fixed process
                    // overhead (LEDGER item 25, PAPERCUT). Build the name->type
                    // lookup once, O(n), and reuse it for every literal field.
                    let field_map: std::collections::HashMap<&str, &Type> =
                        def.fields.iter().map(|(n, t)| (n.as_str(), t)).collect();
                    // A generic literal landing in a declared `Box2<u64>` slot: its type arguments are
                    // the slot's, so each field expects the instantiated field type.
                    if let Some(Type::Struct { name: sn, generics: sg }) = self.call_slots.get(span).map(|t| self.engine.resolve(t)) {
                        if sn == *name && sg.len() == fresh_generics.len() {
                            for (f, g) in fresh_generics.iter().zip(sg.iter()) {
                                if !matches!(self.engine.resolve(g), Type::Var(_) | Type::Error) {
                                    let _ = self.engine.unify(f, g, *span);
                                }
                            }
                        }
                    }
                    for (fname, fexpr) in fields {
                        let expr_ty = match field_map.get(fname.as_str()).copied() {
                            Some(t) if var_map.is_empty() => self.infer_expr_in(fexpr, t),
                            Some(t) => {
                                let inst = self.engine.instantiate(t, &var_map);
                                self.infer_expr_in(fexpr, &inst)
                            }
                            None => self.infer_expr(fexpr),
                        };
                        if let Some(expected_ty) = field_map.get(fname.as_str()).copied()
                        {
                            let expected_instantiated = if var_map.is_empty() {
                                expected_ty.clone()
                            } else {
                                self.engine.instantiate(expected_ty, &var_map)
                            };
                            // LEDGER item 6: a struct field typed `any` (or holding `any`).
                            self.note_any_store(
                                &expected_instantiated,
                                &expr_ty,
                                fexpr.span(),
                                AnyStore::Field,
                            );
                            if let Err(diag) =
                                self.engine
                                    .unify(&expected_instantiated, &expr_ty, fexpr.span())
                            {
                                self.diagnostics.push(diag);
                            }
                        } else {
                            self.error(format!("no field `{fname}` on struct `{name}`"), *span);
                        }
                    }
                    // Missing fields: every declared field must be set. Kryos
                    // has no default-value / partial-initialization feature, so
                    // an omitted field was left as zeroed/null memory -- a
                    // missing nested-struct field SEGFAULTED on first access,
                    // and a missing str/array field yielded a null handle.
                    // Reject the omission at check time (mirrors the existing
                    // extra-/unknown-field rejection above).
                    // Same O(n^2) shape as the lookup above (`fields.iter().any`
                    // per declared field) -- reuse a single O(n) name set instead.
                    let literal_field_set: std::collections::HashSet<&str> =
                        fields.iter().map(|(n, _)| n.as_str()).collect();
                    let missing: Vec<&str> = def
                        .fields
                        .iter()
                        .map(|(n, _)| n.as_str())
                        .filter(|dn| !literal_field_set.contains(dn))
                        .collect();
                    // G4 round 10: a generic field instantiated at an actor
                    // (`Bx { v: A() }`) was copied and dropped as a struct
                    // pointer (the actor id dereferenced, rc 139). A written
                    // `Bx<A>` is already rejected; the inferred one is too.
                    for g in &fresh_generics {
                        if let Type::Struct { name: an, .. } = self.engine.resolve(g) {
                            if self.actor_names.contains(&an) {
                                self.error_with_code(
                                    format!(
                                        "actor `{an}` cannot be stored in the generic struct `{name}` yet -- it would be copied and freed as a struct; hold it in a plain local, or a non-generic struct field"
                                    ),
                                    *span,
                                    kryos_errors::codes::E0110,
                                );
                            }
                        }
                    }
                    if !missing.is_empty() {
                        let list = missing
                            .iter()
                            .map(|f| format!("`{f}`"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        self.error_with_code(
                            format!(
                                "missing field{} {list} in `{name}` literal -- every field must be initialized (Kryos has no default field values)",
                                if missing.len() == 1 { "" } else { "s" }
                            ),
                            *span,
                            kryos_errors::codes::E0100,
                        );
                    }
                    Type::Struct {
                        name: name.clone(),
                        generics: fresh_generics,
                    }
                } else {
                    self.error_with_code(
                        format!("unknown struct `{name}`"),
                        *span,
                        kryos_errors::codes::E0103,
                    );
                    let known = self.env.all_struct_names();
                    if let Some(suggestion) =
                        crate::suggest::closest_match(name, known.iter().map(|s| s.as_str()))
                    {
                        if let Some(diag) = self.diagnostics.last_mut() {
                            diag.notes.push(format!("did you mean `{suggestion}`?"));
                        }
                    }
                    Type::Error
                }
            }

            // Lambda.
            Expr::Lambda {
                params,
                ret_ty,
                body,
                span: lambda_span,
            } => {
                self.check_duplicate_params(params, "this closure");
                // G4 round 2: a closure (or a nested `fn`, which lowers to one)
                // with a parameter named `self` inside an actor handler made
                // `self.n` read ANOTHER actor's state past the V6 rule.
                for p in params.iter().filter(|p| p.name == "self") {
                    self.error(
                        "`self` cannot name a closure or nested-function parameter; it names the enclosing receiver -- use another name".to_string(),
                        p.span,
                    );
                }

                // Bidirectional inference: if an outer FnCall pushed expected
                // types for this lambda, use them for any un-annotated params
                // and the return type. This is what makes `|a, b| a + b` work
                // when passed to a function expecting `fn(i64, i64) -> i64`.
                let expected = self.lambda_expected_types.remove(lambda_span);
                // LEDGER item 6: a closure typed from the opaque `fn` of a builtin's or the
                // stdlib's own parameter (the `any` bridge: `map(r, |v| v)`) yields into an
                // `any` result that is not a slot. Everywhere else the opaque `fn` is
                // `fn(any) -> any`, whose result is a slot like any other, and a closure that
                // spells its own `-> any` says so itself.
                let bridge_callback = self.lambda_bridge.remove(lambda_span);
                let expected_is_opaque = bridge_callback
                    && ret_ty.is_none()
                    && expected
                        .as_ref()
                        .is_some_and(|(eps, er)| Self::is_opaque_callable(eps, er));

                let param_types: Vec<Type> = params
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        if let Some(t) = p.ty.as_ref() {
                            self.resolve_type_expr(t)
                        } else if let Some((ref eps, _)) = expected {
                            if let Some(et) = eps.get(i) {
                                et.clone()
                            } else {
                                self.engine.fresh_var()
                            }
                        } else {
                            self.engine.fresh_var()
                        }
                    })
                    .collect();

                let ret = if let Some(t) = ret_ty.as_ref() {
                    self.resolve_type_expr(t)
                } else if let Some((_, ref er)) = expected {
                    er.clone()
                } else {
                    self.engine.fresh_var()
                };

                // Set current_return_type so `return` statements inside the
                // lambda body are validated against the declared return type.
                let prev_ret = self.current_return_type.take();
                self.current_return_type = Some(ret.clone());
                self.lambda_depth += 1;
                let prev_ret_exempt = std::mem::replace(&mut self.any_ret_exempt, expected_is_opaque);

                // LEDGER root R2. The lambda is ONE monomorphic value, so the
                // rows of its own annotated parameters are storage every call
                // feeds (the union of everything it is called with), and so is
                // the row of an annotated return. While its body is checked,
                // the rows in its parameter types are INPUTS: a flow inside the
                // body must not narrow them (`unify_rows`, `is_frozen`).
                // C01: an UN-annotated parameter whose type the context already
                // fixed (an expected `fn([fn() -> str])`) holding functions in a
                // container is input storage like an annotated one.
                let mut storage_marked: Vec<bool> = Vec::with_capacity(params.len());
                for (p, t) in params.iter().zip(param_types.iter()) {
                    if p.ty.is_some() {
                        let rt = self.engine.resolve(t);
                        self.engine.mark_lambda_param_rows(&rt);
                        self.engine.mark_lambda_input_storage(&rt);
                        storage_marked.push(true);
                    } else if self.engine.has_storage_rows(t) {
                        let rt = self.engine.resolve(t);
                        self.engine.mark_lambda_input_storage(&rt);
                        storage_marked.push(true);
                    } else {
                        storage_marked.push(false);
                    }
                }
                if ret_ty.is_some() {
                    let rr = self.engine.resolve(&ret);
                    self.engine.mark_slot_rows(&rr, false);
                }
                let frozen_rows = self.engine.freeze_rows_of(&param_types);

                // Pre-bind a pending self-recursive name (set by `Stmt::Let`
                // just before this lambda was checked) to this lambda's own
                // Function type, in the CURRENT (enclosing) scope -- i.e.
                // BEFORE pushing the body's scope below. `TypeEnv::lookup_var`
                // walks scopes innermost-to-outermost, so a call to `name`
                // inside the body falls through the body scope (which only
                // has the params) and finds this binding in the enclosing
                // scope. Consumed (take) so a nested lambda inside this body
                // does not also pick it up. The immediately-following
                // `Stmt::Let` in the caller redefines `name` in this same
                // scope with the fully-resolved type once this lambda
                // finishes checking, so nothing needs cleanup here.
                if let Some(self_name) = self.pending_self_recursive_name.take() {
                    self.env.define_var(
                        self_name,
                        Type::Function {
                            params: param_types.clone(),
                            ret: Box::new(ret.clone()),
                            // Self-recursive row polymorphism (a fixed-point
                            // HOF whose own row varies across its own
                            // recursive calls) is an explicit open item,
                            // spec §10 -- default to empty here rather than
                            // guessing; the lambda's OWN caps (computed
                            // below, after its body is walked) is what
                            // actually gets attached to the value once
                            // checking finishes.
                            caps: crate::ty::CapRow::empty(),
                        },
                    );
                }

                let pw_name = self.pw_pending_closure.take();
                if let Some(k) = &pw_name {
                    self.pw_closure_params.insert(k.clone(), params.iter().map(|p| p.name.clone()).collect());
                }
                self.pw_lambdas.push((self.env.depth(), pw_name, false));
                if let Some(f) = self.current_function_name.clone() {
                    self.sh_lams.push((f, *lambda_span, self.env.depth()));
                }
                self.env.push_scope();
                for (param, ty) in params.iter().zip(param_types.iter()) {
                    self.env.define_var(param.name.clone(), ty.clone());
                }
                self.cap_accum_stack.push(crate::ty::CapRow::empty());
                let body_ty = self.infer_expr(body);
                let lambda_caps = self.cap_accum_stack.pop().unwrap_or_else(crate::ty::CapRow::empty);
                self.env.pop_scope();
                if let Some((_, Some(n), true)) = self.pw_lambdas.pop() {
                    self.pw_closures.insert(n);
                }
                self.engine.unfreeze_rows(frozen_rows);

                // C01: a parameter whose type only became a container of
                // functions while the body was checked (`|reg, g| { reg[0] = g }`)
                // was never input storage, so a store into it went untracked and
                // a `deny!` block later calling the stored function passed. Fail
                // closed: require the annotation that makes the stores tracked.
                for ((p, t), marked) in params.iter().zip(param_types.iter()).zip(storage_marked.iter()) {
                    if !*marked && self.engine.has_storage_rows(t) {
                        let rt = self.engine.resolve(t);
                        self.error_with_code(
                            format!(
                                "lambda parameter `{}` holds functions in a container (`{rt}`) but has no type annotation, so what the lambda stores into it is not capability-tracked; annotate it (`{}: {rt}`)",
                                p.name, p.name
                            ),
                            p.span,
                            kryos_errors::codes::E0110,
                        );
                    }
                }

                self.current_return_type = prev_ret;
                self.lambda_depth -= 1;
                self.any_ret_exempt = prev_ret_exempt;

                // Record resolved types for UN-annotated params (str/struct/
                // enum/array/... AND floats) so MIR can type the closure's
                // params instead of defaulting them to i64 -- the cause of a
                // `str` closure passed to a HOF (`fold(xs, "", |acc, x| acc+x)`)
                // miscompiling its concatenation, and of an f64 closure
                // (`map(xs, |x| x*2.0)`) lowering `*` to an integer `imul`.
                // Floats are i64-slot-passed through the uniform closure ABI;
                // both backends' env-thunks already bit-cast the i64 slot to/from
                // the real float param/return type, so typing the param is enough.
                //
                // G4-N1: resolved once ALL checking is done
                // (`export_lambda_param_types`), not here: a parameter the body
                // leaves unconstrained (`|m, k| { m[k] = 3 }`) is bound by the
                // CALL that follows, and the snapshot taken here lowered `m` as
                // an array and `k` as an i64 for a call with a map and a str.
                self.pending_lambda_params.push((
                    *lambda_span,
                    params.iter().zip(param_types.iter()).map(|(p, pt)| p.ty.is_none().then(|| pt.clone())).collect(),
                    ret_ty.is_none().then(|| ret.clone()),
                    self.current_generic_names.clone(),
                ));

                // If the body evaluates to Void (e.g. block ending with `return`),
                // the return statements already validated against `ret`.
                // Only unify when body produces a non-void expression result.
                if body_ty != Type::Void {
                    // LEDGER item 6: the closure's value reaches its return slot.
                    if !expected_is_opaque {
                        self.note_any_store(&ret, &body_ty, body.span(), AnyStore::Ret);
                    }
                    if let Err(diag) = self.unify_no_dyn(&ret, &body_ty, body.span()) {
                        self.diagnostics.push(diag);
                    }
                }

                self.log_fn_effect(
                    format!("<lambda@{}:{}>", lambda_span.start, lambda_span.end),
                    *lambda_span,
                    lambda_caps.clone(),
                );

                Type::Function {
                    params: param_types,
                    ret: Box::new(ret),
                    caps: lambda_caps,
                }
            }

            // If expression.
            Expr::IfExpr {
                condition,
                then_branch,
                else_branch,
                span,
            } => {
                let cond_ty = self.infer_expr(condition);
                if let Err(diag) = self.engine.unify(&Type::Bool, &cond_ty, *span) {
                    self.diagnostics.push(diag);
                }
                self.env.push_scope();
                let then_ty = self.infer_block_as_expr(then_branch);
                self.env.pop_scope();
                if let Some(else_blk) = else_branch {
                    self.env.push_scope();
                    let else_ty = self.infer_block_as_expr(else_blk);
                    self.env.pop_scope();
                    // A branch that always diverges (ends in `throw`/`return`,
                    // or all-diverging nested if/match) never produces a
                    // value -- `infer_block_as_expr` types it `void` because
                    // it falls off the end of the loop, but that's not a
                    // real value type to unify against the other branch.
                    // Exclude a divergent branch from unification and take
                    // the other (non-divergent) branch's type as the whole
                    // if-expression's type -- e.g. `if c { "pos" } else {
                    // throw "neg!" }` types as `str`, not `void`. If BOTH
                    // branches diverge, the expression itself never
                    // produces a value; degrade to `void` (bottom).
                    let then_diverges = block_diverges(then_branch);
                    let else_diverges = block_diverges(else_blk);
                    match (then_diverges, else_diverges) {
                        (true, true) => Type::Void,
                        (true, false) => else_ty,
                        (false, true) => then_ty,
                        (false, false) => {
                            // The value is ONE OF the two arms, so a function
                            // value's row is the UNION of both (LEDGER root R2):
                            // typing the whole `if` by its first arm dropped the
                            // other arm's row.
                            let joined = self.engine.literal_slot_type(&then_ty);
                            // Two integer branches that do not unify are held back: the join
                            // check below reports them once, asking for an annotation.
                            let mut int_mismatch = None;
                            if let Err(diag) = self.unify_no_dyn(&joined, &else_ty, *span) {
                                if self.engine.resolve(&joined).is_integer() && self.engine.resolve(&else_ty).is_integer() {
                                    int_mismatch = Some(diag);
                                } else {
                                    self.diagnostics.push(diag);
                                }
                            }
                            let else_rv = self.block_rv(else_blk);
                            let mut out = self.widen_join(&joined, &else_ty, &else_rv);
                            let before = self.diagnostics.len();
                            if !self.typed_join_lits.contains(span) {
                                let parts = [JoinPart::Block(then_branch), JoinPart::Block(else_blk)];
                                if let Some(t) = self.typed_int_join(JoinKind::If, &parts, &[then_ty.clone(), else_ty.clone()]) {
                                    out = t;
                                }
                            }
                            if self.diagnostics.len() == before {
                                self.diagnostics.extend(int_mismatch);
                            }
                            out
                        }
                    }
                } else {
                    // No else branch: if-expr without else is void.
                    Type::Void
                }
            }

            // Match expression.
            Expr::MatchExpr {
                subject,
                arms,
                span,
            } => {
                let subject_ty = self.infer_expr(subject);
                if Self::is_exportable_expr(subject) {
                    self.exported_expr_types.push((
                        subject.span(),
                        subject_ty.clone(),
                        self.generic_scope_depth > 0,
                    ));
                }
                // A `match f()` whose arms only test the tag (`Some(_)`, `None`,
                // `Ok(_)`) never reads the payload, so an unbound return-only
                // generic of `f` cannot misprint through it.
                if !arms.iter().any(|a| Self::pattern_reads_payload(&a.pattern)) {
                    match subject.as_ref() {
                        Expr::FnCall { callee, .. } => {
                            if let Expr::Identifier { span: cspan, .. } = callee.as_ref() {
                                self.unbindable_reported.insert(*cspan);
                            }
                        }
                        Expr::StaticMethodCall { span: sspan, .. } => {
                            self.unbindable_reported.insert(*sspan);
                        }
                        _ => {}
                    }
                }
                if arms.is_empty() {
                    return Type::Void;
                }
                // Unreachable-arm check: any arm AFTER an unguarded catch-all
                // (`_` wildcard or a bare binding `x =>`) can never run. This
                // must be a hard error, not a lint: the switch-dispatch
                // lowering is value-directed, so a specific arm placed after
                // an early `_` previously WON at runtime (`match n { _ =>
                // "wild", 0 => "zero" }` on 0 printed "zero") -- silently
                // violating first-match-wins. Rejecting the dead arm keeps
                // both backends trivially consistent.
                // A bare `Pattern::Ident` is only a catch-all when it is a
                // real BINDING -- a bare enum-VARIANT arm (`Red =>`, `Some =>`)
                // parses as Ident too but is refutable. Classify against the
                // resolved subject type, conservatively (an unresolved subject
                // never flags).
                let subj_resolved = self.engine.resolve(&subject_ty);
                let arm_catch_all: Vec<bool> = {
                    let ident_is_catch_all = |n: &str| -> bool {
                        match &subj_resolved {
                            Type::Enum { name: en, .. } => self
                                .env
                                .lookup_enum(en)
                                .map(|d| !d.variants.iter().any(|(v, _)| v == n))
                                .unwrap_or(false),
                            Type::Option { .. } => n != "Some" && n != "None",
                            Type::Result { .. } => n != "Ok" && n != "Err",
                            Type::Var(_) | Type::Error => false,
                            _ => true,
                        }
                    };
                    arms.iter()
                        .map(|arm| match &arm.pattern {
                            Pattern::Wildcard { .. } => true,
                            Pattern::Ident { name, .. } => ident_is_catch_all(name),
                            _ => false,
                        })
                        .collect()
                };
                let mut catch_all_at: Option<usize> = None;
                for (i, arm) in arms.iter().enumerate() {
                    if let Some(prev) = catch_all_at {
                        let what = if matches!(&arms[prev].pattern, Pattern::Wildcard { .. }) {
                            "a wildcard `_`".to_string()
                        } else {
                            "a binding".to_string()
                        };
                        self.error(
                            format!(
                                "unreachable match arm: {what} arm above already matches every value -- move the catch-all arm last or delete this arm"
                            ),
                            arm.body.span(),
                        );
                        break;
                    }
                    if arm.guard.is_none() && arm_catch_all[i] && i + 1 < arms.len() {
                        catch_all_at = Some(i);
                    }
                }
                // A GUARDED catch-all placed BETWEEN specific arms of an
                // ENUM/Option/Result match cannot be honored by the tag-
                // dispatch lowering (the switch jumps straight to the
                // scrutinee's tag arm, silently skipping it even when the
                // guard is true). A LEADING guarded catch-all is fine (it is
                // hoisted to an ordered pre-switch test), and scalar subjects
                // use the order-respecting sequential path. Reject the one
                // unsupported shape with guidance rather than mis-dispatch.
                if matches!(
                    subj_resolved,
                    Type::Enum { .. } | Type::Option { .. } | Type::Result { .. }
                ) {
                    let mut seen_specific = false;
                    for (i, arm) in arms.iter().enumerate() {
                        if !arm_catch_all[i] {
                            seen_specific = true;
                        } else if arm.guard.is_some() && seen_specific {
                            self.error(
                                format!(
                                    "a guarded catch-all arm between specific variant arms is not supported by enum tag dispatch yet -- move it BEFORE the variant arms (it runs as an ordered pre-check there) or restructure the guard into the variant arms"
                                ),
                                arm.body.span(),
                            );
                            break;
                        }
                    }
                }
                let mut result_ty: Option<Type> = None;
                // The non-diverging arms and their types, for the order-independent join below.
                let mut join_parts: Vec<JoinPart<'_>> = Vec::new();
                let mut join_tys: Vec<Type> = Vec::new();
                let mut int_mismatches = Vec::new();
                for arm in arms {
                    self.env.push_scope();
                    self.check_arm_variant_typo(&arm.pattern, &subject_ty);
                    self.bind_pattern(&arm.pattern, &subject_ty);
                    // The guard is an expression like any other, typed with the pattern's
                    // bindings in scope: an undefined name is an error, it must be `bool`, and
                    // the range and constant-folding rules apply inside it.
                    if let Some(g) = &arm.guard {
                        let gty = self.infer_expr(g);
                        if let Err(diag) = self.engine.unify(&Type::Bool, &gty, g.span()) {
                            self.diagnostics.push(diag);
                        }
                    }
                    let arm_ty = self.infer_expr(&arm.body);
                    // An arm body that diverges (always returns/throws) does
                    // not contribute to the match expression's type.  This
                    // lets the `?` operator desugar - whose Err arm is
                    // `{ return Err(e) }` of type Void - coexist with an Ok
                    // arm that yields the unwrapped value.
                    let arm_diverges = arm_body_diverges(&arm.body);
                    self.env.pop_scope();

                    if arm_diverges {
                        continue;
                    }

                    join_parts.push(JoinPart::Expr(&arm.body));
                    join_tys.push(arm_ty.clone());
                    if let Some(first) = result_ty.clone() {
                        if let Err(diag) = self.unify_no_dyn(&first, &arm_ty, *span) {
                            if self.engine.resolve(&first).is_integer() && self.engine.resolve(&arm_ty).is_integer() {
                                int_mismatches.push(diag);
                            } else {
                                self.diagnostics.push(diag);
                            }
                        }
                        let arv = Some(self.rv_at(arm.body.span()));
                        result_ty = Some(self.widen_join(&first, &arm_ty, &arv));
                    } else {
                        // The value is ONE OF the arms: a function value's row
                        // is the union of all of them (LEDGER root R2).
                        result_ty = Some(self.engine.literal_slot_type(&arm_ty));
                    }
                }
                let before = self.diagnostics.len();
                if !self.typed_join_lits.contains(span) {
                    if let Some(t) = self.typed_int_join(JoinKind::Match, &join_parts, &join_tys) {
                        result_ty = Some(t);
                    }
                }
                if self.diagnostics.len() == before {
                    self.diagnostics.extend(int_mismatches);
                }

                // --- Exhaustiveness check ---
                let resolved = self.engine.resolve(&subject_ty);
                let type_name = match &resolved {
                    Type::Bool => "bool".to_string(),
                    Type::I8 => "i8".to_string(),
                    Type::I16 => "i16".to_string(),
                    Type::I32 => "i32".to_string(),
                    Type::I64 => "i64".to_string(),
                    Type::I128 => "i128".to_string(),
                    Type::U8 => "u8".to_string(),
                    Type::U16 => "u16".to_string(),
                    Type::U32 => "u32".to_string(),
                    Type::U64 => "u64".to_string(),
                    Type::U128 => "u128".to_string(),
                    Type::Str => "str".to_string(),
                    Type::Char => "char".to_string(),
                    Type::Struct { name, .. } | Type::Enum { name, .. } => name.clone(),
                    // Option/Result are distinct builtin Type variants, not
                    // Type::Enum, so they were falling through to "" and skipping
                    // exhaustiveness entirely -- a match on Option/Result missing
                    // a None/Err arm (no wildcard) compiled clean and hit an
                    // unhandled case at runtime. Route them to the finite-variant
                    // exhaustiveness check.
                    Type::Option { .. } => "Option".to_string(),
                    Type::Result { .. } => "Result".to_string(),
                    _ => String::new(),
                };
                if !type_name.is_empty() {
                    let enum_def = self.env.lookup_enum(&type_name).cloned();
                    // Only GUARD-FREE arms guarantee coverage. An arm with a guard
                    // (`Pos(x) if x > 100`) may not match at runtime, so it must
                    // NOT count its variant/value as covered -- otherwise a
                    // guard-narrowed arm silently made the match look exhaustive
                    // and `Pos(5)` hit no arm at runtime. (P-03/P-04)
                    let pats: Vec<&kryos_ast::Pattern> = arms
                        .iter()
                        .filter(|a| a.guard.is_none())
                        .map(|a| &a.pattern)
                        .collect();
                    let warnings = crate::exhaustive::check_exhaustive(
                        &type_name,
                        &pats,
                        enum_def.as_ref(),
                        *span,
                    );
                    self.diagnostics.extend(warnings);
                }

                result_ty.unwrap_or(Type::Void)
            }

            // Range expression.
            Expr::RangeExpr {
                start, end, span, ..
            } => {
                // A range is a loop header, not a value: stored, returned, passed or produced by a
                // block, it was iterated zero times (no backend reads a range value).
                if !self.for_range_spans.contains(span) {
                    self.error_with_code(
                        "a range is only allowed directly as the iterable of a `for` loop (`for i in a..b`); it is not a value that can be stored, passed, returned or produced by a block. Write the range in the `for` header, or use `range(a, b)` (`use std::iter::{range}`) for an array of the values"
                            .to_string(),
                        *span,
                        kryos_errors::codes::E0110,
                    );
                }
                let start_ty = start
                    .as_ref()
                    .map(|e| self.infer_expr(e))
                    .unwrap_or(Type::I32);
                let end_ty = end
                    .as_ref()
                    .map(|e| self.infer_expr(e))
                    .unwrap_or(Type::I32);
                if let Err(diag) = self.engine.unify(&start_ty, &end_ty, *span) {
                    self.diagnostics.push(diag);
                }
                // A bound that is a u64 (a u64 value, or a literal above i64::MAX) makes the
                // range a u64 range, as MIR lowers it: the loop variable is a u64.
                let elem = if [&start_ty, &end_ty].iter().any(|t| matches!(self.engine.resolve(t), Type::U64)) {
                    Type::U64
                } else {
                    start_ty
                };
                Type::Struct {
                    name: "Range".to_string(),
                    generics: vec![elem],
                }
            }

            // Pipe expression (left |> right).
            Expr::PipeExpr { left, right, span } => {
                // Desugar to a REAL FnCall and type-check THAT, exactly as the
                // MIR lowering's `desugar_pipe` does: `a |> f` -> `f(a)` and
                // `a |> f(b, c)` -> `f(a, b, c)`. The old version only handled a
                // bare-function RHS (`a |> f`); a multi-arg target `5 |> add(10)`
                // type-checked `add(10)` standalone (arity error) and then
                // required the result to be a Function -- so any pipe with
                // explicit extra args was rejected despite compiling in MIR.
                let call = match right.as_ref() {
                    Expr::FnCall {
                        callee,
                        args,
                        span: cspan,
                    } => {
                        let mut all_args = vec![(**left).clone()];
                        all_args.extend(args.iter().cloned());
                        Expr::FnCall {
                            callee: callee.clone(),
                            args: all_args,
                            span: *cspan,
                        }
                    }
                    _ => Expr::FnCall {
                        callee: right.clone(),
                        args: vec![(**left).clone()],
                        span: *span,
                    },
                };
                self.infer_expr(&call)
            }

            // Borrow expression: &x or &mut x.
            Expr::Borrow { inner, mutable, .. } => {
                let inner_ty = self.infer_expr(inner);
                Type::Reference {
                    inner: Box::new(inner_ty),
                    mutable: *mutable,
                }
            }
            // Dereference expression: *x.
            Expr::Deref { inner, span } => {
                let deref_span = *span;
                let inner_ty = self.infer_expr(inner);
                match inner_ty {
                    Type::Reference { inner, .. } => *inner,
                    Type::Pointer { inner, .. } => {
                        // Dereferencing a RAW pointer is an unsafe operation: it
                        // can read arbitrary memory. Require an enclosing
                        // `unsafe { }` block (E0500). References/Shared are safe.
                        if self.unsafe_depth == 0 {
                            self.error_with_code(
                                "dereference of raw pointer requires an `unsafe` block"
                                    .to_string(),
                                deref_span,
                                kryos_errors::codes::E0500,
                            );
                        }
                        *inner
                    }
                    Type::Shared { inner } => *inner,
                    _ => {
                        self.error(
                            format!("cannot dereference value of type `{inner_ty}`"),
                            inner.span(),
                        );
                        Type::Error
                    }
                }
            }

            // Shared / Move / Weak expressions.
            Expr::SharedExpr { inner, .. } => {
                let inner_ty = self.infer_expr(inner);
                Type::Shared {
                    inner: Box::new(inner_ty),
                }
            }
            Expr::MoveExpr { inner, .. } => self.infer_expr(inner),
            Expr::WeakExpr { inner, .. } => {
                let inner_ty = self.infer_expr(inner);
                Type::Weak {
                    inner: Box::new(inner_ty),
                }
            }

            // Cast expression.
            Expr::Cast { expr, ty, span } => {
                // Check the source expression, then return the target type.
                let src = self.infer_expr(expr);
                // `as f32` is a legal scalar-f32 position; bypass the
                // composite-position rejection in resolve_type_expr.
                let dst = if matches!(ty, TypeExpr::Simple { name, .. } if name == "f32") {
                    Type::F32
                } else {
                    self.resolve_type_expr(ty)
                };
                // Enforce the closed cast set (docs/19-language-reference.md
                // §3.1): integer<->integer, integer<->float, bool->integer,
                // char<->integer, and reference->raw-pointer. Casting to/from
                // an aggregate or `str` was accepted and bit-reinterpreted the
                // handle -- `x as str` fed a raw i64 to string code and
                // SEGFAULTED, `struct as i64` leaked a heap pointer into
                // program output. Anything outside the scalar cast set (and
                // not a pointer/reference cast, which is unsafe territory left
                // permissive) is a hard type error. Var/Error operands are
                // left alone (inference incomplete / already reported).
                fn is_scalar_castable(t: &Type) -> bool {
                    matches!(
                        t,
                        Type::I8
                            | Type::I16
                            | Type::I32
                            | Type::I64
                            | Type::I128
                            | Type::U8
                            | Type::U16
                            | Type::U32
                            | Type::U64
                            | Type::U128
                            | Type::F32
                            | Type::F64
                            | Type::Bool
                            | Type::Char
                            | Type::USize
                            | Type::ISize
                    )
                }
                fn is_ptr_like(t: &Type) -> bool {
                    matches!(
                        t,
                        Type::Pointer { .. }
                            | Type::Reference { .. }
                            | Type::Shared { .. }
                            | Type::Weak { .. }
                    )
                }
                let rsrc = self.engine.resolve(&src);
                let rdst = self.engine.resolve(&dst);
                // LEDGER item 6: `x as any` stores `x` in an `any` slot. The sentinel
                // destination leaves the cast set below unchecked, so a `str` handle (which
                // the cast reinterprets as an i64) is judged here, with a generic operand
                // re-judged under each instantiation.
                if matches!(rdst, Type::Error) {
                    self.note_any_store(&dst, &src, *span, AnyStore::Cast);
                }
                let inference_pending = matches!(rsrc, Type::Var(_) | Type::Error)
                    || matches!(rdst, Type::Var(_) | Type::Error);
                let rigid_src = self.is_rigid_generic(&rsrc);
                let rigid_dst = self.is_rigid_generic(&rdst);
                if rigid_src && is_scalar_castable(&rdst) {
                    // `x as f64` with `x: T`: reads `x`'s bits as a number. For a
                    // handle instantiation that discloses an address and grants no
                    // access (the `handle -> any -> i64` ruling), and an impl's
                    // requirement would reject every `GmBox<str>` for one unused
                    // method, so inside an impl it stays allowed. A free generic
                    // function is judged at each call (G4 round 12: `sum(["ab"])`
                    // and `cv<T>(a) -> f64 { a as f64 }` returned an address as a
                    // number, silently), as the direct `s as f64` is E0100.
                    if self.current_self_type.is_none() {
                        self.note_generic_req(&rsrc, GenReqKind::ScalarCast("as"), *span);
                    }
                } else if rigid_dst && is_scalar_castable(&rsrc) {
                    // `n as T`: a number becomes a `T`; a handle instantiation
                    // would forge one, so every instantiation must be numeric.
                    self.note_generic_req(&rdst, GenReqKind::Numeric("as"), *span);
                } else if inference_pending {
                    self.pending_casts.push((src.clone(), dst.clone(), *span));
                } else {
                    let ptr_cast = is_ptr_like(&rsrc) || is_ptr_like(&rdst);
                    let scalar_cast =
                        is_scalar_castable(&rsrc) && is_scalar_castable(&rdst);
                    if !ptr_cast && !scalar_cast {
                        self.error_with_code(
                            format!(
                                "cannot cast `{rsrc}` to `{rdst}` -- the cast set is integer<->integer, integer<->float, bool->integer, and char<->integer; aggregate and string types cannot be cast (use a conversion function like `to_string`)"
                            ),
                            *span,
                            kryos_errors::codes::E0100,
                        );
                    }
                }
                dst
            }

            // Block expression - type is the type of the last expression.
            Expr::Block { block, .. } => {
                self.env.push_scope();
                // The block's type is its tail expression's type, computed
                // WHILE the block scope is still live -- locals bound earlier
                // in the block (e.g. `{ let a = 5; a + 1 }`) must be in scope
                // for the tail. (Previously the tail was re-inferred AFTER
                // popping the scope, so a tail referencing a block-local
                // failed with "undefined variable" -- which also broke
                // `spawn { let x = ...; use x }`.)
                let mut block_ty = Type::Void;
                let last_idx = block.stmts.len().wrapping_sub(1);
                for (i, stmt) in block.stmts.iter().enumerate() {
                    // A value-position block's tail Stmt::Expr is the block's VALUE,
                    // not a discard -- infer it directly and bypass check_stmt, so the
                    // W0400 must-use lint doesn't false-positive on a Tracked tail
                    // (mirrors infer_block_as_expr). Doing so also avoids the
                    // double-infer that the previous check_stmt + infer_expr produced.
                    if i == last_idx {
                        if let Stmt::Expr { expr, .. } = stmt {
                            block_ty = self.infer_expr(expr);
                            continue;
                        }
                        // A trailing `if ... else ...` is the block's tail
                        // VALUE (mirrors a bare if-expression). It parses as
                        // Stmt::If, so synthesize the equivalent IfExpr.
                        if let Some(if_expr) = stmt.as_value_if_expr() {
                            block_ty = self.infer_expr(&if_expr);
                            continue;
                        }
                        // A trailing `try { .. } catch e { .. }` is the
                        // block's tail VALUE too -- there is no `Expr::
                        // TryCatch` node to synthesize (try/catch is
                        // statement-only in the parser), so handle it
                        // directly. Without this, `let x = { try { 1 }
                        // catch e { 2 } }` typed as `void`, which got
                        // recorded into `resolved_let_types` and silently
                        // overrode the correct MIR-level type inference for
                        // `x` -- the LLVM backend's void-coercion fallback
                        // then substituted a literal `0` at every use site
                        // regardless of the runtime value.
                        if let Stmt::TryCatch {
                            try_block,
                            catch_name,
                            catch_block,
                            span,
                        } = stmt
                        {
                            block_ty = self.infer_try_catch_value_type(
                                try_block, catch_name, catch_block, *span,
                            );
                            continue;
                        }
                    }
                    self.check_stmt(stmt);
                }
                self.env.pop_scope();
                block_ty
            }

            // Comptime block - type is the type of the last expression.
            Expr::ComptimeBlock { body, .. } => {
                self.env.push_scope();
                let last_idx = body.stmts.len().wrapping_sub(1);
                let mut ty = Type::Void;
                for (i, stmt) in body.stmts.iter().enumerate() {
                    // Tail Stmt::Expr is the block's value, not a discard (see Expr::Block).
                    if i == last_idx {
                        if let Stmt::Expr { expr, .. } = stmt {
                            ty = self.infer_expr(expr);
                            continue;
                        }
                    }
                    // LEDGER item 42. `comptime` is NOT a compile-time evaluator
                    // (HANDOFF.md defers that past 1.0). MIR lowering keeps only
                    // the block's VALUE, so a non-tail statement inside it is
                    // handled inconsistently and SILENTLY: measured 2026-08-14,
                    // `println("INSIDE")` never reaches MIR at all and vanishes,
                    // while `n = 99` survives as `_0 = const 99_i64` and takes
                    // effect. A debug print disappearing while the mutation
                    // beside it lands is a silent-wrong-answer-shaped trap: the
                    // user reasonably concludes the block did not run, and is
                    // wrong.
                    //
                    // Rather than pick one of those two behaviours and pretend
                    // the keyword means it, reject the shapes that are not
                    // faithfully supported. Every real use in this repo (9 files:
                    // examples, the e2e/native test corpus) is
                    // `let x = comptime { <pure arithmetic> }`, which is the
                    // value form and stays legal. `let` bindings inside the block
                    // stay legal too -- they are scoped to the block and cannot
                    // be observed from outside it.
                    let offending = match stmt {
                        Stmt::Let { .. } => None,
                        Stmt::Assign { span, .. } => Some(("an assignment", *span)),
                        Stmt::Expr { span, .. } => Some(("a statement call", *span)),
                        Stmt::Return { span, .. } => Some(("a `return`", *span)),
                        Stmt::If { span, .. } => Some(("an `if` statement", *span)),
                        Stmt::For { span, .. } => Some(("a `for` loop", *span)),
                        Stmt::While { span, .. } => Some(("a `while` loop", *span)),
                        Stmt::Break { span, .. } => Some(("a `break`", *span)),
                        Stmt::Continue { span, .. } => Some(("a `continue`", *span)),
                        Stmt::Spawn { span, .. } => Some(("a `spawn`", *span)),
                        Stmt::Throw { span, .. } => Some(("a `throw`", *span)),
                        Stmt::TryCatch { span, .. } => Some(("a `try`/`catch`", *span)),
                        Stmt::DenyBlock { span, .. } => Some(("a `deny!` block", *span)),
                        _ => None,
                    };
                    if let Some((what, span)) = offending {
                        self.error_with_code(
                            format!(
                                "`comptime` does not support {what} -- it is not a compile-time evaluator yet, so a side-effecting statement here is silently dropped or silently applied depending on its shape (measured: a `println` never reaches codegen, an assignment does). Use `comptime {{ <expression> }}` for a compile-time-shaped VALUE, and move the statement outside the block"
                            ),
                            span,
                            kryos_errors::codes::E0110,
                        );
                    }
                    self.check_stmt(stmt);
                }
                self.env.pop_scope();
                ty
            }
            // Quantum blocks - check body, return void for now.
            Expr::QuantumBlock { body, .. } => {
                self.env.push_scope();
                self.check_block(body);
                self.env.pop_scope();
                Type::Void
            }

            // Unsafe block - a plain block whose type is its tail expression's,
            // but while it is being checked, raw-pointer dereference is allowed
            // (E0500 is suppressed). Semantically transparent to codegen.
            Expr::UnsafeBlock { body, .. } => {
                self.env.push_scope();
                self.unsafe_depth += 1;
                let last_idx = body.stmts.len().wrapping_sub(1);
                let mut ty = Type::Void;
                for (i, stmt) in body.stmts.iter().enumerate() {
                    if i == last_idx {
                        if let Stmt::Expr { expr, .. } = stmt {
                            ty = self.infer_expr(expr);
                            continue;
                        }
                    }
                    self.check_stmt(stmt);
                }
                self.unsafe_depth -= 1;
                self.env.pop_scope();
                ty
            }

            // Await expression - for now, just pass through the inner type.
            // A full implementation would unwrap Future<T> → T.
            Expr::Await { value, .. } => self.infer_expr(value),
        }
    }

    // ── Binary operator type checking ────────────────────────────────

    fn check_binary_op(&mut self, op: BinOp, left: &Expr, right: &Expr, span: Span) -> Type {
        // Integer bit-width for promotion; None for non-integers.
        fn int_width(t: &Type) -> Option<u8> {
            match t {
                Type::I8 | Type::U8 => Some(8),
                Type::I16 | Type::U16 => Some(16),
                Type::I32 | Type::U32 => Some(32),
                Type::I64 | Type::U64 => Some(64),
                Type::I128 | Type::U128 => Some(128),
                _ => None,
            }
        }
        // If both are concrete integer types of DIFFERENT widths, the wider
        // one is the arithmetic result (C-style promotion, no narrowing).
        fn wider_concrete_int(a: &Type, b: &Type) -> Option<Type> {
            match (int_width(a), int_width(b)) {
                (Some(wa), Some(wb)) if wa != wb => {
                    Some(if wa >= wb { a.clone() } else { b.clone() })
                }
                _ => None,
            }
        }
        let left_ty = self.infer_expr(left);
        // A generic call beside a u64 operand lands in u64 (`x + id(id(MAX))`).
        let right_ty = if matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod | BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor)
            && matches!(self.engine.resolve(&left_ty), Type::U64)
        {
            self.infer_expr_in(right, &left_ty)
        } else {
            self.infer_expr(right)
        };
        if !self.in_stdlib_fn() {
            self.any_binops.push((left_ty.clone(), right_ty.clone(), span));
        }
        // The range rule for a binary operator (D1): a literal-derived operand meets the OTHER
        // operand's type (`a + 300` with `a: u8`); one that does not fit a narrow operand WIDENS
        // arithmetic and comparison (never truncated; the widened arithmetic carries its computed
        // range to the slot it flows into); everywhere else it is E0111.
        self.ranges.remove(&span);
        self.d1_types.remove(&span);
        if !matches!(op, BinOp::Pow | BinOp::And | BinOp::Or | BinOp::Pipe | BinOp::MatMul) {
            if let Some(rv) = self.binop_range(op, span, left.span(), right.span(), &left_ty, &right_ty) {
                self.ranges.insert(span, rv);
            }
        }
        self.narrow_const_op(op, left, right, span);

        // An integer literal beside a type parameter of the generic body being
        // checked adopts that parameter (`x / 2` in `fn half<T>`): it is folded at
        // each instantiation's `T`, so it must not bind `T` to i64.
        if !matches!(op, BinOp::And | BinOp::Or | BinOp::Pipe | BinOp::MatMul) {
            let l_rigid = self.is_rigid_generic(&left_ty);
            let r_rigid = self.is_rigid_generic(&right_ty);
            if (l_rigid && is_int_literal_expr(right)) || (r_rigid && is_int_literal_expr(left)) {
                let (gen_ty, lit) = if l_rigid { (left_ty.clone(), right) } else { (right_ty.clone(), left) };
                if let Some(v) = int_literal_value(lit) {
                    self.note_generic_req(&gen_ty, GenReqKind::IntLit(v), span);
                }
                if matches!(op, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr) {
                    self.note_generic_req(&gen_ty, GenReqKind::Integer(binop_symbol(op)), span);
                }
                if matches!(op, BinOp::Eq | BinOp::Neq | BinOp::Lt | BinOp::Gt | BinOp::LtEq | BinOp::GtEq) {
                    return Type::Bool;
                }
                return self.engine.resolve(if l_rigid { &left_ty } else { &right_ty });
            }
        }

        match op {
            // Arithmetic: both sides must be the same numeric type.
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod | BinOp::Pow => {
                // G4 round 5: integer `**` is the runtime's i64 `kryos_ipow`;
                // a narrower operand reached codegen with the wrong width (the
                // JIT failed to compile), and a type parameter could be any.
                if op == BinOp::Pow {
                    for t in [&left_ty, &right_ty] {
                        let r = self.engine.resolve(t);
                        if (r.is_integer() && r != Type::I64) || self.is_rigid_var(&r) {
                            self.error_with_code(
                                format!("`**` on integers is defined for `i64` only, found `{r}`; convert with `as i64` (and back with an explicit narrowing cast)"),
                                span,
                                kryos_errors::codes::E0100,
                            );
                            return Type::Error;
                        }
                    }
                }
                // Special case: array concatenation with +.
                if op == BinOp::Add {
                    let resolved_left = self.engine.resolve(&left_ty);
                    let resolved_right = self.engine.resolve(&right_ty);
                    if let (Type::Array { element: e1, .. }, Type::Array { element: e2, .. }) =
                        (&resolved_left, &resolved_right)
                    {
                        // LEDGER item 6: `any_array + [..]` keeps the LEFT element type, so
                        // the right operand's elements are stored into it.
                        self.note_any_store(e1, e2, span, AnyStore::Assign);
                        // G4 round 25: the right operand's elements are stored into the
                        // left's element type, so they are range-checked like any
                        // element store (`[u8] + [300]` stored 44), and concatenation
                        // is not a `dyn` boxing site (`wrap(d) + [B {..}]` segfaulted).
                        self.check_int_literal_range(&resolved_left, right, span);
                        self.check_int_literal_range(&resolved_right, left, span);
                        // Unify element types.
                        if let Err(diag) = self.unify_no_dyn(e1, e2, span) {
                            self.diagnostics.push(diag);
                            return Type::Error;
                        }
                        let elem = self.engine.resolve(e1);
                        // Array concatenation always produces a dynamic array.
                        return Type::Array {
                            element: Box::new(elem),
                            size: None,
                        };
                    }
                }

                // Mixed-width integer arithmetic PROMOTES to the wider type
                // instead of unifying (which would either reject or pin both
                // to the narrower left width and truncate the result --
                // `i8 + i64` stored -65). If BOTH sides are concrete integer
                // types of different widths, skip the unify and return the
                // wider type; the codegen already widens the narrow operand
                // to the operation width.
                {
                    let rl = self.engine.resolve(&left_ty);
                    let rr = self.engine.resolve(&right_ty);
                    if let Some(wide) = wider_concrete_int(&rl, &rr) {
                        return wide;
                    }
                }
                if let Err(diag) = self.engine.unify(&left_ty, &right_ty, span) {
                    self.diagnostics.push(diag);
                    return Type::Error;
                }
                let resolved = self.engine.resolve(&left_ty);
                // Deferred numeric context: both operands are unconstrained
                // type vars (e.g. `|n| |x| x + n` - neither annotation nor
                // literal pins a type). Default to i64; the operands were
                // unified above so one binding fixes both.
                if let Type::Var(_) = resolved {
                    if self.is_rigid_generic(&resolved) {
                        let kind = if op == BinOp::Add { GenReqKind::AddOrStr } else { GenReqKind::Numeric(binop_symbol(op)) };
                        self.note_generic_req(&resolved, kind, span);
                        return resolved;
                    }
                    let _ = self.engine.unify(&resolved, &Type::I64, span);
                    return Type::I64;
                }
                if !resolved.is_numeric() && !resolved.is_error() {
                    // Special case: string concatenation with +.
                    if op == BinOp::Add && resolved == Type::Str {
                        return Type::Str;
                    }
                    let op_sym = match op {
                        BinOp::Add => "+",
                        BinOp::Sub => "-",
                        BinOp::Mul => "*",
                        BinOp::Div => "/",
                        BinOp::Mod => "%",
                        BinOp::Pow => "**",
                        _ => "?",
                    };
                    self.error(
                        format!(
                            "cannot apply `{op_sym}` to type `{resolved}`: expected a numeric type"
                        ),
                        span,
                    );
                    return Type::Error;
                }
                resolved
            }

            // Comparison: both sides same type, result is bool.
            BinOp::Eq | BinOp::Neq | BinOp::Lt | BinOp::Gt | BinOp::LtEq | BinOp::GtEq => {
                if let Err(diag) = self.unify_no_dyn(&left_ty, &right_ty, span) {
                    self.diagnostics.push(diag);
                }
                // G4 round 23: `==` on `dyn` compared the boxes, not the values
                // (two equal structs were `false` as `dyn`).
                let (lr, rr) = (self.engine.resolve(&left_ty), self.engine.resolve(&right_ty));
                if self.holds_dyn(&lr, 0) || self.holds_dyn(&rr, 0) {
                    self.error_with_code(
                        "`dyn` values cannot be compared; compare what their trait methods return",
                        span,
                        kryos_errors::codes::E0110,
                    );
                }
                // `==`/`!=` on a struct, enum, tuple, array or map lowers to a
                // synthesized structural-equality helper in kryos-mir
                // (`ensure_struct_eq_helper`, `ensure_container_eq_helper`,
                // ...) that compares contents, so every type compares by value.
                // ORDERING (< > <= >=) is defined only for scalars and
                // strings. On a struct/enum/array/map it type-checked clean
                // and codegen compared the raw HANDLES -- two equal-valued
                // structs ordered nondeterministically by heap address
                // (allocation-order dependent, differs across backends/runs).
                if matches!(op, BinOp::Lt | BinOp::Gt | BinOp::LtEq | BinOp::GtEq) {
                    let resolved = self.engine.resolve(&left_ty);
                    if matches!(resolved, Type::Var(_)) {
                        // A non-rigid variable inside a generic body is deferred
                        // there (it may join `T`); a concrete late binding is
                        // judged in `check_pending_order`.
                        self.note_generic_req(&resolved, GenReqKind::Ordered(binop_symbol(op)), span);
                        if !self.is_rigid_generic(&resolved) {
                            self.pending_order_checks.push((resolved.clone(), binop_symbol(op), span));
                        }
                    }
                    let ordered = resolved.is_numeric()
                        || matches!(
                            resolved,
                            Type::Str
                                | Type::Char
                                | Type::Bool
                                | Type::USize
                                | Type::ISize
                                | Type::Var(_)
                                | Type::Error
                        );
                    if !ordered {
                        let op_sym = match op {
                            BinOp::Lt => "<",
                            BinOp::Gt => ">",
                            BinOp::LtEq => "<=",
                            _ => ">=",
                        };
                        self.error(
                            format!(
                                "cannot apply `{op_sym}` to type `{resolved}`: ordering is defined for numbers, strings, and chars only -- compare specific fields instead"
                            ),
                            span,
                        );
                        return Type::Error;
                    }
                }
                Type::Bool
            }

            // Logical: both sides bool, result bool.
            BinOp::And | BinOp::Or => {
                if let Err(diag) = self.engine.unify(&Type::Bool, &left_ty, span) {
                    self.diagnostics.push(diag);
                }
                if let Err(diag) = self.engine.unify(&Type::Bool, &right_ty, span) {
                    self.diagnostics.push(diag);
                }
                Type::Bool
            }

            // Bitwise: both sides same integer type.
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => {
                if let Err(diag) = self.engine.unify(&left_ty, &right_ty, span) {
                    self.diagnostics.push(diag);
                    return Type::Error;
                }
                let resolved = self.engine.resolve(&left_ty);
                // Deferred integer context - same Var-defaulting as the
                // arithmetic branch (`|n| |x| x & n`).
                if let Type::Var(_) = resolved {
                    if self.is_rigid_generic(&resolved) {
                        self.note_generic_req(&resolved, GenReqKind::Integer(binop_symbol(op)), span);
                        return resolved;
                    }
                    let _ = self.engine.unify(&resolved, &Type::I64, span);
                    return Type::I64;
                }
                if !resolved.is_integer() && !resolved.is_error() {
                    let op_sym = match op {
                        BinOp::BitAnd => "&",
                        BinOp::BitOr => "|",
                        BinOp::BitXor => "^",
                        BinOp::Shl => "<<",
                        BinOp::Shr => ">>",
                        _ => "?",
                    };
                    self.error(
                        format!("cannot apply `{op_sym}` to type `{resolved}`: expected an integer type"),
                        span,
                    );
                    return Type::Error;
                }
                resolved
            }

            // Pipe is handled separately in infer_expr.
            BinOp::Pipe => {
                // Should not reach here - PipeExpr handles pipes.
                self.engine.resolve(&right_ty)
            }

            // Matrix multiply - both sides numeric.
            BinOp::MatMul => {
                if let Err(diag) = self.engine.unify(&left_ty, &right_ty, span) {
                    self.diagnostics.push(diag);
                }
                self.engine.resolve(&left_ty)
            }
        }
    }
}

// ── Public API ───────────────────────────────────────────────────────

/// Type-check a module, returning all diagnostics found.
/// True when `ty` is a type whose un-annotated closure param we want to flow
/// into MIR rather than defaulting to i64: pointer/heap-represented types
/// (i64-register-sized, no ABI change) plus floats (passed in an i64 slot
/// through the uniform closure ABI; the env-thunk bit-casts the slot to/from
/// the real float type on both backends). Plain integers/bool already work as
/// i64 and are excluded.
fn is_flowable_param_type(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Str
            | Type::Struct { .. }
            | Type::Enum { .. }
            | Type::Array { .. }
            | Type::Tuple { .. }
            | Type::Map { .. }
            | Type::Option { .. }
            | Type::Result { .. }
            | Type::Reference { .. }
            | Type::Shared { .. }
            | Type::Pointer { .. }
            | Type::F32
            | Type::F64
            | Type::Function { .. }
            // G4 round 26: an untyped closure parameter inferred as `dyn` was
            // lowered as a plain integer (no reference taken: use-after-free;
            // printed / compared as an address).
            | Type::DynTrait { .. }
    )
}

/// Does a (fully resolved) type contain a `Result<T, E>` anywhere -- itself, or
/// as an array / map / tuple / `Option` / generic-argument element?
/// Does `ty` carry a `u64` as a payload type argument (`Option<u64>`, `Box2<u64>`, `[Option<u64>]`)?
/// The MIR types an exported EXPRESSION (a `match` scrutinee, an interpolated part, an argument) from its
/// own inference, which reads a literal above i64::MAX as i64: such an expression needs the checker's type.
/// (An unannotated `let` no longer needs this: every let takes the checker's type, see `exports_checker_type`.)
fn type_has_u64_payload(ty: &Type) -> bool {
    fn has_u64(t: &Type) -> bool {
        match t {
            Type::U64 => true,
            Type::Option { inner } => has_u64(inner),
            Type::Result { ok, err } => has_u64(ok) || has_u64(err),
            Type::Enum { generics, .. } | Type::Struct { generics, .. } => generics.iter().any(has_u64),
            Type::Array { element, .. } | Type::Set { element } => has_u64(element),
            Type::Tuple { elements } => elements.iter().any(has_u64),
            Type::Map { key, value } => has_u64(key) || has_u64(value),
            _ => false,
        }
    }
    match ty {
        Type::Option { inner } => has_u64(inner),
        Type::Result { ok, err } => has_u64(ok) || has_u64(err),
        Type::Enum { generics, .. } | Type::Struct { generics, .. } => generics.iter().any(has_u64),
        Type::Array { element, .. } | Type::Set { element } => type_has_u64_payload(element),
        Type::Tuple { elements } => elements.iter().any(type_has_u64_payload),
        Type::Map { key, value } => type_has_u64_payload(key) || type_has_u64_payload(value),
        _ => false,
    }
}

/// Does the checker's resolved type of an unannotated `let` (or of an exported expression) go
/// to the MIR? Every type does, except an integer other than u64: the type engine unifies integer
/// types loosely and does not apply the D1 widening of constant operands (`let f = b + 100` with
/// `b: u8` is a u8 for the program, an i64 for the engine; `max(a, 300)` the reverse), so the MIR's
/// own inference stays the judge of those. A u64 is exported: a literal above i64::MAX, a join, a
/// generic return bound to u64 are decided by the checker and the MIR cannot see them.
/// Which join `typed_int_join` judges, for its diagnostic.
#[derive(Clone, Copy)]
enum JoinKind {
    Array,
    If,
    Match,
}

fn exports_checker_type(ty: &Type, actors: &std::collections::HashSet<String>) -> bool {
    (!ty.is_integer() || matches!(ty, Type::U64)) && !type_mentions_actor(ty, actors)
}

/// An actor handle is erased to an i64 in the MIR (its calls dispatch by that erased type), so a
/// type that names an actor is never exported.
fn type_mentions_actor(ty: &Type, actors: &std::collections::HashSet<String>) -> bool {
    match ty {
        Type::Struct { name, generics } | Type::Enum { name, generics } => {
            actors.contains(name) || generics.iter().any(|g| type_mentions_actor(g, actors))
        }
        Type::Array { element, .. } | Type::Set { element } | Type::Option { inner: element } => {
            type_mentions_actor(element, actors)
        }
        Type::Tuple { elements } => elements.iter().any(|e| type_mentions_actor(e, actors)),
        Type::Map { key, value } => type_mentions_actor(key, actors) || type_mentions_actor(value, actors),
        Type::Result { ok, err } => type_mentions_actor(ok, actors) || type_mentions_actor(err, actors),
        Type::Function { params, ret, .. } => {
            params.iter().any(|p| type_mentions_actor(p, actors)) || type_mentions_actor(ret, actors)
        }
        Type::Reference { inner, .. } | Type::Shared { inner } | Type::Weak { inner } | Type::Pointer { inner, .. } => {
            type_mentions_actor(inner, actors)
        }
        _ => false,
    }
}

fn type_mentions_result(ty: &Type) -> bool {
    match ty {
        Type::Result { .. } => true,
        // The stdlib bridge `Result` enum (see `stdlib_bridge_generics`).
        Type::Enum { name, generics } if name == "Result" => !generics.is_empty(),
        Type::Enum { generics, .. } | Type::Struct { generics, .. } => {
            generics.iter().any(type_mentions_result)
        }
        Type::Array { element, .. } => type_mentions_result(element),
        Type::Map { key, value } => type_mentions_result(key) || type_mentions_result(value),
        Type::Tuple { elements } => elements.iter().any(type_mentions_result),
        Type::Option { inner } => type_mentions_result(inner),
        _ => false,
    }
}

/// Replace every still-unresolved var whose root is in `roots` (an `Ok` / `Err`
/// literal's never-constrained other slot) with `i64`, the slot the MIR gives
/// an unbound enum type parameter. Other vars are left for the caller to reject.
fn default_open_vars(ty: &Type, roots: &std::collections::HashSet<u32>) -> Type {
    let go = |t: &Type| default_open_vars(t, roots);
    match ty {
        Type::Var(id) if roots.contains(id) => Type::I64,
        Type::Array { element, size } => Type::Array {
            element: Box::new(go(element)),
            size: *size,
        },
        Type::Tuple { elements } => Type::Tuple {
            elements: elements.iter().map(go).collect(),
        },
        Type::Map { key, value } => Type::Map {
            key: Box::new(go(key)),
            value: Box::new(go(value)),
        },
        Type::Option { inner } => Type::Option {
            inner: Box::new(go(inner)),
        },
        Type::Result { ok, err } => Type::Result {
            ok: Box::new(go(ok)),
            err: Box::new(go(err)),
        },
        Type::Struct { name, generics } => Type::Struct {
            name: name.clone(),
            generics: generics.iter().map(go).collect(),
        },
        Type::Enum { name, generics } => Type::Enum {
            name: name.clone(),
            generics: generics.iter().map(go).collect(),
        },
        other => other.clone(),
    }
}

/// Convert a resolved concrete `Type` to an AST `TypeExpr` for annotating a
/// lambda param. Returns None for unresolved vars or shapes we can't represent.
fn concrete_type_to_type_expr(ty: &Type) -> Option<TypeExpr> {
    let sp = Span::DUMMY;
    let simple = |n: &str| TypeExpr::Simple {
        name: n.to_string(),
        span: sp,
    };
    let generic = |n: &str, args: Vec<TypeExpr>| TypeExpr::Generic {
        name: n.to_string(),
        args,
        span: sp,
    };
    Some(match ty {
        Type::I8 => simple("i8"),
        Type::I16 => simple("i16"),
        Type::I32 => simple("i32"),
        Type::I64 => simple("i64"),
        Type::I128 => simple("i128"),
        Type::U8 => simple("u8"),
        Type::U16 => simple("u16"),
        Type::U32 => simple("u32"),
        Type::U64 => simple("u64"),
        Type::U128 => simple("u128"),
        Type::F32 => simple("f32"),
        Type::F64 => simple("f64"),
        Type::Bool => simple("bool"),
        Type::Char => simple("char"),
        Type::Str => simple("str"),
        Type::USize => simple("usize"),
        Type::ISize => simple("isize"),
        Type::Struct { name, generics } if generics.is_empty() => simple(name),
        Type::Enum { name, generics } if generics.is_empty() => simple(name),
        Type::Struct { name, generics } | Type::Enum { name, generics } => generic(
            name,
            generics
                .iter()
                .map(concrete_type_to_type_expr)
                .collect::<Option<Vec<_>>>()?,
        ),
        Type::Array { element, size } => TypeExpr::Array {
            element: Box::new(concrete_type_to_type_expr(element)?),
            size: *size,
            span: sp,
        },
        Type::Tuple { elements } => TypeExpr::Tuple {
            elements: elements
                .iter()
                .map(concrete_type_to_type_expr)
                .collect::<Option<Vec<_>>>()?,
            span: sp,
        },
        Type::Map { key, value } => generic(
            "map",
            vec![
                concrete_type_to_type_expr(key)?,
                concrete_type_to_type_expr(value)?,
            ],
        ),
        Type::Option { inner } => generic("Option", vec![concrete_type_to_type_expr(inner)?]),
        Type::Result { ok, err } => generic(
            "Result",
            vec![
                concrete_type_to_type_expr(ok)?,
                concrete_type_to_type_expr(err)?,
            ],
        ),
        // Closure element/param types: lets an UNTYPED `let mut fns = []`
        // holding pushed closures export its resolved `[fn(..) -> R]` element
        // type to MIR, so `fns[k]()`'s return is typed (was erased to i64 --
        // a str/f64-returning closure read out of an untyped array printed
        // raw handle bits; CLAUDE.md untyped-closure-array gotcha).
        Type::Function { params, ret, .. } => TypeExpr::Function {
            params: params
                .iter()
                .map(concrete_type_to_type_expr)
                .collect::<Option<Vec<_>>>()?,
            ret: Box::new(concrete_type_to_type_expr(ret)?),
            span: sp,
        },
        Type::DynTrait { trait_name } => TypeExpr::DynTrait { trait_name: trait_name.clone(), span: sp },
        _ => return None,
    })
}

thread_local! {
    /// Names (as merged into the compiled module) of the functions that came
    /// from the stdlib, filled by the driver's import resolution. (A span's file
    /// id tells modules apart, not which of them is the stdlib.)
    static STDLIB_FNS: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
    /// Span file ids of the stdlib's own modules (B9).
    static STDLIB_FILES: std::cell::RefCell<std::collections::HashSet<u32>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Forget the stdlib function names of the previous compile.
pub fn reset_stdlib_fns() {
    STDLIB_FNS.with(|s| s.borrow_mut().clear());
    STDLIB_FILES.with(|s| s.borrow_mut().clear());
}

/// Record that declarations with spans in file `file_id` are the stdlib's own.
pub fn mark_stdlib_file(file_id: u32) {
    STDLIB_FILES.with(|s| {
        s.borrow_mut().insert(file_id);
    });
}

fn is_stdlib_file(file_id: u32) -> bool {
    STDLIB_FILES.with(|s| s.borrow().contains(&file_id))
}

/// Record that the merged function `name` was imported from the stdlib.
pub fn mark_stdlib_fn(name: &str) {
    STDLIB_FNS.with(|s| {
        s.borrow_mut().insert(name.to_string());
    });
}

/// Was the merged function `name` imported from the stdlib?
pub fn is_stdlib_fn(name: &str) -> bool {
    STDLIB_FNS.with(|s| s.borrow().contains(name))
}

thread_local! {
    /// Builtin names a function of the program (declared, or imported into the
    /// root module) shadows; the driver renamed that function before checking,
    /// so the checker no longer sees it under the builtin's name (G4 round 7).
    static SHADOWED_BUILTINS: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
    /// Every builtin function name the checker registers (filled once).
    static BUILTIN_FN_NAMES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    /// G4 round 31: the parameter positions each builtin declares `i64`.
    static BUILTIN_I64_PARAMS: std::cell::RefCell<std::collections::HashMap<String, Vec<usize>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// The positions of the parameters the builtin `name` declares as `i64`
/// (MIR widens an unsigned narrow argument there with a zero extension).
pub fn builtin_i64_param_positions(name: &str) -> Vec<usize> {
    let _ = builtin_function_names();
    BUILTIN_I64_PARAMS.with(|b| b.borrow().get(name).cloned().unwrap_or_default())
}

/// Record that the program's root module sees a function of its own named
/// `name` in place of the builtin (renamed by the driver before checking).
pub fn mark_shadowed_builtin(name: &str) {
    SHADOWED_BUILTINS.with(|s| {
        s.borrow_mut().insert(name.to_string());
    });
}

/// Forget the shadowed builtin names of the previous compile.
pub fn reset_shadowed_builtins() {
    SHADOWED_BUILTINS.with(|s| s.borrow_mut().clear());
}

fn is_shadowed_builtin(name: &str) -> bool {
    SHADOWED_BUILTINS.with(|s| s.borrow().contains(name))
}

/// Every builtin function name the type checker knows.
pub fn builtin_function_names() -> Vec<String> {
    let have = BUILTIN_FN_NAMES.with(|b| !b.borrow().is_empty());
    if !have {
        let empty = Module { name: String::new(), declarations: Vec::new(), span: Span::DUMMY };
        let _ = type_check_with_lambda_params_inner(&empty);
    }
    BUILTIN_FN_NAMES.with(|b| b.borrow().clone())
}

pub fn type_check(module: &Module) -> Vec<Diagnostic> {
    type_check_with_lambda_params(module).0
}

/// Type-check a module and also return the resolved types of un-annotated
/// lambda parameters (keyed by lambda span), for the MIR lowering to
/// consume.
///
/// Resource-DoS guard (LEDGER item 19, 2026-08-05): a pathological generic
/// instantiation (a generic that pairs/duplicates its own type parameter
/// across a chain of calls, e.g. `fn dup<T>(x: T) -> (T, T)` chained) makes
/// `InferenceEngine::resolve` -- called deep inside `type_check_with_lambda_
/// params_inner`'s unification passes -- deliberately PANIC with the shared
/// `kryos_errors::ResourceLimitExceeded` payload once a bounded type-tree-
/// size limit is hit, rather than let the process exhaust memory or hang
/// unresponsive with no diagnostic (see `resolve`'s own doc comment for the
/// full mechanism). This is the SINGLE point where every caller of
/// `type_check`/`type_check_with_lambda_params` (the driver's compile
/// pipeline, `check_file_with_options_full`, `check_source`, and the LSP's
/// diagnostics pass) gets that panic caught and turned into an ordinary
/// `error[E0113]` diagnostic instead of a raw Rust panic -- any OTHER panic
/// payload is a genuine internal-compiler-error and is re-raised via
/// `resume_unwind` so it still surfaces as a real crash, never silently
/// swallowed.
pub fn type_check_with_lambda_params(
    module: &Module,
) -> (
    Vec<Diagnostic>,
    std::collections::HashMap<Span, Vec<Option<TypeExpr>>>,
    std::collections::HashMap<Span, TypeExpr>,
) {
    let (diagnostics, lambda_params, let_types, _) = type_check_full(module);
    (diagnostics, lambda_params, let_types)
}

/// Type-check a module and rewrite the builtin method calls it accepted
/// (`xs.len()` as `len(xs)`, see `builtin_methods.rs`) into the ordinary calls
/// they mean, so that everything that runs on the module afterwards (ownership
/// analysis, the capability checker, MIR lowering) sees EXACTLY what the global
/// spelling produces. Every pipeline that goes on to those passes with the module
/// it type-checked must call this one, not `type_check` /
/// `type_check_with_lambda_params`, which only report. Same return value as
/// `type_check_with_lambda_params`, plus a diagnostic if an accepted call could
/// not be rewritten (the module must then not be used).
pub fn type_check_elaborated(
    module: &mut Module,
) -> (
    Vec<Diagnostic>,
    std::collections::HashMap<Span, Vec<Option<TypeExpr>>>,
    std::collections::HashMap<Span, TypeExpr>,
) {
    pad_impl_generics(module);
    let (mut diagnostics, lambda_params, let_types, sugar) = type_check_full(module);
    write_back_param_types(module, &let_types);
    diagnostics.extend(generic_trait_diags(module));
    diagnostics.extend(crate::builtin_methods::elaborate_builtin_methods(module, &sugar));
    (diagnostics, lambda_params, let_types)
}

/// G4 round 28: give each unannotated parameter of a named function or method
/// the type the checker inferred for it, so MIR stops lowering it as `i64`
/// (`==` / `<` / printing on its handle).
fn write_back_param_types(module: &mut Module, types: &std::collections::HashMap<Span, TypeExpr>) {
    let fill = |params: &mut Vec<kryos_ast::Param>| {
        for p in params.iter_mut() {
            if p.ty.is_none() && p.name != "self" {
                if let Some(te) = types.get(&TypeChecker::export_key(TypeChecker::PARAM_TYPE_FILE, p.span)) {
                    p.ty = Some(te.clone());
                }
            }
        }
    };
    for d in module.declarations.iter_mut() {
        match d {
            Decl::Function { params, .. } => fill(params),
            Decl::Impl { methods, .. } => {
                for m in methods.iter_mut() {
                    if let Decl::Function { params, .. } = m {
                        fill(params);
                    }
                }
            }
            Decl::Actor { handlers, .. } => {
                for h in handlers.iter_mut() {
                    fill(&mut h.params);
                }
            }
            _ => {}
        }
    }
}

/// An impl naming fewer type parameters than its struct / enum (a bare
/// `impl Box` of `struct Box<T>`, `impl<A> P<A>` of `struct P<A, B>`) gets
/// the missing ones written into the AST, so the checker and MIR lowering
/// see the same `impl<A, __impl_T1> P<A, __impl_T1>`. G4 round 17: the
/// checker alone added them (R15/R16), so lowering erased the unlisted
/// parameter to `i64` and `to_string(self.b)` printed a heap address.
fn pad_impl_generics(module: &mut Module) {
    let mut arity: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for d in &module.declarations {
        if let Decl::Struct { name, generics, .. } | Decl::Enum { name, generics, .. } = d {
            arity.entry(name.clone()).or_insert(generics.len());
        }
    }
    for d in &mut module.declarations {
        if let Decl::Impl { target, generics, span, methods, .. } = d {
            let n = arity.get(target.as_str()).copied().unwrap_or(0);
            for i in generics.len()..n {
                generics.push(kryos_ast::GenericParam { name: format!("__impl_T{i}"), bounds: vec![], span: *span });
            }
            if n == 0 || generics.len() < n {
                continue;
            }
            // `Self` in a generic impl's signatures is `Target<params>` (G4
            // round 17: lowering read a bare `Self` as the erased target and
            // `p.cp().v` was an internal codegen error).
            let self_ty = TypeExpr::Generic {
                name: target.clone(),
                args: generics[..n]
                    .iter()
                    .map(|g| TypeExpr::Simple { name: g.name.clone(), span: g.span })
                    .collect(),
                span: *span,
            };
            for m in methods.iter_mut() {
                if let Decl::Function { params, ret_ty, .. } = m {
                    for p in params.iter_mut() {
                        if let Some(t) = p.ty.as_mut() {
                            replace_self_type(t, &self_ty);
                        }
                    }
                    if let Some(t) = ret_ty.as_mut() {
                        replace_self_type(t, &self_ty);
                    }
                }
            }
        }
    }
}

/// G4 round 19: a trait with type parameters (`trait G<U>`) is usable only
/// through impls called on a concrete receiver. As a bound (`S: G`) its `U` was
/// never tied to the impl's argument, so the caller chose it, and a default
/// method saw a free `U` too: `f(A { v: addr })` returned a forged `[i64]`.
fn generic_trait_diags(module: &Module) -> Vec<Diagnostic> {
    let generic_traits: std::collections::HashSet<&str> = module
        .declarations
        .iter()
        .filter_map(|d| match d {
            Decl::Trait { name, generics, .. } if !generics.is_empty() => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let mut out = Vec::new();
    // A default returning `Self` (`fn me(self) -> Self { self }`) hands back the
    // trait's view of the value, which is not lowered per impl: a method called
    // on the result of a generic receiver (`Box { v: addr }.me().sz()`, also
    // through a bound) bound to a same-named free function and wrote through an
    // integer. Not supported in a default; declare it per impl instead.
    for d in &module.declarations {
        if let Decl::Trait { name, methods, .. } = d {
            for m in methods {
                if let Decl::Function { name: mname, body: Some(_), ret_ty: Some(rt), span, .. } = m {
                    if type_expr_mentions_self(rt) {
                        out.push(
                            Diagnostic::error(format!(
                                "default method `{mname}` of `trait {name}` returns `Self`; a trait default cannot return the implementing value"
                            ))
                            .with_label(*span, "here")
                            .with_code(kryos_errors::codes::E0110)
                            .with_note("declare the method without a body in the trait and implement it in each impl"),
                        );
                    }
                }
                // G4 round 20: `fn me(self) -> dyn Sz { return self }` made the
                // `dyn` from the default's view of `self`, so a generic impl's
                // requirements on `T` were never judged (`len` of an integer).
                if let Decl::Function { name: mname, body: Some(b), ret_ty: Some(rt), span, .. } = m {
                    if type_expr_mentions_dyn(rt) && block_may_use_name(b, "self") {
                        out.push(
                            Diagnostic::error(format!(
                                "default method `{mname}` of `trait {name}` returns a `dyn` and uses `self`; a trait default cannot turn the implementing value into a `dyn`"
                            ))
                            .with_label(*span, "here")
                            .with_code(kryos_errors::codes::E0110)
                            .with_note("declare the method without a body in the trait and implement it in each impl"),
                        );
                    }
                }
            }
        }
    }
    // G4 round 23: an actor message is queued without boxing, so a `dyn`
    // handler argument arrived as the raw struct (segfault); actor state is
    // zero-initialised, which is no valid `dyn`.
    for d in &module.declarations {
        if let Decl::Actor { name, state_fields, handlers, .. } = d {
            let bad_state = state_fields.iter().find(|f| type_expr_mentions_dyn_any(&f.ty));
            let bad_handler = handlers.iter().find(|h| {
                h.params.iter().filter_map(|p| p.ty.as_ref()).any(type_expr_mentions_dyn_any)
                    || h.ret_ty.as_ref().is_some_and(type_expr_mentions_dyn_any)
            });
            if let Some(f) = bad_state {
                out.push(
                    Diagnostic::error(format!("actor `{name}`: state field `{}` cannot hold a `dyn` value", f.name))
                        .with_label(f.span, "here")
                        .with_code(kryos_errors::codes::E0110),
                );
            }
            if let Some(h) = bad_handler {
                out.push(
                    Diagnostic::error(format!(
                        "actor `{name}`: message `{}` cannot pass a `dyn` value; send a concrete type",
                        h.name
                    ))
                    .with_label(h.span, "here")
                    .with_code(kryos_errors::codes::E0110),
                );
            }
        }
    }
    if generic_traits.is_empty() {
        return out;
    }
    let check_bounds = |gps: &[kryos_ast::GenericParam], out: &mut Vec<Diagnostic>| {
        for gp in gps {
            for b in &gp.bounds {
                if generic_traits.contains(b.as_str()) {
                    out.push(
                        Diagnostic::error(format!(
                            "`{}: {b}`: a trait with type parameters cannot be used as a bound (its type arguments cannot be named here)",
                            gp.name
                        ))
                        .with_label(gp.span, "here")
                        .with_code(kryos_errors::codes::E0110),
                    );
                }
            }
        }
    };
    for d in &module.declarations {
        match d {
            Decl::Function { generics, .. } | Decl::Struct { generics, .. } | Decl::Enum { generics, .. } => {
                check_bounds(generics, &mut out)
            }
            Decl::Impl { generics, methods, .. } | Decl::Trait { generics, methods, .. } => {
                check_bounds(generics, &mut out);
                for m in methods {
                    if let Decl::Function { generics: mg, .. } = m {
                        check_bounds(mg, &mut out);
                    }
                }
            }
            _ => {}
        }
        if let Decl::Trait { name, generics, methods, .. } = d {
            if generics.is_empty() {
                continue;
            }
            let tparams: Vec<&str> = generics.iter().map(|g| g.name.as_str()).collect();
            for m in methods {
                if let Decl::Function { name: mname, params, ret_ty, body: Some(b), span, .. } = m {
                    // A default that never touches `self` and whose signature does
                    // not name the trait's parameters holds no value of type `U`
                    // (`fn describe(self) -> str { "a container" }`): allowed.
                    let sig_names_param = params
                        .iter()
                        .filter_map(|p| p.ty.as_ref())
                        .chain(ret_ty.as_ref())
                        .any(|t| type_expr_mentions_any(t, &tparams));
                    if !sig_names_param && !block_may_use_name(b, "self") {
                        continue;
                    }
                    out.push(
                        Diagnostic::error(format!(
                            "default method `{mname}` in `trait {name}<..>`: a default of a trait with type parameters cannot use `self` or name those parameters"
                        ))
                        .with_label(*span, "here")
                        .with_code(kryos_errors::codes::E0110)
                        .with_note("declare the method without a body in the trait and implement it in each impl"),
                    );
                }
            }
        }
    }
    out
}

fn type_expr_mentions_dyn_any(t: &TypeExpr) -> bool {
    match t {
        TypeExpr::DynTrait { .. } => true,
        TypeExpr::Generic { args, .. } => args.iter().any(type_expr_mentions_dyn_any),
        TypeExpr::Tuple { elements, .. } => elements.iter().any(type_expr_mentions_dyn_any),
        TypeExpr::Function { params, ret, .. } => {
            params.iter().any(type_expr_mentions_dyn_any) || type_expr_mentions_dyn_any(ret)
        }
        TypeExpr::Array { element: inner, .. }
        | TypeExpr::Optional { inner, .. }
        | TypeExpr::Reference { inner, .. }
        | TypeExpr::Shared { inner, .. }
        | TypeExpr::Weak { inner, .. }
        | TypeExpr::Pointer { inner, .. } => type_expr_mentions_dyn_any(inner),
        _ => false,
    }
}

/// A `dyn` nested inside a container (array / map / tuple / Option / Result /
/// generic argument); a bare `dyn` and function types do not count.
fn container_dyn(t: &Type) -> bool {
    let inner = |x: &Type| matches!(x, Type::DynTrait { .. }) || container_dyn(x);
    match t {
        Type::Array { element, .. } => inner(element),
        Type::Set { element } => inner(element),
        Type::Option { inner: i } => inner(i),
        Type::Result { ok, err } => inner(ok) || inner(err),
        Type::Map { key, value } => inner(key) || inner(value),
        Type::Tuple { elements } => elements.iter().any(inner),
        Type::Struct { generics, .. } | Type::Enum { generics, .. } => generics.iter().any(inner),
        _ => false,
    }
}

fn type_has_f32(t: &Type) -> bool {
    match t {
        Type::F32 => true,
        Type::Array { element, .. } => type_has_f32(element),
        Type::Option { inner } => type_has_f32(inner),
        Type::Result { ok, err } => type_has_f32(ok) || type_has_f32(err),
        Type::Map { key, value } => type_has_f32(key) || type_has_f32(value),
        Type::Tuple { elements } => elements.iter().any(type_has_f32),
        Type::Function { params, ret, .. } => params.iter().any(type_has_f32) || type_has_f32(ret),
        Type::Struct { generics, .. } | Type::Enum { generics, .. } => generics.iter().any(type_has_f32),
        _ => false,
    }
}

fn type_has_dyn(t: &Type) -> bool {
    match t {
        Type::DynTrait { .. } => true,
        Type::Array { element, .. } => type_has_dyn(element),
        Type::Option { inner } => type_has_dyn(inner),
        Type::Result { ok, err } => type_has_dyn(ok) || type_has_dyn(err),
        Type::Map { key, value } => type_has_dyn(key) || type_has_dyn(value),
        Type::Tuple { elements } => elements.iter().any(type_has_dyn),
        Type::Function { params, ret, .. } => params.iter().any(type_has_dyn) || type_has_dyn(ret),
        Type::Struct { generics, .. } | Type::Enum { generics, .. } => generics.iter().any(type_has_dyn),
        _ => false,
    }
}

fn type_expr_mentions_dyn_of(t: &TypeExpr, tr: &str) -> bool {
    match t {
        TypeExpr::DynTrait { trait_name, .. } => trait_name == tr,
        TypeExpr::Generic { args, .. } => args.iter().any(|a| type_expr_mentions_dyn_of(a, tr)),
        TypeExpr::Tuple { elements, .. } => elements.iter().any(|a| type_expr_mentions_dyn_of(a, tr)),
        TypeExpr::Function { params, ret, .. } => {
            params.iter().any(|a| type_expr_mentions_dyn_of(a, tr)) || type_expr_mentions_dyn_of(ret, tr)
        }
        TypeExpr::Array { element: inner, .. }
        | TypeExpr::Optional { inner, .. }
        | TypeExpr::Reference { inner, .. }
        | TypeExpr::Shared { inner, .. }
        | TypeExpr::Weak { inner, .. }
        | TypeExpr::Pointer { inner, .. } => type_expr_mentions_dyn_of(inner, tr),
        _ => false,
    }
}

/// Replace `dyn <tr>` by `with` throughout `t` (a trait signature's `Self`).
/// G4 round 27: a type with each generic parameter's variable written as a
/// named type (`T`), for MIR to substitute per instantiation.
fn name_generic_vars(t: &Type, roots: &[(u32, String)]) -> Type {
    let go = |x: &Type| name_generic_vars(x, roots);
    match t {
        Type::Var(id) => match roots.iter().find(|(r, _)| r == id) {
            Some((_, n)) => Type::Struct { name: n.clone(), generics: vec![] },
            None => t.clone(),
        },
        Type::Array { element, size } => Type::Array { element: Box::new(go(element)), size: *size },
        Type::Set { element } => Type::Set { element: Box::new(go(element)) },
        Type::Option { inner } => Type::Option { inner: Box::new(go(inner)) },
        Type::Result { ok, err } => Type::Result { ok: Box::new(go(ok)), err: Box::new(go(err)) },
        Type::Map { key, value } => Type::Map { key: Box::new(go(key)), value: Box::new(go(value)) },
        Type::Tuple { elements: es } => Type::Tuple { elements: es.iter().map(go).collect() },
        Type::Struct { name, generics } => Type::Struct { name: name.clone(), generics: generics.iter().map(go).collect() },
        Type::Enum { name, generics } => Type::Enum { name: name.clone(), generics: generics.iter().map(go).collect() },
        Type::Function { params, ret, caps } => Type::Function {
            params: params.iter().map(go).collect(),
            ret: Box::new(go(ret)),
            caps: caps.clone(),
        },
        _ => t.clone(),
    }
}

fn subst_dyn_named(t: &Type, tr: &str, with: &Type) -> Type {
    let go = |x: &Type| subst_dyn_named(x, tr, with);
    match t {
        Type::DynTrait { trait_name } if trait_name == tr => with.clone(),
        Type::Array { element, .. } => {
            let mut c = t.clone();
            if let Type::Array { element: e, .. } = &mut c {
                *e = Box::new(go(element));
            }
            c
        }
        Type::Option { inner } => Type::Option { inner: Box::new(go(inner)) },
        Type::Result { ok, err } => Type::Result { ok: Box::new(go(ok)), err: Box::new(go(err)) },
        Type::Map { key, value } => Type::Map { key: Box::new(go(key)), value: Box::new(go(value)) },
        Type::Tuple { elements: es } => Type::Tuple { elements: es.iter().map(go).collect() },
        Type::Function { params, ret, caps } => Type::Function {
            params: params.iter().map(go).collect(),
            ret: Box::new(go(ret)),
            caps: caps.clone(),
        },
        _ => t.clone(),
    }
}

fn type_expr_mentions_dyn(t: &TypeExpr) -> bool {
    match t {
        TypeExpr::DynTrait { .. } => true,
        TypeExpr::Simple { .. } => false,
        TypeExpr::Generic { args, .. } => args.iter().any(type_expr_mentions_dyn),
        TypeExpr::Tuple { elements, .. } => elements.iter().any(type_expr_mentions_dyn),
        TypeExpr::Function { params, ret, .. } => {
            params.iter().any(type_expr_mentions_dyn) || type_expr_mentions_dyn(ret)
        }
        TypeExpr::Array { element: inner, .. }
        | TypeExpr::Optional { inner, .. }
        | TypeExpr::Reference { inner, .. }
        | TypeExpr::Shared { inner, .. }
        | TypeExpr::Weak { inner, .. }
        | TypeExpr::Pointer { inner, .. } => type_expr_mentions_dyn(inner),
        _ => true,
    }
}

fn type_expr_mentions_any(t: &TypeExpr, names: &[&str]) -> bool {
    match t {
        TypeExpr::Simple { name, .. } => names.contains(&name.as_str()),
        TypeExpr::Generic { name, args, .. } => {
            names.contains(&name.as_str()) || args.iter().any(|a| type_expr_mentions_any(a, names))
        }
        TypeExpr::Tuple { elements, .. } => elements.iter().any(|a| type_expr_mentions_any(a, names)),
        TypeExpr::Function { params, ret, .. } => {
            params.iter().any(|a| type_expr_mentions_any(a, names)) || type_expr_mentions_any(ret, names)
        }
        TypeExpr::Array { element: inner, .. }
        | TypeExpr::Optional { inner, .. }
        | TypeExpr::Reference { inner, .. }
        | TypeExpr::Shared { inner, .. }
        | TypeExpr::Weak { inner, .. }
        | TypeExpr::Pointer { inner, .. } => type_expr_mentions_any(inner, names),
        // Unknown shapes count as a mention (fail closed).
        _ => true,
    }
}

/// Whether `name` may be referenced in `b`. Fail closed: any statement or
/// expression form not walked here counts as a use.
fn block_may_use_name(b: &kryos_ast::Block, name: &str) -> bool {
    b.stmts.iter().any(|s| stmt_may_use_name(s, name))
}

fn stmt_may_use_name(s: &kryos_ast::Stmt, name: &str) -> bool {
    use kryos_ast::Stmt;
    match s {
        Stmt::Let { value, .. } => value.as_ref().is_some_and(|v| expr_may_use_name(v, name)),
        Stmt::Return { value, .. } => value.as_ref().is_some_and(|v| expr_may_use_name(v, name)),
        Stmt::Expr { expr, .. } | Stmt::Throw { expr, .. } => expr_may_use_name(expr, name),
        Stmt::Break { .. } | Stmt::Continue { .. } => false,
        _ => true,
    }
}

fn expr_may_use_name(e: &Expr, name: &str) -> bool {
    use kryos_ast::StringPart;
    let any = |es: &[Expr]| es.iter().any(|x| expr_may_use_name(x, name));
    match e {
        Expr::IntLiteral { .. }
        | Expr::FloatLiteral { .. }
        | Expr::StringLiteral { .. }
        | Expr::CharLiteral { .. }
        | Expr::BoolLiteral { .. }
        | Expr::NoneLiteral { .. } => false,
        Expr::Identifier { name: n, .. } => n == name,
        Expr::InterpolatedString { parts, .. } => parts.iter().any(|p| match p {
            StringPart::Literal(_) => false,
            StringPart::Expr(x) => expr_may_use_name(x, name),
        }),
        Expr::FieldAccess { object, .. } => expr_may_use_name(object, name),
        Expr::IndexAccess { object, index, .. } => {
            expr_may_use_name(object, name) || expr_may_use_name(index, name)
        }
        Expr::BinaryOp { left, right, .. } => expr_may_use_name(left, name) || expr_may_use_name(right, name),
        Expr::UnaryOp { operand, .. } => expr_may_use_name(operand, name),
        Expr::FnCall { callee, args, .. } => expr_may_use_name(callee, name) || any(args),
        Expr::MethodCall { object, args, .. } => expr_may_use_name(object, name) || any(args),
        Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => any(elements),
        _ => true,
    }
}

fn type_expr_mentions_self(t: &TypeExpr) -> bool {
    match t {
        TypeExpr::Simple { name, .. } => name == "Self",
        TypeExpr::Generic { args, .. } => args.iter().any(type_expr_mentions_self),
        TypeExpr::Tuple { elements, .. } => elements.iter().any(type_expr_mentions_self),
        TypeExpr::Function { params, ret, .. } => {
            params.iter().any(type_expr_mentions_self) || type_expr_mentions_self(ret)
        }
        TypeExpr::Array { element: inner, .. }
        | TypeExpr::Optional { inner, .. }
        | TypeExpr::Reference { inner, .. }
        | TypeExpr::Shared { inner, .. }
        | TypeExpr::Weak { inner, .. }
        | TypeExpr::Pointer { inner, .. } => type_expr_mentions_self(inner),
        _ => false,
    }
}

fn replace_self_type(t: &mut TypeExpr, self_ty: &TypeExpr) {
    match t {
        TypeExpr::Simple { name, .. } if name == "Self" => *t = self_ty.clone(),
        TypeExpr::Generic { args, .. } => args.iter_mut().for_each(|a| replace_self_type(a, self_ty)),
        TypeExpr::Tuple { elements, .. } => elements.iter_mut().for_each(|a| replace_self_type(a, self_ty)),
        TypeExpr::Function { params, ret, .. } => {
            params.iter_mut().for_each(|a| replace_self_type(a, self_ty));
            replace_self_type(ret, self_ty);
        }
        TypeExpr::Array { element: inner, .. }
        | TypeExpr::Optional { inner, .. }
        | TypeExpr::Reference { inner, .. }
        | TypeExpr::Shared { inner, .. }
        | TypeExpr::Weak { inner, .. }
        | TypeExpr::Pointer { inner, .. } => replace_self_type(inner, self_ty),
        _ => {}
    }
}

/// `type_check_with_lambda_params` plus the builtin method calls it accepted.
/// This is the single point that turns the resource-limit panic into E0113.
fn type_check_full(
    module: &Module,
) -> (
    Vec<Diagnostic>,
    std::collections::HashMap<Span, Vec<Option<TypeExpr>>>,
    std::collections::HashMap<Span, TypeExpr>,
    BuiltinMethodSugar,
) {
    match kryos_errors::ResourceLimitExceeded::catch(std::panic::AssertUnwindSafe(|| {
        type_check_with_lambda_params_inner(module)
    })) {
        Ok(result) => result,
        Err(limit) => (
            vec![Diagnostic::error(limit.message).with_code(kryos_errors::codes::E0113)],
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
            BuiltinMethodSugar::default(),
        ),
    }
}

fn type_check_with_lambda_params_inner(
    module: &Module,
) -> (
    Vec<Diagnostic>,
    std::collections::HashMap<Span, Vec<Option<TypeExpr>>>,
    std::collections::HashMap<Span, TypeExpr>,
    BuiltinMethodSugar,
) {
    let mut checker = TypeChecker::new();
    for d in &module.declarations {
        if let Decl::Trait { name, methods, .. } = d {
            for m in methods {
                if let Decl::Function { name: mname, params, ret_ty, .. } = m {
                    let slot = |t: Option<&TypeExpr>| match t {
                        Some(t) => (type_expr_mentions_self(t), type_expr_mentions_dyn_of(t, name)),
                        None => (false, false),
                    };
                    let ps: Vec<(bool, bool)> =
                        params.iter().filter(|p| p.name != "self").map(|p| slot(p.ty.as_ref())).collect();
                    checker.trait_slots.insert((name.clone(), mname.clone()), (ps, slot(ret_ty.as_ref())));
                    // G4 round 21: a `Self` RETURN through `dyn` came back as the
                    // raw struct typed `dyn` (`a.mk()`, `[Self]`, `fn() -> Self`).
                    let takes_self = params
                        .iter()
                        .filter(|p| p.name != "self")
                        .filter_map(|p| p.ty.as_ref())
                        .chain(ret_ty.as_ref())
                        .any(type_expr_mentions_self);
                    if takes_self {
                        checker.self_param_traits.entry(name.clone()).or_insert_with(|| mname.clone());
                    }
                }
            }
        }
    }

    // Register built-in functions that are always available.
    // println/print/eprintln accept any type - codegen converts non-string
    // args to strings via kryos_builtin_to_string at call time.
    checker.env.define_function(FunctionSig {
        name: "println".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("value".to_string(), Type::Error)],
        ret: Type::Void,
    });

    // print(value: any) -> void  (no newline)
    checker.env.define_function(FunctionSig {
        name: "print".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("value".to_string(), Type::Error)],
        ret: Type::Void,
    });

    // eprintln(value: any) -> void  (stderr + newline)
    checker.env.define_function(FunctionSig {
        name: "eprintln".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("value".to_string(), Type::Error)],
        ret: Type::Void,
    });

    // exit(code: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "exit".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("code".to_string(), Type::I64)],
        ret: Type::Void,
    });

    // abort() -> void  (terminates the process abnormally; ambient like exit)
    checker.env.define_function(FunctionSig {
        name: "abort".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::Void,
    });

    // range(start, end) -> [i64]  (conceptually returns an integer sequence;
    // the MIR lowering special-cases this into a counter loop)
    checker.env.define_function(FunctionSig {
        name: "range".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("start".to_string(), Type::I64),
            ("end".to_string(), Type::I64),
        ],
        ret: Type::Array {
            element: Box::new(Type::I64),
            size: None,
        },
    });

    // len(collection) -> i64 - accepts any collection type (str, array, map).
    // Codegen passes the opaque handle to kryos_builtin_len which reads
    // the length field at offset 0 (shared across all collection types).
    checker.env.define_function(FunctionSig {
        name: "len".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("collection".to_string(), Type::Error)],
        ret: Type::I64,
    });

    // to_string(value) -> str - accepts any type.
    checker.env.define_function(FunctionSig {
        name: "to_string".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("value".to_string(), Type::Error)],
        ret: Type::Str,
    });

    // chan() -> i64  (create a new channel)
    checker.env.define_function(FunctionSig {
        name: "chan".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::I64,
    });

    // send(ch, value) -> void
    checker.env.define_function(FunctionSig {
        name: "send".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("ch".to_string(), Type::I64),
            ("value".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // recv(ch) -> i64
    checker.env.define_function(FunctionSig {
        name: "recv".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("ch".to_string(), Type::I64)],
        ret: Type::I64,
    });

    // chan_try_recv(ch) -> i64 status (1 data / 0 empty / -1 closed) - non-blocking.
    checker.env.define_function(FunctionSig {
        name: "chan_try_recv".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("ch".to_string(), Type::I64)],
        ret: Type::I64,
    });

    // chan_last_recv() -> i64 value of the most recent successful try_recv on this thread.
    checker.env.define_function(FunctionSig {
        name: "chan_last_recv".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::I64,
    });

    // file_read(path: str) -> str - read entire file to string
    checker.env.define_function(FunctionSig {
        name: "file_read".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("path".to_string(), Type::Str)],
        ret: Type::Str,
    });

    // file_write(path: str, content: str) -> i64 - write string to file (0=ok, -1=err)
    checker.env.define_function(FunctionSig {
        name: "file_write".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("path".to_string(), Type::Str),
            ("content".to_string(), Type::Str),
        ],
        ret: Type::I64,
    });

    // file_exists(path: str) -> i64 - 1 if exists, 0 if not
    checker.env.define_function(FunctionSig {
        name: "file_exists".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("path".to_string(), Type::Str)],
        ret: Type::I64,
    });

    // append_file(path: str, content: str) -> i64 - append string to file (0=ok, -1=err)
    checker.env.define_function(FunctionSig {
        name: "append_file".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("path".to_string(), Type::Str),
            ("content".to_string(), Type::Str),
        ],
        ret: Type::I64,
    });

    // file_size(path: str) -> i64 - byte size of file, -1 on error
    checker.env.define_function(FunctionSig {
        name: "file_size".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("path".to_string(), Type::Str)],
        ret: Type::I64,
    });

    // Legacy file IO aliases: read_file/write_file mirror file_read/file_write.
    // These exist because the LLVM codegen and several v1.x examples used the
    // *_file form; the canonical name is the file_* form.
    checker.env.define_function(FunctionSig {
        name: "read_file".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("path".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "write_file".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("path".to_string(), Type::Str),
            ("content".to_string(), Type::Str),
        ],
        ret: Type::I64,
    });

    // create_dir(path: str) -> i64 - create directory recursively
    checker.env.define_function(FunctionSig {
        name: "create_dir".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("path".to_string(), Type::Str)],
        ret: Type::I64,
    });

    // read_line() -> str - read one line from stdin
    checker.env.define_function(FunctionSig {
        name: "read_line".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::Str,
    });

    // map_has(m, key) -> bool. The key is lenient (Type::Error) like
    // `contains` and `map_delete`, so it works on BOTH str- and int-keyed
    // maps (the hardcoded `key: str` rejected `map_has(int_map, 1)` with
    // E0100 even though the MIR dispatches to kryos_map_has / _str by the
    // map's key type -- map_has was the one remaining holdout of the three
    // key-membership builtins).
    // G4-V2: the map parameter is a real `map<K, V>` (it was the lenient
    // `any`, so `map_has(4096, 1)` and a tensor handle passed as a map reached
    // the runtime and dereferenced the integer).
    let (map_has_k, map_has_v) = {
        let k = checker.engine.fresh_var();
        let v = checker.engine.fresh_var();
        match (k, v) {
            (Type::Var(a), Type::Var(b)) => (a, b),
            _ => unreachable!(),
        }
    };
    checker.env.define_function(FunctionSig {
        name: "map_has".to_string(),
        generic_params: vec!["K".to_string(), "V".to_string()],
        generic_var_ids: vec![map_has_k, map_has_v],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("m".to_string(), Type::Map { key: Box::new(Type::Var(map_has_k)), value: Box::new(Type::Var(map_has_v)) }),
            ("key".to_string(), Type::Error),
        ],
        ret: Type::Bool,
    });

    // map_delete(m, key) -> map. The key is lenient (Type::Error) like
    // `contains`, so it works on BOTH str- and int-keyed maps (a hardcoded
    // `key: str` rejected `map_delete(int_map, 1)` with E0100, even though
    // the MIR dispatches to kryos_map_delete / _str by the map's key type).
    // Returns the map handle for `m = map_delete(m, k)`.
    // G4-V2: the map parameter is a real `map<K, V>` (it was the lenient
    // `any`, so `map_delete(4096, 1)` and a tensor handle passed as a map reached
    // the runtime and dereferenced the integer).
    let (map_delete_k, map_delete_v) = {
        let k = checker.engine.fresh_var();
        let v = checker.engine.fresh_var();
        match (k, v) {
            (Type::Var(a), Type::Var(b)) => (a, b),
            _ => unreachable!(),
        }
    };
    checker.env.define_function(FunctionSig {
        name: "map_delete".to_string(),
        generic_params: vec!["K".to_string(), "V".to_string()],
        generic_var_ids: vec![map_delete_k, map_delete_v],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("m".to_string(), Type::Map { key: Box::new(Type::Var(map_delete_k)), value: Box::new(Type::Var(map_delete_v)) }),
            ("key".to_string(), Type::Error),
        ],
        ret: Type::Map { key: Box::new(Type::Var(map_delete_k)), value: Box::new(Type::Var(map_delete_v)) },
    });

    // map_keys(m) -> [str]
    checker.env.define_function(FunctionSig {
        name: "map_keys".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("m".to_string(), Type::Error)],
        ret: Type::Error,
    });

    // env_get(key: str) -> str - get environment variable
    checker.env.define_function(FunctionSig {
        name: "env_get".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("key".to_string(), Type::Str)],
        ret: Type::Str,
    });

    // time_now() -> i64 - Unix timestamp in seconds
    checker.env.define_function(FunctionSig {
        name: "time_now".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::I64,
    });

    // sleep(ms: i64) -> void - block the current task for `ms` milliseconds
    checker.env.define_function(FunctionSig {
        name: "sleep".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("ms".to_string(), Type::I64)],
        ret: Type::Void,
    });

    // ---------------------------------------------------------------------
    // Cooperative async executor (real interleaving via await / yield).
    //   coop_spawn(task) -> i64   register a cooperative task; returns id
    //   coop_yield()      -> void hand control to the scheduler (await point)
    //   coop_run()        -> void drive all tasks to completion
    //   coop_reset()      -> void clear the executor (queue + order log)
    //   coop_record(s)    -> void append a tag to the order log
    //   coop_order()      -> str  the recorded interleaving order
    // ---------------------------------------------------------------------
    checker.env.define_function(FunctionSig {
        name: "coop_spawn".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        // The argument is a task expression handled specially at lowering; the
        // checker accepts any single argument type (Type::Error = wildcard).
        params: vec![("task".to_string(), Type::Error)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "coop_yield".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::Void,
    });
    checker.env.define_function(FunctionSig {
        name: "coop_run".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::Void,
    });
    checker.env.define_function(FunctionSig {
        name: "coop_reset".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::Void,
    });
    checker.env.define_function(FunctionSig {
        name: "coop_record".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("tag".to_string(), Type::Str)],
        ret: Type::Void,
    });
    checker.env.define_function(FunctionSig {
        name: "coop_order".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::Str,
    });

    // close_chan(ch: chan) -> void - close a channel (further sends panic, recvs drain then 0)
    checker.env.define_function(FunctionSig {
        name: "close_chan".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("ch".to_string(), Type::I64)],
        ret: Type::Void,
    });

    // chan_is_closed(ch: chan) -> i64 - 1 if the channel was closed, else 0.
    // Lets a producer/worker stop when its driving channel is closed.
    checker.env.define_function(FunctionSig {
        name: "chan_is_closed".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("ch".to_string(), Type::I64)],
        ret: Type::I64,
    });

    // ---------------------------------------------------------------------
    // Low-level FFI helpers - used by stdlib `extern { ... }` blocks that
    // need raw byte access. All take/return i64 (handles or pointers cast
    // to i64) to avoid distinguishing between `ptr` and `i64` in the user
    // surface.
    // ---------------------------------------------------------------------

    // str_to_ptr(s: str) -> i64 - raw data pointer (as i64) of a string.
    checker.env.define_function(FunctionSig {
        name: "str_to_ptr".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::I64,
    });

    // arr_to_ptr(arr) -> i64 - raw handle pointer (as i64) of an array. The
    // array handle IS its header pointer, so this is the sanctioned FFI shim
    // that replaced the (now-rejected) `arr as i64` cast. Param is opaque
    // (any collection handle), same convention as `len`.
    checker.env.define_function(FunctionSig {
        name: "arr_to_ptr".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("arr".to_string(), Type::Error)],
        ret: Type::I64,
    });

    // buf_to_str(ptr: i64, len: i64) -> str - copy `len` bytes at `ptr` to a new string.
    checker.env.define_function(FunctionSig {
        name: "buf_to_str".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("ptr".to_string(), Type::I64),
            ("len".to_string(), Type::I64),
        ],
        ret: Type::Str,
    });

    // alloc(size: i64) -> i64 - allocate `size` zero-initialized bytes. Returns 0 on failure.
    checker.env.define_function(FunctionSig {
        name: "alloc".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("size".to_string(), Type::I64)],
        ret: Type::I64,
    });

    // free_bytes(ptr: i64, size: i64) -> void - release memory from `alloc`.
    checker.env.define_function(FunctionSig {
        name: "free_bytes".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("ptr".to_string(), Type::I64),
            ("size".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // ptr_byte_at(ptr: i64, i: i64) -> i64 - read byte at offset.
    checker.env.define_function(FunctionSig {
        name: "ptr_byte_at".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("ptr".to_string(), Type::I64),
            ("i".to_string(), Type::I64),
        ],
        ret: Type::I64,
    });

    // ptr_set_byte(ptr: i64, i: i64, b: i64) -> void - write byte at offset.
    checker.env.define_function(FunctionSig {
        name: "ptr_set_byte".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("ptr".to_string(), Type::I64),
            ("i".to_string(), Type::I64),
            ("b".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // handle_to_str(handle: i64) -> str - reinterpret KryosString handle as typed str.
    checker.env.define_function(FunctionSig {
        name: "handle_to_str".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("handle".to_string(), Type::I64)],
        ret: Type::Str,
    });

    // ptr_read_i64(ptr: i64, i: i64) -> i64 - read 8-byte slot at i*8.
    checker.env.define_function(FunctionSig {
        name: "ptr_read_i64".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("ptr".to_string(), Type::I64),
            ("i".to_string(), Type::I64),
        ],
        ret: Type::I64,
    });

    // ptr_write_i64(ptr: i64, i: i64, v: i64) -> void.
    checker.env.define_function(FunctionSig {
        name: "ptr_write_i64".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("ptr".to_string(), Type::I64),
            ("i".to_string(), Type::I64),
            ("v".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // assert(condition: bool, msg: str) -> void - abort if condition is false
    checker.env.define_function(FunctionSig {
        name: "assert".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("condition".to_string(), Type::Bool),
            ("msg".to_string(), Type::Str),
        ],
        ret: Type::Void,
    });

    // assert_eq(left, right) -> void - abort if left != right, printing both
    // values. Codegen converts each argument to its stringified form via the
    // type-aware `to_string` lowering, so the runtime always sees two strings.
    // Both args use Type::Error to accept any type (matched at codegen).
    checker.env.define_function(FunctionSig {
        name: "assert_eq".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("left".to_string(), Type::Error),
            ("right".to_string(), Type::Error),
        ],
        ret: Type::Void,
    });

    // panic(msg: str) -> void - abort the process with the given message.
    // Return type is void but the call never actually returns; control
    // flow analysis treats it like a regular call for now.
    checker.env.define_function(FunctionSig {
        name: "panic".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("msg".to_string(), Type::Str)],
        ret: Type::Void,
    });

    // parse_int(s: str) -> i64 - parse string to integer (0 on failure)
    checker.env.define_function(FunctionSig {
        name: "parse_int".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::I64,
    });

    // parse_float(s: str) -> f64 - parse string to float (0.0 on failure)
    checker.env.define_function(FunctionSig {
        name: "parse_float".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::F64,
    });

    // Overflow-aware integer arithmetic at the operands' own integer type
    // (v1.4 decision 2: plain `+ - *` trap on overflow, these are the explicit
    // alternatives). `wrapping_*` wrap at the type's width, `saturating_*` clamp
    // to its MIN / MAX, `add/sub/mul_overflows` answer whether the plain
    // operation would trap. `checked_*` (-> Option<T>) live in `std::num`.
    // Both arguments join into one integer type T (non-integers are E0100,
    // see `check_int_arith_builtin`).
    for op in [
        "wrapping_add",
        "wrapping_sub",
        "wrapping_mul",
        "saturating_add",
        "saturating_sub",
        "saturating_mul",
        "add_overflows",
        "sub_overflows",
        "mul_overflows",
    ] {
        let tv = checker.engine.fresh_var();
        let var_ids = if let Type::Var(id) = &tv { vec![*id] } else { vec![] };
        let ret = if op.ends_with("_overflows") { Type::Bool } else { tv.clone() };
        checker.env.define_function(FunctionSig {
            name: op.to_string(),
            generic_params: vec!["T".to_string()],
            generic_var_ids: var_ids,
            generic_cap_var_ids: vec![],
            own_cap_var: checker.builtin_cap_var,
            params: vec![
                ("a".to_string(), tv.clone()),
                ("b".to_string(), tv),
            ],
            ret,
        });
    }

    // type_of(value: any) -> str - returns type name (always "i64" at runtime)
    checker.env.define_function(FunctionSig {
        name: "type_of".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("value".to_string(), Type::Error)],
        ret: Type::Str,
    });

    // char_code(c: str) -> i64 - Unicode code point of first character
    checker.env.define_function(FunctionSig {
        name: "char_code".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("c".to_string(), Type::Str)],
        ret: Type::I64,
    });

    // char_from(n: i64) -> str - single-character string from code point
    checker.env.define_function(FunctionSig {
        name: "char_from".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("n".to_string(), Type::I64)],
        ret: Type::Str,
    });

    // substr(s: str, start: i64, end: i64) -> str - substring [start..end)
    checker.env.define_function(FunctionSig {
        name: "substr".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("s".to_string(), Type::Str),
            ("start".to_string(), Type::I64),
            ("end".to_string(), Type::I64),
        ],
        ret: Type::Str,
    });

    // index_of(s: str, sub: str) -> i64 - first byte offset of `sub` in `s`, or
    // -1. Fully implemented in MIR + runtime (kryos_builtin_index_of) but was
    // never registered here, so `index_of(..)` failed with E0102 despite being
    // a working builtin.
    checker.env.define_function(FunctionSig {
        name: "index_of".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("s".to_string(), Type::Str),
            ("sub".to_string(), Type::Str),
        ],
        ret: Type::I64,
    });

    // push<T>(arr: [T], val: T) -> [T] - generic so the element type flows:
    // `let mut a = []; a = push(a, X)` infers `a: [X]`.
    let push_t = {
        let v = checker.engine.fresh_var();
        if let Type::Var(id) = v { id } else { unreachable!() }
    };
    checker.env.define_function(FunctionSig {
        name: "push".to_string(),
        generic_params: vec!["T".to_string()],
        generic_var_ids: vec![push_t],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            (
                "arr".to_string(),
                Type::Array { element: Box::new(Type::Var(push_t)), size: None },
            ),
            ("val".to_string(), Type::Var(push_t)),
        ],
        ret: Type::Array { element: Box::new(Type::Var(push_t)), size: None },
    });

    // pop<T>(arr: [T]) -> T - remove and return last element
    let pop_t = {
        let v = checker.engine.fresh_var();
        if let Type::Var(id) = v { id } else { unreachable!() }
    };
    checker.env.define_function(FunctionSig {
        name: "pop".to_string(),
        generic_params: vec!["T".to_string()],
        generic_var_ids: vec![pop_t],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![(
            "arr".to_string(),
            Type::Array { element: Box::new(Type::Var(pop_t)), size: None },
        )],
        ret: Type::Var(pop_t),
    });

    // sort(arr: any) -> any - in-place ascending sort
    checker.env.define_function(FunctionSig {
        name: "sort".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("arr".to_string(), Type::Error)],
        ret: Type::Error,
    });

    // reverse(arr: any) -> any - in-place reverse
    checker.env.define_function(FunctionSig {
        name: "reverse".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("arr".to_string(), Type::Error)],
        ret: Type::Error,
    });

    // int(x: any) -> i64 - convert to integer
    checker.env.define_function(FunctionSig {
        name: "int".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::Error)],
        ret: Type::I64,
    });

    // float(x: any) -> f64 - convert to float
    checker.env.define_function(FunctionSig {
        name: "float".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::Error)],
        ret: Type::F64,
    });

    // sqrt(x: f64) -> f64 - square root
    checker.env.define_function(FunctionSig {
        name: "sqrt".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // floor(x: f64) -> f64 - floor
    checker.env.define_function(FunctionSig {
        name: "floor".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // ceil(x: f64) -> f64 - ceiling
    checker.env.define_function(FunctionSig {
        name: "ceil".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // round(x: f64) -> f64 - round to nearest integer (ties to even)
    checker.env.define_function(FunctionSig {
        name: "round".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // abs(x: T) -> T - absolute value (polymorphic: i64 or f64)
    {
        let abs_tv = checker.engine.fresh_var();
        let abs_var_id = if let Type::Var(id) = &abs_tv {
            vec![*id]
        } else {
            vec![]
        };
        checker.env.define_function(FunctionSig {
            name: "abs".to_string(),
            generic_params: vec!["T".to_string()],
            generic_var_ids: abs_var_id,
            generic_cap_var_ids: vec![],
            own_cap_var: checker.builtin_cap_var,
            params: vec![("x".to_string(), abs_tv.clone())],
            ret: abs_tv,
        });
    }

    // min(a: T, b: T) -> T - minimum of two values (polymorphic: i64 or f64)
    {
        let min_tv = checker.engine.fresh_var();
        let min_var_id = if let Type::Var(id) = &min_tv {
            vec![*id]
        } else {
            vec![]
        };
        checker.env.define_function(FunctionSig {
            name: "min".to_string(),
            generic_params: vec!["T".to_string()],
            generic_var_ids: min_var_id,
            generic_cap_var_ids: vec![],
            own_cap_var: checker.builtin_cap_var,
            params: vec![
                ("a".to_string(), min_tv.clone()),
                ("b".to_string(), min_tv.clone()),
            ],
            ret: min_tv,
        });
    }

    // max(a: T, b: T) -> T - maximum of two values (polymorphic: i64 or f64)
    {
        let max_tv = checker.engine.fresh_var();
        let max_var_id = if let Type::Var(id) = &max_tv {
            vec![*id]
        } else {
            vec![]
        };
        checker.env.define_function(FunctionSig {
            name: "max".to_string(),
            generic_params: vec!["T".to_string()],
            generic_var_ids: max_var_id,
            generic_cap_var_ids: vec![],
            own_cap_var: checker.builtin_cap_var,
            params: vec![
                ("a".to_string(), max_tv.clone()),
                ("b".to_string(), max_tv.clone()),
            ],
            ret: max_tv,
        });
    }

    // sin(x: f64) -> f64
    checker.env.define_function(FunctionSig {
        name: "sin".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // cos(x: f64) -> f64
    checker.env.define_function(FunctionSig {
        name: "cos".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // tan(x: f64) -> f64
    checker.env.define_function(FunctionSig {
        name: "tan".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // log(x: f64) -> f64 - natural logarithm
    checker.env.define_function(FunctionSig {
        name: "log".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // log2(x: f64) -> f64
    checker.env.define_function(FunctionSig {
        name: "log2".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // log10(x: f64) -> f64
    checker.env.define_function(FunctionSig {
        name: "log10".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // pow(x: f64, y: f64) -> f64 - x to the power of y
    checker.env.define_function(FunctionSig {
        name: "pow".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::F64), ("y".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // abs_f(x: f64) -> f64 - absolute value for floats
    checker.env.define_function(FunctionSig {
        name: "abs_f".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // min_f(a: f64, b: f64) -> f64 - minimum of two floats
    checker.env.define_function(FunctionSig {
        name: "min_f".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("a".to_string(), Type::F64), ("b".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // max_f(a: f64, b: f64) -> f64 - maximum of two floats
    checker.env.define_function(FunctionSig {
        name: "max_f".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("a".to_string(), Type::F64), ("b".to_string(), Type::F64)],
        ret: Type::F64,
    });

    // keys(m: map<K, V>) -> [K] - get map keys. Declared opaque so the call
    // site types the result from the map's KEY type (like map_keys): typed
    // `[str]`, an int-keyed map's keys were used as string pointers.
    checker.env.define_function(FunctionSig {
        name: "keys".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("m".to_string(), Type::Error)],
        ret: Type::Error,
    });

    // sleep_ms(ms: i64) -> void - sleep for milliseconds
    checker.env.define_function(FunctionSig {
        name: "sleep_ms".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("ms".to_string(), Type::I64)],
        ret: Type::Void,
    });

    // ── Byte buffer builtins ──────────────────────────────────────

    // buf_new(capacity: i64) -> i64
    checker.env.define_function(FunctionSig {
        name: "buf_new".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("capacity".to_string(), Type::I64)],
        ret: Type::I64,
    });

    // buf_write_byte(handle: i64, byte: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "buf_write_byte".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("byte".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // buf_write_i16_le(handle: i64, val: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "buf_write_i16_le".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("val".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // buf_write_i32_le(handle: i64, val: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "buf_write_i32_le".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("val".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // buf_write_i64_le(handle: i64, val: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "buf_write_i64_le".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("val".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // buf_write_bytes(dst: i64, src: i64, len: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "buf_write_bytes".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("dst".to_string(), Type::I64),
            ("src".to_string(), Type::I64),
            ("len".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // buf_write_str(handle: i64, s: str) -> void
    checker.env.define_function(FunctionSig {
        name: "buf_write_str".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("s".to_string(), Type::Str),
        ],
        ret: Type::Void,
    });

    // buf_write_zeros(handle: i64, count: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "buf_write_zeros".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("count".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // buf_len(handle: i64) -> i64
    checker.env.define_function(FunctionSig {
        name: "buf_len".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("handle".to_string(), Type::I64)],
        ret: Type::I64,
    });

    // buf_str(handle: i64) -> str - materialize a growable KryosBuf's contents.
    checker.env.define_function(FunctionSig {
        name: "buf_str".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("handle".to_string(), Type::I64)],
        ret: Type::Str,
    });

    // buf_get_byte(handle: i64, offset: i64) -> i64
    checker.env.define_function(FunctionSig {
        name: "buf_get_byte".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("offset".to_string(), Type::I64),
        ],
        ret: Type::I64,
    });

    // buf_set_byte(handle: i64, offset: i64, byte: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "buf_set_byte".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("offset".to_string(), Type::I64),
            ("byte".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // buf_patch_i32_le(handle: i64, offset: i64, val: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "buf_patch_i32_le".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("offset".to_string(), Type::I64),
            ("val".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // buf_patch_i64_le(handle: i64, offset: i64, val: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "buf_patch_i64_le".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("offset".to_string(), Type::I64),
            ("val".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // buf_write_to_file(handle: i64, path: str) -> i64
    checker.env.define_function(FunctionSig {
        name: "buf_write_to_file".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("path".to_string(), Type::Str),
        ],
        ret: Type::I64,
    });

    // buf_free(handle: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "buf_free".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("handle".to_string(), Type::I64)],
        ret: Type::Void,
    });

    // args() -> [str] - command-line arguments
    checker.env.define_function(FunctionSig {
        name: "args".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::Array {
            element: Box::new(Type::Str),
            size: None,
        },
    });

    // ── Self-host intrinsics ─────────────────────────────────────
    //
    // The self-hosted runtime (`compiler/self-host/runtime.kry`) wraps a
    // handful of low-level intrinsics. For stage-0 builds (Rust compiler →
    // stage-1) the Rust runtime provides these as C-callable symbols. For
    // stage-1+ self-compiled builds, the codegen emits inline syscall /
    // mov / load / store instructions. Either way the type checker has
    // to know about them so `runtime.kry` passes `check`.

    // Linux x86_64 syscalls. The codegen recognises these names and emits
    // the `syscall` instruction with the appropriate argument registers.
    for (name, arity) in [
        ("syscall1", 1usize),
        ("syscall2", 2),
        ("syscall3", 3),
        ("syscall6", 6),
    ] {
        let mut params = vec![("nr".to_string(), Type::I64)];
        for i in 1..=arity {
            params.push((format!("a{i}"), Type::I64));
        }
        checker.env.define_function(FunctionSig {
            name: name.to_string(),
            generic_params: vec![],
            generic_var_ids: vec![],
            generic_cap_var_ids: vec![],
            own_cap_var: checker.builtin_cap_var,
            params,
            ret: Type::I64,
        });
    }

    // Raw memory ops. Codegen emits inline load/store instructions.
    checker.env.define_function(FunctionSig {
        name: "mem_read_byte".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("ptr".to_string(), Type::I64)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "mem_write_byte".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("ptr".to_string(), Type::I64),
            ("val".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });
    checker.env.define_function(FunctionSig {
        name: "mem_read_i64".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("ptr".to_string(), Type::I64)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "mem_write_i64".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("ptr".to_string(), Type::I64),
            ("val".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });
    checker.env.define_function(FunctionSig {
        name: "mem_copy".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("src".to_string(), Type::I64),
            ("dst".to_string(), Type::I64),
            ("len".to_string(), Type::I64),
        ],
        ret: Type::Void,
    });

    // String view intrinsics. A Kryos `str` is an opaque handle; these
    // expose its byte length and data pointer for low-level work. The
    // self-hosted runtime sometimes carries the handle around as raw
    // `i64`, so the intrinsic accepts either a `str` or an `i64` handle.
    checker.env.define_function(FunctionSig {
        name: "str_byte_len".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Error)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "str_data_ptr".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Error)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "str_from_bytes".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("ptr".to_string(), Type::I64),
            ("len".to_string(), Type::I64),
        ],
        ret: Type::Str,
    });

    // Numeric/process intrinsics.
    checker.env.define_function(FunctionSig {
        name: "__int_to_float".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("x".to_string(), Type::I64)],
        ret: Type::F64,
    });
    checker.env.define_function(FunctionSig {
        name: "__get_process_args".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::Array {
            element: Box::new(Type::Str),
            size: None,
        },
    });

    // `__builtin_*` thin wrappers - the runtime's user-facing `len`,
    // `push`, `pop`, `range`, `map_*` functions delegate to these.
    // They mirror the existing high-level builtins but live under a
    // namespaced name so codegen can dispatch them differently from a
    // user-defined `len`/`push`.
    checker.env.define_function(FunctionSig {
        name: "__builtin_len".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("collection".to_string(), Type::Error)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "__builtin_push".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("arr".to_string(), Type::Error),
            ("val".to_string(), Type::Error),
        ],
        ret: Type::Error,
    });
    checker.env.define_function(FunctionSig {
        name: "__builtin_pop".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("arr".to_string(), Type::Error)],
        ret: Type::Error,
    });
    checker.env.define_function(FunctionSig {
        name: "__builtin_range".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("start".to_string(), Type::I64),
            ("end".to_string(), Type::I64),
        ],
        ret: Type::Array {
            element: Box::new(Type::I64),
            size: None,
        },
    });
    for name in [
        "__builtin_map_has",
        "__builtin_map_has_str",
        "__builtin_map_delete",
        "__builtin_map_delete_str",
    ] {
        checker.env.define_function(FunctionSig {
            name: name.to_string(),
            generic_params: vec![],
            generic_var_ids: vec![],
            generic_cap_var_ids: vec![],
            own_cap_var: checker.builtin_cap_var,
            params: vec![
                ("m".to_string(), Type::Error),
                ("key".to_string(), Type::Error),
            ],
            ret: Type::I64,
        });
    }
    for name in ["__builtin_map_keys", "__builtin_map_keys_str"] {
        checker.env.define_function(FunctionSig {
            name: name.to_string(),
            generic_params: vec![],
            generic_var_ids: vec![],
            generic_cap_var_ids: vec![],
            own_cap_var: checker.builtin_cap_var,
            params: vec![("m".to_string(), Type::Error)],
            ret: Type::Error,
        });
    }

    // ── String utility builtins ────────────────────────────────────

    // contains(haystack, needle) -> bool
    checker.env.define_function(FunctionSig {
        name: "contains".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        // BOTH params are lenient (Type::Error): contains works on a str
        // (substring search, needle: str), a str-keyed map (key membership,
        // needle: str), AND an int-keyed map (key membership, needle: i64).
        // The needle was previously hard-typed to str, which rejected the
        // documented `contains(m, k)` on map<i64, _> with E0100. MIR lowering
        // dispatches to kryos_map_has[_str] vs kryos_builtin_contains by the
        // first arg's type (and the map's KEY type), so leniency here is safe.
        params: vec![
            ("haystack".to_string(), Type::Error),
            ("needle".to_string(), Type::Error),
        ],
        ret: Type::Bool,
    });

    // starts_with(s: str, prefix: str) -> bool
    checker.env.define_function(FunctionSig {
        name: "starts_with".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("s".to_string(), Type::Str),
            ("prefix".to_string(), Type::Str),
        ],
        ret: Type::Bool,
    });

    // ends_with(s: str, suffix: str) -> bool
    checker.env.define_function(FunctionSig {
        name: "ends_with".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("s".to_string(), Type::Str),
            ("suffix".to_string(), Type::Str),
        ],
        ret: Type::Bool,
    });

    // trim(s: str) -> str
    checker.env.define_function(FunctionSig {
        name: "trim".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::Str,
    });

    // to_upper(s: str) -> str
    checker.env.define_function(FunctionSig {
        name: "to_upper".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::Str,
    });

    // to_lower(s: str) -> str
    checker.env.define_function(FunctionSig {
        name: "to_lower".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::Str,
    });

    // replace(s: str, from: str, to: str) -> str
    checker.env.define_function(FunctionSig {
        name: "replace".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("s".to_string(), Type::Str),
            ("from".to_string(), Type::Str),
            ("to".to_string(), Type::Str),
        ],
        ret: Type::Str,
    });

    // split(s: str, delimiter: str) -> [str]
    checker.env.define_function(FunctionSig {
        name: "split".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("s".to_string(), Type::Str),
            ("delimiter".to_string(), Type::Str),
        ],
        ret: Type::Array {
            element: Box::new(Type::Str),
            size: None,
        },
    });

    // join(arr: [str], separator: str) -> str
    checker.env.define_function(FunctionSig {
        name: "join".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            (
                "arr".to_string(),
                Type::Array {
                    element: Box::new(Type::Str),
                    size: None,
                },
            ),
            ("separator".to_string(), Type::Str),
        ],
        ret: Type::Str,
    });

    // tcp_connect(host: str, port: i64) -> i64
    checker.env.define_function(FunctionSig {
        name: "tcp_connect".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("host".to_string(), Type::Str),
            ("port".to_string(), Type::I64),
        ],
        ret: Type::I64,
    });

    // tcp_listen(host: str, port: i64) -> i64
    checker.env.define_function(FunctionSig {
        name: "tcp_listen".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("host".to_string(), Type::Str),
            ("port".to_string(), Type::I64),
        ],
        ret: Type::I64,
    });

    // tcp_accept(fd: i64) -> i64
    checker.env.define_function(FunctionSig {
        name: "tcp_accept".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("fd".to_string(), Type::I64)],
        ret: Type::I64,
    });

    // tcp_send(fd: i64, data: str) -> i64
    checker.env.define_function(FunctionSig {
        name: "tcp_send".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("fd".to_string(), Type::I64),
            ("data".to_string(), Type::Str),
        ],
        ret: Type::I64,
    });

    // tcp_recv(fd: i64, max_bytes: i64) -> str
    checker.env.define_function(FunctionSig {
        name: "tcp_recv".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("fd".to_string(), Type::I64),
            ("max_bytes".to_string(), Type::I64),
        ],
        ret: Type::Str,
    });

    // tcp_close(fd: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "tcp_close".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("fd".to_string(), Type::I64)],
        ret: Type::Void,
    });

    // -----------------------------------------------------------------------
    // Async / non-blocking primitives (Gap 3 minimum viable async)
    // -----------------------------------------------------------------------
    checker.env.define_function(FunctionSig {
        name: "tcp_set_nonblocking".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("fd".to_string(), Type::I64), ("nonblocking".to_string(), Type::Bool)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "tcp_try_accept".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("listener_fd".to_string(), Type::I64)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "tcp_try_recv".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("fd".to_string(), Type::I64), ("max_bytes".to_string(), Type::I64)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "sleep_ms".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("ms".to_string(), Type::I64)],
        ret: Type::Void,
    });

    // -----------------------------------------------------------------------
    // TLS server builtins (Gap A)
    // -----------------------------------------------------------------------
    // tls_server_config(cert_path: str, key_path: str) -> i64
    checker.env.define_function(FunctionSig {
        name: "tls_server_config".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("cert_path".to_string(), Type::Str),
            ("key_path".to_string(), Type::Str),
        ],
        ret: Type::I64,
    });

    // tls_accept(client_tcp_fd: i64, config_handle: i64) -> i64
    checker.env.define_function(FunctionSig {
        name: "tls_accept".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("client_tcp_fd".to_string(), Type::I64),
            ("config_handle".to_string(), Type::I64),
        ],
        ret: Type::I64,
    });

    // tls_send(fd: i64, data: str) -> i64
    checker.env.define_function(FunctionSig {
        name: "tls_send".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("fd".to_string(), Type::I64),
            ("data".to_string(), Type::Str),
        ],
        ret: Type::I64,
    });

    // tls_recv(fd: i64, max_bytes: i64) -> str
    checker.env.define_function(FunctionSig {
        name: "tls_recv".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("fd".to_string(), Type::I64),
            ("max_bytes".to_string(), Type::I64),
        ],
        ret: Type::Str,
    });

    // tls_close(fd: i64) -> void
    checker.env.define_function(FunctionSig {
        name: "tls_close".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("fd".to_string(), Type::I64)],
        ret: Type::Void,
    });

    // -----------------------------------------------------------------------
    // PostgreSQL builtins (Gap B)
    // -----------------------------------------------------------------------
    // pg_connect(conn_str: str) -> i64
    checker.env.define_function(FunctionSig {
        name: "pg_connect".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("conn_str".to_string(), Type::Str)],
        ret: Type::I64,
    });

    // pg_exec(handle: i64, sql: str) -> i64
    checker.env.define_function(FunctionSig {
        name: "pg_exec".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("sql".to_string(), Type::Str),
        ],
        ret: Type::I64,
    });

    // pg_query(handle: i64, sql: str) -> str
    checker.env.define_function(FunctionSig {
        name: "pg_query".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("handle".to_string(), Type::I64),
            ("sql".to_string(), Type::Str),
        ],
        ret: Type::Str,
    });

    // pg_close(handle: i64) -> i64
    checker.env.define_function(FunctionSig {
        name: "pg_close".to_string(),
        generic_params: vec![],
        generic_var_ids: vec![],
        generic_cap_var_ids: vec![],
        own_cap_var: checker.builtin_cap_var,
        params: vec![("handle".to_string(), Type::I64)],
        ret: Type::I64,
    });

    // -----------------------------------------------------------------------
    // Unix domain sockets (v2.0)
    // -----------------------------------------------------------------------
    checker.env.define_function(FunctionSig {
        name: "uds_connect".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("path".to_string(), Type::Str)], ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "uds_bind".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("path".to_string(), Type::Str)], ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "uds_accept".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("fd".to_string(), Type::I64)], ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "uds_send".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("fd".to_string(), Type::I64), ("data".to_string(), Type::Str)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "uds_recv".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("fd".to_string(), Type::I64), ("max_bytes".to_string(), Type::I64)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "uds_close".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("fd".to_string(), Type::I64)], ret: Type::I64,
    });

    // -----------------------------------------------------------------------
    // WebSocket (RFC 6455) helpers (v2.0)
    // -----------------------------------------------------------------------
    checker.env.define_function(FunctionSig {
        name: "ws_accept_key".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("key".to_string(), Type::Str)], ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "ws_encode_text".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("payload".to_string(), Type::Str)], ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "ws_encode_binary".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("payload".to_string(), Type::Str)], ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "ws_encode_close".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("code".to_string(), Type::I64)], ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "ws_encode_ping".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("payload".to_string(), Type::Str)], ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "ws_encode_pong".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("payload".to_string(), Type::Str)], ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "ws_unmask".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("buf".to_string(), Type::Str),
            ("payload_off".to_string(), Type::I64),
            ("payload_len".to_string(), Type::I64),
            ("mask_off".to_string(), Type::I64),
        ],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "ws_read_frame".to_string(), generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("fd".to_string(), Type::I64)], ret: Type::Str,
    });

    // -----------------------------------------------------------------------
    // JSON builtins
    // -----------------------------------------------------------------------
    checker.env.define_function(FunctionSig {
        name: "json_parse".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "json_stringify".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("node".to_string(), Type::I64)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "json_object".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("keys".to_string(), Type::Array { element: Box::new(Type::Str), size: None }),
            ("vals".to_string(), Type::Array { element: Box::new(Type::I64), size: None }),
        ],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "json_array".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("items".to_string(), Type::Array { element: Box::new(Type::I64), size: None })],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "json_string".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "json_number".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("v".to_string(), Type::F64)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "json_bool".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("v".to_string(), Type::Bool)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "json_null".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "json_get".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("obj".to_string(), Type::I64), ("key".to_string(), Type::Str)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "json_get_index".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("arr".to_string(), Type::I64), ("idx".to_string(), Type::I64)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "json_to_str".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("node".to_string(), Type::I64)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "json_to_int".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("node".to_string(), Type::I64)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "json_to_float".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("node".to_string(), Type::I64)],
        ret: Type::F64,
    });
    checker.env.define_function(FunctionSig {
        name: "json_is_null".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("node".to_string(), Type::I64)],
        ret: Type::Bool,
    });
    checker.env.define_function(FunctionSig {
        name: "json_length".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("node".to_string(), Type::I64)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "json_type".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("node".to_string(), Type::I64)],
        ret: Type::Str,
    });

    // -----------------------------------------------------------------------
    // Crypto / hashing
    // -----------------------------------------------------------------------
    checker.env.define_function(FunctionSig {
        name: "sha256".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "sha512".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "hmac_sha256".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("key".to_string(), Type::Str), ("data".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "ed25519_generate".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "ed25519_public".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("pkcs8_hex".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "ed25519_sign".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("pkcs8_hex".to_string(), Type::Str), ("msg".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "ed25519_verify".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("pub_hex".to_string(), Type::Str),
            ("msg".to_string(), Type::Str),
            ("sig_hex".to_string(), Type::Str),
        ],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "hex_to_base64url".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("hex".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "base64url_to_hex".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("b64url".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "pbkdf2_sha256".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("password".to_string(), Type::Str),
            ("salt_hex".to_string(), Type::Str),
            ("iters".to_string(), Type::I64),
        ],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "random_bytes".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("n".to_string(), Type::I64)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "sha1_hex".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "sha1_base64".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "base64_encode".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "base64_decode".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "chr".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("n".to_string(), Type::I64)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "byte_at".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("s".to_string(), Type::Str), ("idx".to_string(), Type::I64)],
        ret: Type::I64,
    });

    // -----------------------------------------------------------------------
    // Regex
    // -----------------------------------------------------------------------
    checker.env.define_function(FunctionSig {
        name: "regex_new".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("pattern".to_string(), Type::Str)],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "regex_match".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("re".to_string(), Type::I64), ("text".to_string(), Type::Str)],
        ret: Type::Bool,
    });
    checker.env.define_function(FunctionSig {
        name: "regex_find".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("re".to_string(), Type::I64), ("text".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "regex_find_pos".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("re".to_string(), Type::I64),
            ("text".to_string(), Type::Str),
            ("from".to_string(), Type::I64),
        ],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "regex_find_end".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("re".to_string(), Type::I64),
            ("text".to_string(), Type::Str),
            ("from".to_string(), Type::I64),
        ],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "regex_replace_all".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("re".to_string(), Type::I64),
            ("text".to_string(), Type::Str),
            ("replacement".to_string(), Type::Str),
        ],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "regex_drop".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("re".to_string(), Type::I64)],
        ret: Type::Void,
    });

    // -----------------------------------------------------------------------
    // HTTP / HTTPS
    // -----------------------------------------------------------------------
    checker.env.define_function(FunctionSig {
        name: "http_request".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("method".to_string(), Type::Str),
            ("url".to_string(), Type::Str),
            ("headers".to_string(), Type::Str),
            ("body".to_string(), Type::Str),
            ("timeout_ms".to_string(), Type::I64),
        ],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "https_get".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("url".to_string(), Type::Str)],
        ret: Type::Str,
    });

    // -----------------------------------------------------------------------
    // HTTP/2 client (Gap C) - reqwest-backed, ALPN h2 with HTTP/1.1 fallback
    // -----------------------------------------------------------------------
    checker.env.define_function(FunctionSig {
        name: "http2_get".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("url".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "http2_post".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("url".to_string(), Type::Str),
            ("body".to_string(), Type::Str),
        ],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "http2_request".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("method".to_string(), Type::Str),
            ("url".to_string(), Type::Str),
            ("headers".to_string(), Type::Str),
            ("body".to_string(), Type::Str),
        ],
        ret: Type::Str,
    });

    // -----------------------------------------------------------------------
    // WASM v0.4 web builtins (DOM / canvas / fetch / alert)
    // These compile to host imports under --backend wasm and to runtime
    // no-ops / native equivalents under cranelift/llvm (best-effort).
    // -----------------------------------------------------------------------
    checker.env.define_function(FunctionSig {
        name: "dom_set_text".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("id".to_string(), Type::Str), ("text".to_string(), Type::Str)],
        ret: Type::Void,
    });
    checker.env.define_function(FunctionSig {
        name: "dom_get_value".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("id".to_string(), Type::Str)],
        ret: Type::Str,
    });
    checker.env.define_function(FunctionSig {
        name: "alert".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("msg".to_string(), Type::Str)],
        ret: Type::Void,
    });
    checker.env.define_function(FunctionSig {
        name: "canvas_fill_rect".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![
            ("canvas_id".to_string(), Type::Str),
            ("x".to_string(), Type::I64),
            ("y".to_string(), Type::I64),
            ("w".to_string(), Type::I64),
            ("h".to_string(), Type::I64),
            ("color".to_string(), Type::Str),
        ],
        ret: Type::Void,
    });
    checker.env.define_function(FunctionSig {
        name: "canvas_clear".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("canvas_id".to_string(), Type::Str)],
        ret: Type::Void,
    });
    checker.env.define_function(FunctionSig {
        name: "fetch_text".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("url".to_string(), Type::Str)],
        ret: Type::Str,
    });

    // -----------------------------------------------------------------------
    // Time / Mutex
    // -----------------------------------------------------------------------
    checker.env.define_function(FunctionSig {
        name: "time_now_secs".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "time_now_millis".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::I64,
    });
    // `time_millis` is the documented short alias for `time_now_millis`.
    checker.env.define_function(FunctionSig {
        name: "time_millis".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "mutex_new".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![],
        ret: Type::I64,
    });
    checker.env.define_function(FunctionSig {
        name: "mutex_lock".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("m".to_string(), Type::I64)],
        ret: Type::Void,
    });
    checker.env.define_function(FunctionSig {
        name: "mutex_unlock".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("m".to_string(), Type::I64)],
        ret: Type::Void,
    });
    checker.env.define_function(FunctionSig {
        name: "mutex_drop".to_string(),
        generic_params: vec![], generic_var_ids: vec![], generic_cap_var_ids: vec![], own_cap_var: checker.builtin_cap_var,
        params: vec![("m".to_string(), Type::I64)],
        ret: Type::Void,
    });

    BUILTIN_FN_NAMES.with(|b| {
        if b.borrow().is_empty() {
            let mut names = checker.env.function_names();
            names.sort();
            BUILTIN_I64_PARAMS.with(|p| {
                let mut p = p.borrow_mut();
                for n in &names {
                    if let Some(sig) = checker.env.lookup_function(n) {
                        let pos: Vec<usize> = sig
                            .params
                            .iter()
                            .enumerate()
                            .filter(|(_, (_, t))| matches!(t, Type::I64))
                            .map(|(i, _)| i)
                            .collect();
                        if !pos.is_empty() {
                            p.insert(n.clone(), pos);
                        }
                    }
                }
            });
            *b.borrow_mut() = names;
        }
    });

    checker.check_module(module);
    checker.report_unbound_generic_calls();
    checker.judge_deferred_global_any();
    checker.report_any_flows();
    checker.judge_pending_casts();
    checker.report_any_operands();

    // `KRYOS_DUMP_FN_EFFECTS=1` debug dump (Stage 1 -- capability-typed fn
    // values, docs/capability-effects-spec.md): print every logged
    // declared-function/lambda/actor-handler's FINAL inferred capability
    // row, fully resolved now that the whole module has finished checking
    // (every forward reference has had a chance to bind). Printed to
    // stderr so it never pollutes stdout for tools parsing normal
    // diagnostics/output.
    if checker.dump_fn_effects {
        eprint!("{}", checker.dump_fn_effects_report());
    }

    // Resolve recorded empty-array let bindings through the (now fully unified)
    // engine and convert to TypeExpr for the MIR. Only keep those whose element
    // resolved to a concrete (non-var) type.
    let let_types: std::collections::HashMap<Span, TypeExpr> = checker
        .resolved_let_types
        .iter()
        .filter_map(|(span, ty)| {
            let resolved = checker.engine.resolve(ty);
            concrete_type_to_type_expr(&resolved).map(|te| (*span, te))
        })
        .collect();
    let mut let_types = let_types;
    let open_roots: std::collections::HashSet<u32> = checker
        .bridge_open_vars
        .clone()
        .iter()
        .filter_map(|v| match checker.engine.resolve(&Type::Var(*v)) {
            Type::Var(root) => Some(root),
            _ => None,
        })
        .collect();
    for (span, (ty, in_generic)) in checker.resolved_result_lets.iter() {
        if let_types.contains_key(span) {
            continue;
        }
        let mut resolved = checker.engine.resolve(ty);
        if !*in_generic {
            resolved = default_open_vars(&resolved, &open_roots);
        }
        if !exports_checker_type(&resolved, &checker.actor_names) {
            continue;
        }
        if let Some(te) = concrete_type_to_type_expr(&resolved) {
            let_types.insert(*span, te);
        }
    }
    // Two lets at one span that resolve to different types: export neither. (Every module has its own
    // file id, so two modules no longer share a span; this guards a span recorded twice in one module.)
    for (span, prev) in checker.let_type_collisions.iter() {
        let a = format!("{:?}", checker.engine.resolve(prev));
        if let Some(cur) = checker.resolved_let_types.get(span) {
            if format!("{:?}", checker.engine.resolve(cur)) != a {
                let_types.remove(span);
            }
        }
    }
    for (span, ty) in checker.resolved_let_types.iter() {
        if let Some((cur, _)) = checker.resolved_result_lets.get(span) {
            if format!("{:?}", checker.engine.resolve(cur)) != format!("{:?}", checker.engine.resolve(ty)) {
                let_types.remove(span);
            }
        }
    }
    for (span, prev) in checker.let_collisions.iter() {
        let a = format!("{:?}", checker.engine.resolve(prev));
        if let Some((cur, _)) = checker.resolved_result_lets.get(span) {
            if format!("{:?}", checker.engine.resolve(cur)) != a {
                let_types.remove(span);
            }
        }
    }
    // A call whose checked type is u64 (a generic return bound to u64, `b.get() / 2`), and a call
    // that is the receiver of another method call (`nb.get().get()`): the MIR types a call from
    // its own inference, which does not instantiate a generic return. A span with two different
    // types (two modules) is exported as neither.
    for (calls, file, u64_only) in [
        (&checker.u64_call_spans, TypeChecker::EXPR_TYPE_FILE, true),
        (&checker.recv_call_spans, TypeChecker::RECV_TYPE_FILE, false),
    ] {
        let mut seen: std::collections::HashMap<Span, (String, Type)> = std::collections::HashMap::new();
        let mut amb: std::collections::HashSet<Span> = std::collections::HashSet::new();
        for (span, ty) in calls.iter() {
            let r = checker.engine.resolve(ty);
            let k = format!("{r:?}");
            match seen.get(span) {
                Some((k0, _)) if *k0 != k => {
                    amb.insert(*span);
                }
                Some(_) => {}
                None => {
                    seen.insert(*span, (k, r));
                }
            }
        }
        for (span, (_, r)) in seen {
            if amb.contains(&span) {
                continue;
            }
            let key = TypeChecker::export_key(file, span);
            if u64_only {
                if matches!(r, Type::U64) {
                    let_types.entry(key).or_insert(TypeExpr::Simple { name: "u64".to_string(), span });
                }
            } else if exports_checker_type(&r, &checker.actor_names) {
                if let Some(te) = concrete_type_to_type_expr(&r) {
                    let_types.entry(key).or_insert(te);
                }
            }
        }
    }
    for (sp, t) in checker.named_param_vars.iter() {
        let r = checker.engine.resolve(t);
        if is_flowable_param_type(&r) {
            if let Some(te) = concrete_type_to_type_expr(&r) {
                let_types.insert(TypeChecker::export_key(TypeChecker::PARAM_TYPE_FILE, *sp), te);
            }
        }
    }
    for sp in checker.ctx_join_keys.iter() {
        let key = TypeChecker::export_key(TypeChecker::JOIN_CTX_FILE, *sp);
        let_types.insert(key, TypeExpr::Simple { name: "i64".to_string(), span: *sp });
    }
    // Two records at one span that resolve to different types are ambiguous: export neither.
    {
        let mut seen: std::collections::HashMap<Span, (String, Option<TypeExpr>)> =
            std::collections::HashMap::new();
        let mut ambiguous: std::collections::HashSet<Span> = std::collections::HashSet::new();
        for (span, ty, in_generic) in checker.exported_expr_types.iter() {
            let mut resolved = checker.engine.resolve(ty);
            if !*in_generic {
                resolved = default_open_vars(&resolved, &open_roots);
            }
            let key = format!("{resolved:?}");
            let te = if type_mentions_result(&resolved)
                || checker.forced_export_spans.contains(span)
                || type_has_u64_payload(&resolved)
            {
                concrete_type_to_type_expr(&resolved)
            } else {
                None
            };
            match seen.get(span) {
                Some((k, _)) if *k != key => {
                    ambiguous.insert(*span);
                }
                Some(_) => {}
                None => {
                    seen.insert(*span, (key, te));
                }
            }
        }
        for (span, (_, te)) in seen {
            if let (Some(te), false) = (te, ambiguous.contains(&span)) {
                let key = TypeChecker::export_key(TypeChecker::EXPR_TYPE_FILE, span);
                let_types.entry(key).or_insert(te);
            }
        }
    }
    (
        std::mem::take(&mut checker.diagnostics),
        std::mem::take(&mut checker.resolved_lambda_params),
        let_types,
        std::mem::take(&mut checker.builtin_sugar),
    )
}

/// LEDGER item 40c: does `ty` mention the type variable `id` anywhere in its
/// structure? Used to check, purely from a `FunctionSig`'s DECLARED (never
/// per-call-site-instantiated) param/return types, whether one of the
/// function's own generic params appears in its parameter list at all --
/// the only way a generic argument can ever bind that param through
/// ordinary unification. A generic var that appears ONLY in the return type
/// can never be inferred from any argument, at any call site, ever (see
/// `to_array<T>(r: Result) -> [T]`, where `Result`'s hand-rolled `any`
/// payload has no `T` inside it for the return's `T` to unify against).
fn type_mentions_var(ty: &Type, id: u32) -> bool {
    match ty {
        Type::Var(v) => *v == id,
        Type::Array { element, .. } | Type::Set { element } | Type::Option { inner: element } => {
            type_mentions_var(element, id)
        }
        Type::Tuple { elements } => elements.iter().any(|e| type_mentions_var(e, id)),
        Type::Map { key, value } => type_mentions_var(key, id) || type_mentions_var(value, id),
        Type::Result { ok, err } => type_mentions_var(ok, id) || type_mentions_var(err, id),
        Type::Struct { generics, .. } | Type::Enum { generics, .. } => {
            generics.iter().any(|g| type_mentions_var(g, id))
        }
        Type::Function { params, ret, .. } => {
            params.iter().any(|p| type_mentions_var(p, id)) || type_mentions_var(ret, id)
        }
        Type::Reference { inner, .. }
        | Type::Shared { inner }
        | Type::Weak { inner }
        | Type::Pointer { inner, .. } => type_mentions_var(inner, id),
        _ => false,
    }
}

// ── Missing return analysis ─────────────────────────────────────────

/// A pattern is "binding" if it introduces any variable binding - an identifier
/// pattern, or a compound pattern (tuple/struct/enum/or) containing one. Used to
/// enforce that or-pattern alternatives are non-binding (CLAUDE.md gotcha #14):
/// binding alternatives silently produced type confusion or uninitialized reads.
/// Collect every referenced name (identifiers, call callees, method names)
/// in an expression into `out`. Used to build the interprocedural const
/// dependency graph so a cycle routed THROUGH a function call
/// (`let A = helper()` where `helper` reads `A`) is visible to cycle
/// detection, not just direct in-initializer references. Over-collection is
/// harmless (a name that is neither a const nor a fn is ignored downstream).
fn collect_names_expr(expr: &Expr, out: &mut std::collections::HashSet<String>) {
    use kryos_ast::Expr as E;
    match expr {
        E::Identifier { name, .. } => {
            out.insert(name.clone());
        }
        E::FieldAccess { object, .. } => collect_names_expr(object, out),
        E::IndexAccess { object, index, .. } => {
            collect_names_expr(object, out);
            collect_names_expr(index, out);
        }
        E::BinaryOp { left, right, .. } => {
            collect_names_expr(left, out);
            collect_names_expr(right, out);
        }
        E::UnaryOp { operand, .. } => collect_names_expr(operand, out),
        E::FnCall { callee, args, .. } => {
            collect_names_expr(callee, out);
            for a in args {
                collect_names_expr(a, out);
            }
        }
        E::MethodCall {
            object,
            method,
            args,
            ..
        } => {
            collect_names_expr(object, out);
            out.insert(method.clone());
            for a in args {
                collect_names_expr(a, out);
            }
        }
        E::StaticMethodCall {
            type_name,
            method,
            args,
            ..
        } => {
            out.insert(type_name.clone());
            out.insert(method.clone());
            for a in args {
                collect_names_expr(a, out);
            }
        }
        E::ArrayLiteral { elements, .. } | E::TupleLiteral { elements, .. } => {
            for e in elements {
                collect_names_expr(e, out);
            }
        }
        E::MapLiteral { entries, .. } => {
            for (k, v) in entries {
                collect_names_expr(k, out);
                collect_names_expr(v, out);
            }
        }
        E::StructLiteral { fields, .. } => {
            for (_, e) in fields {
                collect_names_expr(e, out);
            }
        }
        E::InterpolatedString { parts, .. } => {
            for p in parts {
                if let kryos_ast::StringPart::Expr(e) = p {
                    collect_names_expr(e, out);
                }
            }
        }
        E::Lambda { body, .. } => collect_names_expr(body, out),
        E::IfExpr {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            collect_names_expr(condition, out);
            collect_names_block(then_branch, out);
            if let Some(eb) = else_branch {
                collect_names_block(eb, out);
            }
        }
        E::MatchExpr { subject, arms, .. } => {
            collect_names_expr(subject, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_names_expr(g, out);
                }
                collect_names_expr(&arm.body, out);
            }
        }
        E::RangeExpr { start, end, .. } => {
            if let Some(s) = start {
                collect_names_expr(s, out);
            }
            if let Some(e) = end {
                collect_names_expr(e, out);
            }
        }
        E::PipeExpr { left, right, .. } => {
            collect_names_expr(left, out);
            collect_names_expr(right, out);
        }
        E::Borrow { inner, .. }
        | E::Deref { inner, .. }
        | E::SharedExpr { inner, .. }
        | E::MoveExpr { inner, .. }
        | E::WeakExpr { inner, .. } => collect_names_expr(inner, out),
        E::Cast { expr, .. } => collect_names_expr(expr, out),
        E::Await { value, .. } => collect_names_expr(value, out),
        E::Block { block, .. } => collect_names_block(block, out),
        E::ComptimeBlock { body, .. }
        | E::QuantumBlock { body, .. }
        | E::UnsafeBlock { body, .. } => collect_names_block(body, out),
        _ => {}
    }
}

fn collect_names_stmt(stmt: &kryos_ast::Stmt, out: &mut std::collections::HashSet<String>) {
    use kryos_ast::Stmt as S;
    match stmt {
        S::Let { value, .. } => {
            if let Some(v) = value {
                collect_names_expr(v, out);
            }
        }
        S::Assign { target, value, .. } => {
            collect_names_expr(target, out);
            collect_names_expr(value, out);
        }
        S::Return { value, .. } => {
            if let Some(v) = value {
                collect_names_expr(v, out);
            }
        }
        S::If {
            condition,
            then_block,
            elif_clauses,
            else_block,
            ..
        } => {
            collect_names_expr(condition, out);
            collect_names_block(then_block, out);
            for (c, b) in elif_clauses {
                collect_names_expr(c, out);
                collect_names_block(b, out);
            }
            if let Some(eb) = else_block {
                collect_names_block(eb, out);
            }
        }
        S::For { iterable, body, .. } => {
            collect_names_expr(iterable, out);
            collect_names_block(body, out);
        }
        S::While {
            condition, body, ..
        } => {
            collect_names_expr(condition, out);
            collect_names_block(body, out);
        }
        S::Expr { expr, .. } | S::Spawn { expr, .. } | S::Throw { expr, .. } => {
            collect_names_expr(expr, out)
        }
        S::TryCatch {
            try_block,
            catch_block,
            ..
        } => {
            collect_names_block(try_block, out);
            collect_names_block(catch_block, out);
        }
        _ => {}
    }
}

fn collect_names_block(block: &Block, out: &mut std::collections::HashSet<String>) {
    for s in &block.stmts {
        collect_names_stmt(s, out);
    }
}

fn pattern_is_binding(p: &kryos_ast::Pattern) -> bool {
    use kryos_ast::Pattern;
    match p {
        Pattern::Ident { .. } => true,
        Pattern::Wildcard { .. } | Pattern::Literal { .. } => false,
        Pattern::Tuple { elements, .. } => elements.iter().any(pattern_is_binding),
        Pattern::Struct { fields, .. } => fields.iter().any(|(_, sp)| pattern_is_binding(sp)),
        Pattern::Enum { fields, .. } => fields.iter().any(pattern_is_binding),
        Pattern::Or { patterns, .. } => patterns.iter().any(pattern_is_binding),
    }
}

/// Returns `true` if the block is guaranteed to return a value on all
/// control flow paths. This is a conservative check - it may produce
/// false negatives (miss some paths) but never false positives.
fn block_returns(block: &Block) -> bool {
    if let Some(last) = block.stmts.last() {
        stmt_returns(last)
    } else {
        false
    }
}

/// Returns true if a match-arm body expression is guaranteed to
/// diverge (return/throw on every path) and therefore should not
/// contribute its type to the match expression's unified type.
///
/// NOTE: this is intentionally NOT implemented via `block_returns` /
/// `stmt_returns` above. Those answer "does every path produce a
/// value" -- which is also true for a plain value-producing tail
/// expression like `{ 42 }` (a `Stmt::Expr` tail counts as "returning"
/// a value there). Divergence is a different question: "does this
/// path never complete normally at all" (it only throws/returns).
/// Reusing `block_returns` here previously misclassified an all-block
/// match arm's `{ 42 }` body as divergent, so a match where every arm
/// was a block silently dropped every arm's type and fell back to
/// `void` (adding a bare sibling arm masked the bug because ANY
/// non-diverging arm supplies the result type).
fn arm_body_diverges(body: &Expr) -> bool {
    expr_diverges(body)
}

/// The element of an indexed value: an array's element, a map's value, any tuple element.
fn proj_elem(rv: &RVal) -> Option<RVal> {
    match rv {
        RVal::Arr(e) => Some((**e).clone()),
        RVal::Map(_, v) => Some((**v).clone()),
        RVal::Tup(v) => v.iter().cloned().fold(None, |a, b| match a {
            None => Some(b),
            Some(a) => Some(range::join(a, b)),
        }),
        RVal::Alt(alts) => alts.iter().filter_map(proj_elem).fold(None, |a, b| match a {
            None => Some(b),
            Some(a) => Some(range::join(a, b)),
        }),
        _ => None,
    }
}

/// A field (`t.0`, `s.name`) of a tuple / struct value.
fn proj_field(rv: &RVal, field: &str) -> Option<RVal> {
    match rv {
        RVal::Tup(v) => field.parse::<usize>().ok().and_then(|i| v.get(i).cloned()),
        RVal::Struct(_, fs) => fs.iter().find(|(n, _)| n == field).map(|(_, v)| v.clone()),
        RVal::Alt(alts) => alts.iter().filter_map(|a| proj_field(a, field)).fold(None, |a, b| match a {
            None => Some(b),
            Some(a) => Some(range::join(a, b)),
        }),
        _ => None,
    }
}

fn bind_generic(binds: &mut std::collections::HashMap<u32, RVal>, id: u32, rv: RVal) {
    let next = match binds.remove(&id) {
        Some(prev) => range::join(prev, rv),
        None => rv,
    };
    binds.insert(id, next);
}

/// Bind the generic parameters of the declared parameter type `pt` from the value `rv` passed for it.
fn extract_binds(pt: &Type, rv: &RVal, gen: &[u32], binds: &mut std::collections::HashMap<u32, RVal>) {
    match (pt, rv) {
        (Type::Var(id), _) if gen.contains(id) => bind_generic(binds, *id, rv.clone()),
        (_, RVal::Alt(alts)) => {
            for a in alts {
                extract_binds(pt, a, gen, binds);
            }
        }
        (Type::Function { ret, .. }, RVal::Closure(r)) => extract_binds(ret, r, gen, binds),
        (Type::Array { element, .. }, RVal::Arr(e)) | (Type::Set { element }, RVal::Arr(e)) => {
            extract_binds(element, e, gen, binds)
        }
        (Type::Tuple { elements }, RVal::Tup(v)) if elements.len() == v.len() => {
            for (t, e) in elements.iter().zip(v.iter()) {
                extract_binds(t, e, gen, binds);
            }
        }
        (Type::Map { key, value }, RVal::Map(k, v)) => {
            extract_binds(key, k, gen, binds);
            extract_binds(value, v, gen, binds);
        }
        (Type::Option { inner }, RVal::Ctor(n, a)) if matches!(n.as_str(), "Some" | "some") && a.len() == 1 => {
            extract_binds(inner, &a[0], gen, binds)
        }
        (Type::Result { ok, .. }, RVal::Ctor(n, a)) if n == "Ok" && a.len() == 1 => extract_binds(ok, &a[0], gen, binds),
        (Type::Result { err, .. }, RVal::Ctor(n, a)) if n == "Err" && a.len() == 1 => extract_binds(err, &a[0], gen, binds),
        _ => {}
    }
}

/// The value of a generic function's result: its return type with the bound parameters substituted.
fn build_ret(rt: &Type, binds: &std::collections::HashMap<u32, RVal>) -> Option<RVal> {
    match rt {
        Type::Var(id) => binds.get(id).cloned(),
        Type::Array { element, .. } | Type::Set { element } => {
            build_ret(element, binds).map(|e| RVal::Arr(Box::new(e)))
        }
        Type::Tuple { elements } => {
            let parts: Vec<Option<RVal>> = elements.iter().map(|t| build_ret(t, binds)).collect();
            if parts.iter().all(|p| p.is_none()) {
                None
            } else {
                Some(RVal::Tup(parts.into_iter().map(|p| p.unwrap_or(RVal::Unk)).collect()))
            }
        }
        Type::Map { key, value } => match (build_ret(key, binds), build_ret(value, binds)) {
            (None, None) => None,
            (k, v) => Some(RVal::Map(Box::new(k.unwrap_or(RVal::Unk)), Box::new(v.unwrap_or(RVal::Unk)))),
        },
        Type::Option { inner } => build_ret(inner, binds).map(|x| RVal::Ctor("Some".to_string(), vec![x])),
        Type::Result { ok, err } => {
            let a = build_ret(ok, binds).map(|x| RVal::Ctor("Ok".to_string(), vec![x]));
            let b = build_ret(err, binds).map(|x| RVal::Ctor("Err".to_string(), vec![x]));
            TypeChecker::join_opt(a, b)
        }
        _ => None,
    }
}

/// Returns true if a block's control flow always diverges (throws or
/// returns) on every path -- i.e. it can never complete normally with
/// a value. Used to exclude a divergent if/match branch from value-type
/// unification: a branch that only ever throws/returns contributes no
/// type, and the expression's type comes from the other branch(es).
fn block_diverges(block: &Block) -> bool {
    block.stmts.last().is_some_and(stmt_diverges)
}

fn stmt_diverges(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Return { .. } => true,
        Stmt::Throw { .. } => true,
        Stmt::If {
            then_block,
            elif_clauses,
            else_block,
            ..
        } => {
            // An if/elif/else statement diverges only if EVERY branch
            // diverges, including a mandatory else (no else => it can
            // fall through without diverging).
            block_diverges(then_block)
                && elif_clauses.iter().all(|(_, b)| block_diverges(b))
                && else_block.as_ref().is_some_and(block_diverges)
        }
        Stmt::TryCatch {
            try_block,
            catch_block,
            ..
        } => block_diverges(try_block) && block_diverges(catch_block),
        Stmt::DenyBlock { body, .. } => block_diverges(body),
        // A tail expression statement diverges only if the expression
        // itself always diverges (e.g. a nested if/match whose every
        // branch throws/returns) -- a plain value expression like `42`
        // does NOT diverge, it's the block's value.
        Stmt::Expr { expr, .. } => expr_diverges(expr),
        _ => false,
    }
}

/// Returns true if an expression (a match-arm body, or a block's tail
/// expression) always diverges rather than producing a value.
fn expr_diverges(expr: &Expr) -> bool {
    match expr {
        Expr::Block { block, .. } => block_diverges(block),
        Expr::IfExpr {
            then_branch,
            else_branch,
            ..
        } => {
            block_diverges(then_branch) && else_branch.as_ref().is_some_and(block_diverges)
        }
        Expr::MatchExpr { arms, .. } => {
            !arms.is_empty() && arms.iter().all(|a| expr_diverges(&a.body))
        }
        _ => false,
    }
}

fn stmt_returns(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Return { .. } => true,
        Stmt::Throw { .. } => true,
        Stmt::If {
            then_block,
            elif_clauses,
            else_block,
            ..
        } => {
            // All branches must return, including else.
            let then_ok = block_returns(then_block);
            let elifs_ok = elif_clauses.iter().all(|(_, b)| block_returns(b));
            let else_ok = else_block.as_ref().is_some_and(block_returns);
            then_ok && elifs_ok && else_ok
        }
        Stmt::TryCatch {
            try_block,
            catch_block,
            ..
        } => block_returns(try_block) && block_returns(catch_block),
        // An expression statement at the end of a block can serve as an
        // implicit return value (expression-bodied functions).
        Stmt::Expr { .. } => true,
        // A deny block returns iff its body returns on all paths.
        Stmt::DenyBlock { body, .. } => block_returns(body),
        _ => false,
    }
}

/// The integer-arithmetic builtin names (v1.4 decision 2).
fn is_int_arith_builtin_name(name: &str) -> bool {
    matches!(
        name,
        "wrapping_add"
            | "wrapping_sub"
            | "wrapping_mul"
            | "saturating_add"
            | "saturating_sub"
            | "saturating_mul"
            | "add_overflows"
            | "sub_overflows"
            | "mul_overflows"
    )
}

/// An integer literal, possibly negated.
/// What a generic body requires of a type parameter (G3-N5/N6), checked at
/// every instantiation once all bodies have been checked.
#[derive(Clone, PartialEq, Debug)]
enum GenReqKind {
    /// An integer literal adopted the parameter (`x + 1`, `x < 0`).
    IntLit(i64),
    /// `let (a, b) = x`: `x` must be a tuple of exactly that many elements
    /// (G4 round 16: an `i64` reached the backend as a tuple, internal error).
    Tuple(usize),
    /// `- * / % **` or unary `-`.
    Numeric(&'static str),
    /// `+` between two values of the parameter: a number or `str`.
    AddOrStr,
    /// `< > <= >=` between two values of the parameter.
    Ordered(&'static str),
    /// `& | ^ << >>`, and the integer-arithmetic builtins (`wrapping_add`, ..).
    Integer(&'static str),
    /// `x as <number>` in a free generic function: `x` must be a number,
    /// `bool` or `char` (a handle's bits are an address, G4 round 12).
    ScalarCast(&'static str),
    /// A container builtin (`len`, `map_keys`, `sort`, ..) applied to the
    /// parameter (G4 round 2): the builtin reads the value as a str, array or
    /// map, so `fn g<T>(x: T) { len(x) }` with `g(4096)` read address 4096.
    Shape(&'static str, ShapeNeed),
    /// G4 round 26: the parameter is a map / set key (`map<K, V>` in the body):
    /// keys compare as integers, bool, char, float or str only (ledger Z07), so
    /// `K = dyn` (or a struct) keyed by the address.
    MapKey,
    /// G4 round 26: the parameter is a `group_by` key, compared by its text.
    TextKey,
}

/// The value kinds a container builtin reads (see [`GenReqKind::Shape`]).
#[derive(Clone, Copy, PartialEq, Debug)]
enum ShapeNeed {
    /// `len`: a str, array, map, set or tuple.
    Sized,
    /// `contains`: a str, array, map or set.
    Searchable,
    /// `map_keys` / `keys`: a map.
    Map,
    /// `sort` / `reverse`: an array.
    Array,
}

impl ShapeNeed {
    fn accepts(self, t: &Type) -> bool {
        match self {
            ShapeNeed::Sized => matches!(t, Type::Str | Type::Array { .. } | Type::Map { .. } | Type::Set { .. } | Type::Tuple { .. }),
            ShapeNeed::Searchable => matches!(t, Type::Str | Type::Array { .. } | Type::Map { .. } | Type::Set { .. }),
            ShapeNeed::Map => matches!(t, Type::Map { .. }),
            ShapeNeed::Array => matches!(t, Type::Array { .. }),
        }
    }

    fn describe(self) -> &'static str {
        match self {
            ShapeNeed::Sized => "a str, array, map, set or tuple",
            ShapeNeed::Searchable => "a str, array, map or set",
            ShapeNeed::Map => "a map",
            ShapeNeed::Array => "an array",
        }
    }
}

/// Whether type `t` meets requirement `kind` of a generic body: (ok, code, what it needs).
fn gen_req_verdict(kind: &GenReqKind, t: Type) -> (bool, &'static str, String) {
    match kind {
            GenReqKind::IntLit(v) => {
                if !t.is_integer() {
                    (false, kryos_errors::codes::E0100, format!("the integer literal `{v}` beside it needs an integer type (no implicit int-to-float conversion)"))
                } else if !int_literal_fits(*v, &t) {
                    (false, kryos_errors::codes::E0111, format!("the literal `{v}` beside it is out of range for `{t}`"))
                } else {
                    (true, kryos_errors::codes::E0100, String::new())
                }
            }
            GenReqKind::Tuple(n) => (
                matches!(&t, Type::Tuple { elements } if elements.len() == *n),
                kryos_errors::codes::E0100,
                format!("destructuring it as `({})` needs a {n}-tuple", vec!["_"; *n].join(", ")),
            ),
            GenReqKind::Numeric(op) => (t.is_numeric(), kryos_errors::codes::E0100, format!("`{op}` on it needs a numeric type")),
            GenReqKind::AddOrStr => (t.is_numeric() || t == Type::Str, kryos_errors::codes::E0100, "`+` on it needs a number or `str`".to_string()),
            GenReqKind::Ordered(op) => (
                t.is_numeric() || matches!(t, Type::Str | Type::Char | Type::Bool | Type::USize | Type::ISize),
                kryos_errors::codes::E0100,
                format!("`{op}` on it needs a number, `str` or `char`"),
            ),
            GenReqKind::Integer(op) => (t.is_integer(), kryos_errors::codes::E0100, format!("`{op}` on it needs an integer type")),
            GenReqKind::ScalarCast(op) => (
                t.is_numeric() || matches!(t, Type::Bool | Type::Char | Type::USize | Type::ISize),
                kryos_errors::codes::E0100,
                format!("`{op}` on it needs a number, `bool` or `char` (not a `str`, array, map or struct)"),
            ),
            GenReqKind::Shape(builtin, need) => (
                need.accepts(&t),
                kryos_errors::codes::E0100,
                format!("`{builtin}` on it needs {}", need.describe()),
            ),
            GenReqKind::TextKey => (
                !type_has_dyn(&t),
                kryos_errors::codes::E0100,
                "it is a `group_by` key, compared by its text, and a `dyn` prints as `<dyn Trait>`".to_string(),
            ),
            GenReqKind::MapKey => (
                t.is_integer() || matches!(t, Type::Bool | Type::Char | Type::Str | Type::F32 | Type::F64 | Type::USize | Type::ISize),
                kryos_errors::codes::E0100,
                "it is used as a map or set key, which compares integers, bool, char, float or str only".to_string(),
            ),
    }
}

#[derive(Clone, PartialEq, Debug)]
struct GenReq {
    kind: GenReqKind,
    /// The operation in the generic body.
    op_span: Span,
    fn_name: String,
}

fn binop_symbol(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Mod => "%",
        BinOp::Pow => "**",
        BinOp::Lt => "<",
        BinOp::Gt => ">",
        BinOp::LtEq => "<=",
        BinOp::GtEq => ">=",
        BinOp::Eq => "==",
        BinOp::Neq => "!=",
        BinOp::BitAnd => "&",
        BinOp::BitOr => "|",
        BinOp::BitXor => "^",
        BinOp::Shl => "<<",
        BinOp::Shr => ">>",
        _ => "?",
    }
}

/// Whether a written type names a raw pointer (`*T` / `*mut T`) at any depth.
fn type_expr_names_pointer(t: &TypeExpr) -> bool {
    match t {
        TypeExpr::Pointer { .. } => true,
        TypeExpr::Generic { args, .. } => args.iter().any(type_expr_names_pointer),
        TypeExpr::Tuple { elements, .. } => elements.iter().any(type_expr_names_pointer),
        TypeExpr::Function { params, ret, .. } => {
            params.iter().any(type_expr_names_pointer) || type_expr_names_pointer(ret)
        }
        TypeExpr::Array { element: inner, .. }
        | TypeExpr::Optional { inner, .. }
        | TypeExpr::Reference { inner, .. }
        | TypeExpr::Shared { inner, .. }
        | TypeExpr::Weak { inner, .. } => type_expr_names_pointer(inner),
        _ => false,
    }
}

/// The value of an integer literal, or of a negated one.
fn int_literal_value(e: &Expr) -> Option<i64> {
    match e {
        Expr::IntLiteral { value, .. } => Some(*value),
        Expr::UnaryOp { op: UnOp::Neg, operand, .. } => match operand.as_ref() {
            Expr::IntLiteral { value, .. } => Some(value.wrapping_neg()),
            _ => None,
        },
        _ => None,
    }
}

/// Does the literal `v` fit the integer type `t`?
fn int_literal_fits(v: i64, t: &Type) -> bool {
    match t {
        Type::I8 => i8::try_from(v).is_ok(),
        Type::I16 => i16::try_from(v).is_ok(),
        Type::I32 => i32::try_from(v).is_ok(),
        Type::U8 => u8::try_from(v).is_ok(),
        Type::U16 => u16::try_from(v).is_ok(),
        Type::U32 => u32::try_from(v).is_ok(),
        Type::U64 | Type::U128 | Type::USize => v >= 0,
        _ => true,
    }
}

fn is_int_literal_expr(e: &Expr) -> bool {
    match e {
        Expr::IntLiteral { .. } => true,
        Expr::UnaryOp { op: UnOp::Neg, operand, .. } => matches!(operand.as_ref(), Expr::IntLiteral { .. }),
        _ => false,
    }
}
