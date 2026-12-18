//! Method-call spelling of the global builtins on builtin receiver types.
//!
//! `xs.len()` means `len(xs)`, `s.trim()` means `trim(s)`, `xs.push(v)` means
//! `push(xs, v)`, for the builtins in [`BUILTIN_METHOD_SUGAR`] when the receiver
//! is a builtin type (`str`, `[T]`, `map<K, V>`, a number, `bool`) that the
//! builtin itself accepts as its first argument (LEDGER 2026-11-28, "Language
//! decisions"). It is spelling only: the checker types the sugared call as the
//! ordinary call, and after checking [`elaborate_builtin_methods`] rewrites the
//! node into that ordinary call, so ownership analysis, capability inference,
//! MIR lowering and both backends see EXACTLY what the global form produces. No
//! capability, ownership or purity rule can differ between `x.f(a)` and `f(x, a)`
//! because no later pass ever sees `x.f(a)`.
//!
//! The rules that keep it from becoming a second, weaker way to call things:
//!
//! * A user struct / enum receiver never gets the sugar, and any method of the
//!   receiver's own type (inherent, trait, actor handler, fn-typed field) is
//!   resolved first: the sugar is only reached for a builtin receiver type.
//! * A method the program declares for a builtin type itself (`impl i64 { fn
//!   abs(self) .. }`, `impl Meas for str { fn len(self) .. }`, or `impl .. for`
//!   `map`, `string`, an alias of an array type) is that type's own method, and
//!   the spelling never takes its place. Method syntax cannot call a method
//!   declared on a builtin type yet (E0107 for every name, the builtin names
//!   included), so the spelling steps aside and the call stays an E0107 whose
//!   note names the impl: nothing silently calls the builtin where the program
//!   wrote its own method. The check is per receiver type (`impl .. for i64`
//!   does not touch an `f64` receiver).
//! * The plain name must still mean the builtin at the call site. A local of
//!   that name, a function declared or imported with it (the program's one flat
//!   namespace), or an enum variant named so (a bare `f(..)` is lowered as the
//!   variant's constructor) would capture the rewritten call, so the call stays
//!   an E0107 with a note that says what shadows the builtin.
//! * A builtin that requires a capability is never sugared (none in the list
//!   does; the guard is for the next edit of the list).
//! * The rewrite fails closed: every call site the checker accepted as sugar must
//!   be found and rewritten, or the compile stops with an error. An accepted but
//!   un-rewritten call would reach the capability checker as a plain method
//!   call, which does not apply the builtin's own rules.

use crate::ty::Type;
use kryos_ast::{Block, Decl, Expr, Module, Param, Pattern, Stmt, StringPart};
use kryos_errors::{Diagnostic, Span};
use std::collections::HashSet;

/// The builtins that may be spelled as methods of a builtin receiver. Every
/// one is ambient (requires no capability); the checker also asks
/// `required_capability_for_builtin` before applying the sugar.
pub const BUILTIN_METHOD_SUGAR: &[&str] = &[
    "len",
    "push",
    "pop",
    "contains",
    "starts_with",
    "ends_with",
    "trim",
    "to_upper",
    "to_lower",
    "replace",
    "split",
    "join",
    "substr",
    "sort",
    "reverse",
    "abs",
    "to_string",
];

/// Is `name` one of the builtins that has a method spelling?
pub fn is_builtin_method_name(name: &str) -> bool {
    BUILTIN_METHOD_SUGAR.contains(&name)
}

/// Does the global builtin `method` accept `recv` as its first argument, for the
/// builtin receiver types the sugar covers? `recv` is already resolved. A type
/// the builtin would reject as `method(recv, ..)` (a `len` of a number, a `push`
/// onto a string) is not accepted, so the call stays an E0107.
pub fn builtin_accepts_receiver(method: &str, recv: &Type) -> bool {
    match method {
        "len" | "contains" => matches!(recv, Type::Str | Type::Array { .. } | Type::Map { .. }),
        "push" | "pop" | "sort" | "reverse" => matches!(recv, Type::Array { .. }),
        "starts_with" | "ends_with" | "trim" | "to_upper" | "to_lower" | "replace" | "split"
        | "substr" => matches!(recv, Type::Str),
        // `join(arr: [str], sep: str)`: an array whose element is a str, or is
        // not known yet (the call's own unification binds it to `str`).
        "join" => match recv {
            Type::Array { element, .. } => {
                matches!(**element, Type::Str | Type::Var(_) | Type::Error)
            }
            _ => false,
        },
        "abs" => recv.is_numeric(),
        "to_string" => {
            recv.is_numeric()
                || matches!(
                    recv,
                    Type::Str
                        | Type::Bool
                        | Type::Char
                        | Type::Array { .. }
                        | Type::Map { .. }
                        | Type::Tuple { .. }
                )
        }
        _ => false,
    }
}

/// What shadows a builtin's plain name at a call site.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NameShadow {
    /// A variable of that name is in scope.
    Variable,
    /// A function of that name was declared or imported in the program.
    Function,
    /// An enum variant of that name, in the named enum.
    Variant(String),
}

/// Is `named`, the type an `impl` block's target name stands for, the same kind
/// of type as the builtin receiver `recv`? Kind, not equality: an impl target
/// carries no type arguments, so `[i64]` and `[str]` are both just "an array" to
/// it. Matching too widely can only refuse the spelling, never let the builtin
/// take a user method's place.
pub(crate) fn same_receiver_kind(named: &Type, recv: &Type) -> bool {
    std::mem::discriminant(named) == std::mem::discriminant(recv)
}

/// The identity of one sugared call site. A span alone is not unique: every
/// module (imported and user) is lexed as file 0, so two declarations from two
/// files can hold calls at the same byte range. The top-level declaration the
/// call sits in (its address in the module being checked, stable from the check
/// to the rewrite) tells those apart, and within one declaration a (span,
/// method, argument count) triple names one source call.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SugarKey {
    pub(crate) decl: usize,
    pub(crate) span: Span,
    pub(crate) method: String,
    pub(crate) nargs: usize,
}

/// The call sites the checker accepted as builtin method sugar, to be rewritten
/// into ordinary calls by [`elaborate_builtin_methods`].
#[derive(Clone, Debug, Default)]
pub struct BuiltinMethodSugar {
    sites: HashSet<SugarKey>,
    /// Constant operations the checker folded as u64 (keyed by declaration and span), with
    /// their value: each is replaced by that literal, so the backends (which compute a
    /// literal-only `/ % >>` signed) produce exactly the folded value.
    consts: std::collections::HashMap<(usize, Span), i64>,
    /// The folded operations among `consts` whose operand is a top-level u64 constant: their
    /// value is a u64 wherever it lands (`println("{K - 1}")`), so the replacement is `value as u64`.
    typed_u64: HashSet<(usize, Span)>,
    /// Constant arguments of a generic parameter the checker decided as u64 (keyed by
    /// declaration and span): each is converted `as u64`, so the call is instantiated at u64.
    u64_casts: HashSet<(usize, Span)>,
    /// The struct / actor each method call's receiver resolved to (`None` when
    /// it did not, or differed between two checks of the call), keyed like a
    /// sugar site. Read by `actor_qualify`.
    receivers: std::collections::HashMap<SugarKey, Option<String>>,
}

impl BuiltinMethodSugar {
    pub(crate) fn note_receiver(&mut self, key: SugarKey, ty: Option<String>) {
        match self.receivers.get(&key) {
            None => {
                self.receivers.insert(key, ty);
            }
            Some(prev) if *prev != ty => {
                self.receivers.insert(key, None);
            }
            Some(_) => {}
        }
    }

    pub(crate) fn receivers(&self) -> &std::collections::HashMap<SugarKey, Option<String>> {
        &self.receivers
    }

    /// How many call sites were accepted as sugar.
    pub fn len(&self) -> usize {
        self.sites.len()
    }

    /// Were none accepted?
    pub fn is_empty(&self) -> bool {
        self.sites.is_empty()
    }

    pub(crate) fn insert(&mut self, key: SugarKey) {
        self.sites.insert(key);
    }

    pub(crate) fn remove(&mut self, key: &SugarKey) {
        self.sites.remove(key);
    }

    pub(crate) fn insert_const(&mut self, key: (usize, Span), value: i64) {
        self.consts.insert(key, value);
    }

    pub(crate) fn mark_const_u64(&mut self, key: (usize, Span)) {
        self.typed_u64.insert(key);
    }

    pub(crate) fn insert_u64_cast(&mut self, key: (usize, Span)) {
        self.u64_casts.insert(key);
    }
}

/// Rewrite every call site in `sugar` from `recv.f(args)` into `f(recv, args)`,
/// in place, keeping the call's span. Returns an error diagnostic for every
/// recorded site that was not found: the program must not go on to the
/// capability / ownership / lowering passes with an accepted call still spelled
/// as a method call.
pub fn elaborate_builtin_methods(module: &mut Module, sugar: &BuiltinMethodSugar) -> Vec<Diagnostic> {
    let mut diags = elaborate_consts(module, sugar);
    diags.extend(elaborate_u64_casts(module, sugar));
    if sugar.is_empty() {
        return diags;
    }
    diags.extend(elaborate_sites(module, sugar));
    diags
}

/// Replace every constant operation the checker folded as u64 by its value (same span). A
/// recorded operation that is not found is an internal error: the program must not reach the
/// backends computing it another way.
fn elaborate_consts(module: &mut Module, sugar: &BuiltinMethodSugar) -> Vec<Diagnostic> {
    if sugar.consts.is_empty() {
        return Vec::new();
    }
    let mut applied: HashSet<(usize, Span)> = HashSet::new();
    let mut rewrite = |decl: usize, e: &mut Expr| {
        let span = e.span();
        let key = if sugar.consts.contains_key(&(decl, span)) { (decl, span) } else { (0, span) };
        if let Some(&value) = sugar.consts.get(&key) {
            if !matches!(e, Expr::IntLiteral { .. }) {
                let lit = Expr::IntLiteral { value, span };
                *e = if sugar.typed_u64.contains(&key) {
                    Expr::Cast { expr: Box::new(lit), ty: kryos_ast::TypeExpr::Simple { name: "u64".to_string(), span }, span }
                } else {
                    lit
                };
            }
            applied.insert(key);
        }
    };
    walk_module(module, &mut rewrite);
    let mut missing: Vec<&(usize, Span)> = sugar.consts.keys().filter(|k| !applied.contains(*k)).collect();
    missing.sort_by_key(|(_, sp)| (sp.file_id, sp.start, sp.end));
    missing
        .into_iter()
        .map(|(_, sp)| {
            Diagnostic::error(
                "internal compiler error: a constant operation folded as u64 could not be replaced by its value; stopping so no backend computes it another way".to_string(),
            )
            .with_label(*sp, "here")
            .with_code(kryos_errors::codes::E0110)
        })
        .collect()
}

/// Convert every generic-call constant argument the checker decided as u64 into `arg as u64`
/// (same span), after `elaborate_consts` replaced a folded operation by its value. A recorded
/// argument that is not found is an internal error: the call must not be instantiated at i64.
fn elaborate_u64_casts(module: &mut Module, sugar: &BuiltinMethodSugar) -> Vec<Diagnostic> {
    if sugar.u64_casts.is_empty() {
        return Vec::new();
    }
    let mut applied: HashSet<(usize, Span)> = HashSet::new();
    let mut rewrite = |decl: usize, e: &mut Expr| {
        let span = e.span();
        let key = if sugar.u64_casts.contains(&(decl, span)) { (decl, span) } else { (0, span) };
        // Post-order: the first node with the span is the innermost one; wrap it once.
        if sugar.u64_casts.contains(&key) && applied.insert(key) {
            let inner = std::mem::replace(e, Expr::IntLiteral { value: 0, span });
            *e = Expr::Cast {
                expr: Box::new(inner),
                ty: kryos_ast::TypeExpr::Simple { name: "u64".to_string(), span },
                span,
            };
        }
    };
    walk_module(module, &mut rewrite);
    // A cast inside a constant operation `elaborate_consts` replaced by its value (`id(id(5)) + id(id(MAX))`
    // folded as one u64 constant) has nothing left to convert: the value is already the u64 one.
    let inside_folded = |sp: &Span| {
        sugar
            .consts
            .keys()
            .any(|(_, c)| c.file_id == sp.file_id && c.start <= sp.start && sp.end <= c.end && *c != *sp)
    };
    let mut missing: Vec<&(usize, Span)> =
        sugar.u64_casts.iter().filter(|k| !applied.contains(*k) && !inside_folded(&k.1)).collect();
    missing.sort_by_key(|(_, sp)| (sp.file_id, sp.start, sp.end));
    missing
        .into_iter()
        .map(|(_, sp)| {
            Diagnostic::error(
                "internal compiler error: a constant argument decided as u64 could not be converted; stopping so the call is not instantiated at i64".to_string(),
            )
            .with_label(*sp, "here")
            .with_code(kryos_errors::codes::E0110)
        })
        .collect()
}

fn elaborate_sites(module: &mut Module, sugar: &BuiltinMethodSugar) -> Vec<Diagnostic> {
    let mut applied: HashSet<SugarKey> = HashSet::new();
    let mut rewrite = |decl: usize, e: &mut Expr| {
        let key = match e {
            Expr::MethodCall {
                method, args, span, ..
            } => SugarKey {
                decl,
                span: *span,
                method: method.clone(),
                nargs: args.len(),
            },
            _ => return,
        };
        if !sugar.sites.contains(&key) {
            return;
        }
        match std::mem::replace(e, Expr::NoneLiteral { span: Span::DUMMY }) {
            Expr::MethodCall {
                object,
                method,
                args,
                span,
            } => {
                let mut call_args = Vec::with_capacity(args.len() + 1);
                call_args.push(*object);
                call_args.extend(args);
                *e = Expr::FnCall {
                    callee: Box::new(Expr::Identifier {
                        name: method,
                        span: callee_span(span),
                    }),
                    args: call_args,
                    span,
                };
                applied.insert(key);
            }
            other => *e = other,
        }
    };
    walk_module(module, &mut rewrite);

    let mut missing: Vec<&SugarKey> = sugar
        .sites
        .iter()
        .filter(|k| !applied.contains(*k))
        .collect();
    missing.sort_by_key(|k| (k.span.start, k.span.end));
    missing
        .into_iter()
        .map(|k| {
            Diagnostic::error(format!(
                "internal compiler error: the call `.{m}(..)` was accepted as the builtin `{m}(..)` but could not be rewritten to it; stopping so capability and ownership analysis never see an unelaborated builtin call",
                m = k.method
            ))
            .with_label(k.span, "here")
            .with_code(kryos_errors::codes::E0110)
        })
        .collect()
}

/// The span the rewritten call's callee identifier gets: a point at the start
/// of the call, so it can never equal the span of a real identifier.
pub(crate) fn callee_span(call: Span) -> Span {
    Span::new(call.file_id, call.start, call.start)
}

// ---- Complete mutable walk over every expression of a module -----------------
//
// Post-order: an expression's children are visited before the expression, so a
// rewrite of a node never has to revisit what it adopted. No `_ =>` arm on
// purpose: a new AST node must be placed here, or this crate stops compiling.

type Visit<'a> = &'a mut dyn FnMut(usize, &mut Expr);

pub(crate) fn walk_module(module: &mut Module, f: Visit) {
    for decl in module.declarations.iter_mut() {
        let key = decl as *const Decl as usize;
        walk_decl(decl, key, f);
    }
}

fn walk_decl(decl: &mut Decl, d: usize, f: Visit) {
    match decl {
        Decl::Function { params, body, .. } => {
            walk_params(params, d, f);
            if let Some(b) = body {
                walk_block(b, d, f);
            }
        }
        Decl::Struct { fields, .. } => {
            for field in fields.iter_mut() {
                if let Some(e) = &mut field.default {
                    walk_expr(e, d, f);
                }
            }
        }
        Decl::Trait { methods, .. } | Decl::Impl { methods, .. } => {
            for m in methods.iter_mut() {
                walk_decl(m, d, f);
            }
        }
        Decl::Actor {
            state_fields,
            handlers,
            ..
        } => {
            for field in state_fields.iter_mut() {
                if let Some(e) = &mut field.default {
                    walk_expr(e, d, f);
                }
            }
            for h in handlers.iter_mut() {
                walk_params(&mut h.params, d, f);
                walk_block(&mut h.body, d, f);
            }
        }
        Decl::Extern { items, .. } => {
            for item in items.iter_mut() {
                walk_decl(item, d, f);
            }
        }
        Decl::Const { value, .. } => walk_expr(value, d, f),
        Decl::Enum { .. } | Decl::TypeAlias { .. } | Decl::Import { .. } => {}
    }
}

fn walk_params(params: &mut [Param], d: usize, f: Visit) {
    for p in params.iter_mut() {
        if let Some(def) = &mut p.default {
            walk_expr(def, d, f);
        }
    }
}

fn walk_block(b: &mut Block, d: usize, f: Visit) {
    for s in b.stmts.iter_mut() {
        walk_stmt(s, d, f);
    }
}

fn walk_stmt(s: &mut Stmt, d: usize, f: Visit) {
    match s {
        Stmt::Let { value, pattern, .. } => {
            if let Some(p) = pattern {
                walk_pattern(p, d, f);
            }
            if let Some(v) = value {
                walk_expr(v, d, f);
            }
        }
        Stmt::Assign { target, value, .. } => {
            walk_expr(target, d, f);
            walk_expr(value, d, f);
        }
        Stmt::Return { value, .. } => {
            if let Some(v) = value {
                walk_expr(v, d, f);
            }
        }
        Stmt::If {
            condition,
            then_block,
            elif_clauses,
            else_block,
            ..
        } => {
            walk_expr(condition, d, f);
            walk_block(then_block, d, f);
            for (c, b) in elif_clauses.iter_mut() {
                walk_expr(c, d, f);
                walk_block(b, d, f);
            }
            if let Some(b) = else_block {
                walk_block(b, d, f);
            }
        }
        Stmt::For {
            pattern,
            iterable,
            body,
            ..
        } => {
            walk_pattern(pattern, d, f);
            walk_expr(iterable, d, f);
            walk_block(body, d, f);
        }
        Stmt::While {
            condition, body, ..
        } => {
            walk_expr(condition, d, f);
            walk_block(body, d, f);
        }
        Stmt::Break { .. } | Stmt::Continue { .. } => {}
        Stmt::Expr { expr, .. } | Stmt::Spawn { expr, .. } | Stmt::Throw { expr, .. } => {
            walk_expr(expr, d, f)
        }
        Stmt::Select {
            branches, timeout, ..
        } => {
            for br in branches.iter_mut() {
                walk_expr(&mut br.channel, d, f);
                walk_block(&mut br.body, d, f);
            }
            if let Some(t) = timeout {
                walk_expr(&mut t.duration_ms, d, f);
                walk_block(&mut t.body, d, f);
            }
        }
        Stmt::TryCatch {
            try_block,
            catch_block,
            ..
        } => {
            walk_block(try_block, d, f);
            walk_block(catch_block, d, f);
        }
        Stmt::DenyBlock { body, .. } => walk_block(body, d, f),
    }
}

fn walk_pattern(p: &mut Pattern, d: usize, f: Visit) {
    match p {
        Pattern::Wildcard { .. } | Pattern::Ident { .. } => {}
        Pattern::Literal { expr, .. } => walk_expr(expr, d, f),
        Pattern::Tuple { elements, .. } => {
            for e in elements.iter_mut() {
                walk_pattern(e, d, f);
            }
        }
        Pattern::Struct { fields, .. } => {
            for (_, pat) in fields.iter_mut() {
                walk_pattern(pat, d, f);
            }
        }
        Pattern::Enum { fields, .. } => {
            for pat in fields.iter_mut() {
                walk_pattern(pat, d, f);
            }
        }
        Pattern::Or { patterns, .. } => {
            for pat in patterns.iter_mut() {
                walk_pattern(pat, d, f);
            }
        }
    }
}

fn walk_expr(e: &mut Expr, d: usize, f: Visit) {
    match e {
        Expr::IntLiteral { .. }
        | Expr::FloatLiteral { .. }
        | Expr::StringLiteral { .. }
        | Expr::CharLiteral { .. }
        | Expr::BoolLiteral { .. }
        | Expr::NoneLiteral { .. }
        | Expr::Identifier { .. } => {}
        Expr::InterpolatedString { parts, .. } => {
            for part in parts.iter_mut() {
                if let StringPart::Expr(x) = part {
                    walk_expr(x, d, f);
                }
            }
        }
        Expr::FieldAccess { object, .. } => walk_expr(object, d, f),
        Expr::IndexAccess { object, index, .. } => {
            walk_expr(object, d, f);
            walk_expr(index, d, f);
        }
        Expr::BinaryOp { left, right, .. } | Expr::PipeExpr { left, right, .. } => {
            walk_expr(left, d, f);
            walk_expr(right, d, f);
        }
        Expr::UnaryOp { operand, .. } => walk_expr(operand, d, f),
        Expr::FnCall { callee, args, .. } => {
            walk_expr(callee, d, f);
            for a in args.iter_mut() {
                walk_expr(a, d, f);
            }
        }
        Expr::MethodCall { object, args, .. } => {
            walk_expr(object, d, f);
            for a in args.iter_mut() {
                walk_expr(a, d, f);
            }
        }
        Expr::StaticMethodCall { args, .. } => {
            for a in args.iter_mut() {
                walk_expr(a, d, f);
            }
        }
        Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
            for x in elements.iter_mut() {
                walk_expr(x, d, f);
            }
        }
        Expr::MapLiteral { entries, .. } => {
            for (k, v) in entries.iter_mut() {
                walk_expr(k, d, f);
                walk_expr(v, d, f);
            }
        }
        Expr::StructLiteral { fields, .. } => {
            for (_, v) in fields.iter_mut() {
                walk_expr(v, d, f);
            }
        }
        Expr::Lambda { params, body, .. } => {
            walk_params(params, d, f);
            walk_expr(body, d, f);
        }
        Expr::IfExpr {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            walk_expr(condition, d, f);
            walk_block(then_branch, d, f);
            if let Some(b) = else_branch {
                walk_block(b, d, f);
            }
        }
        Expr::MatchExpr { subject, arms, .. } => {
            walk_expr(subject, d, f);
            for arm in arms.iter_mut() {
                walk_pattern(&mut arm.pattern, d, f);
                if let Some(g) = &mut arm.guard {
                    walk_expr(g, d, f);
                }
                walk_expr(&mut arm.body, d, f);
            }
        }
        Expr::RangeExpr { start, end, .. } => {
            if let Some(s) = start {
                walk_expr(s, d, f);
            }
            if let Some(x) = end {
                walk_expr(x, d, f);
            }
        }
        Expr::Borrow { inner, .. }
        | Expr::Deref { inner, .. }
        | Expr::SharedExpr { inner, .. }
        | Expr::MoveExpr { inner, .. }
        | Expr::WeakExpr { inner, .. } => walk_expr(inner, d, f),
        Expr::ComptimeBlock { body, .. }
        | Expr::QuantumBlock { body, .. }
        | Expr::UnsafeBlock { body, .. } => walk_block(body, d, f),
        Expr::Cast { expr, .. } => walk_expr(expr, d, f),
        Expr::Block { block, .. } => walk_block(block, d, f),
        Expr::Await { value, .. } => walk_expr(value, d, f),
    }
    f(d, e);
}
