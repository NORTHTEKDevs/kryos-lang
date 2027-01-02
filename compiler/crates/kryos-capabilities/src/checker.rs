//! Capability checker - walks the AST and enforces capability rules.
//!
//! Rules enforced:
//! 1. Functions using stdlib modules must declare matching capabilities.
//! 2. Attenuation: child scopes cannot exceed parent capabilities.
//! 3. Immutability: no runtime escalation of capabilities.
//! 4. Budget and sandbox annotations are validated.

use kryos_ast::{Annotation, Decl, Expr, Module, Param, Stmt, StructField, TypeExpr};
use kryos_errors::{Diagnostic, Span};

use std::collections::{HashMap, HashSet};

use crate::model::{
    is_escalation_action, is_known_builtin_name, required_capability_for_builtin,
    required_capability_for_native_symbol, required_capability_for_path, Budget, Capability,
    CapabilitySet, Sandbox,
};

/// How strictly capabilities are enforced. The three modes form a hierarchy
/// `Permissive < Inferred < Strict`:
///
/// - **Permissive** - the historical default. Only functions that carry an
///   explicit `@capabilities(...)` annotation are checked (plus attenuation
///   between annotated scopes). An unannotated function may call any gated
///   builtin. Capabilities are advisory.
///
/// - **Inferred** - deny-by-default at the *boundary*, with interior
///   inference. Every function's effective capability set is computed: an
///   annotated function's set is its declaration (a ceiling); an unannotated
///   interior function's set is *inferred* as the union of what it and its
///   callees require (no annotation needed on helpers). Enforcement then
///   requires that `main` - and any explicitly annotated function - actually
///   holds every capability its body transitively uses. So an unannotated
///   `main` that (directly or through helpers) writes a file is rejected:
///   the program must declare `@capabilities(fs:write)` on `main`. Reading
///   `main`'s annotation tells you the program's entire authority.
///
/// - **Strict** - every function is treated as annotated with exactly its
///   declaration (empty if unannotated). Every gated builtin call from an
///   unannotated function is an error. This is `--strict-capabilities`:
///   maximally explicit, every function auditable in isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityMode {
    Permissive,
    Inferred,
    Strict,
}

impl CapabilityMode {
    /// Parse a mode name (from `kryos.toml` / `--capabilities-mode`).
    pub fn from_str(s: &str) -> Option<CapabilityMode> {
        match s {
            "permissive" => Some(CapabilityMode::Permissive),
            "inferred" => Some(CapabilityMode::Inferred),
            "strict" => Some(CapabilityMode::Strict),
            _ => None,
        }
    }
}

/// Run the capability checking pass over a module in the given [`CapabilityMode`].
/// Enforce that raw-memory primitives are only used by code that DECLARES
/// `ffi`, at the direct call site, without that requirement propagating.
///
/// Call this on the ROOT module *before* imported declarations are merged in,
/// so it sees user code only. The stdlib is the trusted computing base here:
/// it is built on these primitives (`alloc` in 14 modules), and propagating a
/// requirement out of it would make `std::json::parse` demand `ffi` from every
/// caller -- measured, and it makes the language unusable.
///
/// Without this, capability attenuation is defeated outright: a program
/// declaring NO capabilities passes `--strict-capabilities` and still reads
/// any string in the host process via `str_to_ptr` + `ptr_byte_at`
/// (tests/security/cap_escape_raw_memory.kry).
///
/// The pass runs in [`CapabilityMode::Strict`] so EVERY function of the
/// scanned module is charged for its own raw-memory calls. It ran in
/// `Inferred` before, which checks only `main` and annotated functions, so
/// moving the same two calls into an unannotated helper in the same file
/// passed every mode and read arbitrary memory (`tests/security/
/// cap_escape_raw_memory_helper.kry`). Strict does not make the requirement
/// propagate: a CALL to a function that needs `ffi` raises E0507, whose
/// message names the callee rather than a builtin, and the filter below keeps
/// only diagnostics that name a raw-memory builtin.
pub fn check_raw_memory_direct(module: &Module) -> Vec<Diagnostic> {
    // The `std::ffi` exports this module imports are raw memory and C calls
    // under another spelling (B3): the stdlib is exempt because it is built on
    // the primitives, but `std::ffi` is the one stdlib module whose exports ARE
    // the primitives, so a user module calling them is gated like `str_to_ptr`.
    let mut ffi_names = std_ffi_names_imported_by(module);
    // Stdlib-internal helpers that read an address the caller passes (reachable
    // by name once any import pulls them into the flat namespace) are raw
    // memory in a user module too.
    ffi_names.extend(
        crate::model::STD_RAW_MEMORY_HELPERS
            .iter()
            .map(|s| s.to_string()),
    );
    let diags = crate::model::with_raw_memory_gate_for(ffi_names.clone(), || {
        check_capabilities_mode(module, CapabilityMode::Strict)
    });
    // Report ONLY the raw-memory findings. Every other diagnostic from this
    // extra pass is a duplicate of the real check that runs on the merged
    // module, and the root module alone cannot see imported callees.
    diags
        .into_iter()
        .filter(|d| {
            d.is_error()
                && (crate::model::RAW_MEMORY_BUILTINS
                    .iter()
                    .any(|b| d.message.contains(&format!("`{b}`")))
                    || ffi_names
                        .iter()
                        .any(|n| d.message.contains(&format!("`{n}`")))
                    // An `extern` call whose native needs `ffi` (the
                    // `kryos_ffi_*` and `kryos_ptr_*` natives, the allocators,
                    // and every native nobody classified -- B4) is the same
                    // authority as the builtins above, reached by the other door.
                    || is_ffi_extern_diagnostic(d)
                    || d.message.starts_with("raw pointer cast"))
        })
        .collect()
}

/// Whether a written type names a raw pointer (`*T` / `*mut T`) at any depth.
fn type_expr_has_pointer(t: &TypeExpr) -> bool {
    match t {
        TypeExpr::Pointer { .. } => true,
        TypeExpr::Generic { args, .. } => args.iter().any(type_expr_has_pointer),
        TypeExpr::Tuple { elements, .. } => elements.iter().any(type_expr_has_pointer),
        TypeExpr::Function { params, ret, .. } => {
            params.iter().any(type_expr_has_pointer) || type_expr_has_pointer(ret)
        }
        TypeExpr::Array { element: inner, .. }
        | TypeExpr::Optional { inner, .. }
        | TypeExpr::Reference { inner, .. }
        | TypeExpr::Shared { inner, .. }
        | TypeExpr::Weak { inner, .. } => type_expr_has_pointer(inner),
        _ => false,
    }
}

/// An E0506 "extern function `kryos_..` requires `ffi` capability" finding. A
/// non-`kryos_` extern is left to the type checker's E0508 ("arbitrary C FFI is
/// not implemented"), which is the more useful message and fires for every mode.
fn is_ffi_extern_diagnostic(d: &Diagnostic) -> bool {
    d.code.as_deref() == Some("E0506")
        && d.message.contains("extern function `kryos_")
        && d.message.contains("requires `ffi` capability")
}

/// The names `module` imports from `std::ffi` (`use std::ffi::{cstr, read_i8}`),
/// or all of its exports for a whole-module or glob import. A module alias
/// (`use std::ffi as f`) has no item list, so it takes the whole-module case.
fn std_ffi_names_imported_by(module: &Module) -> HashSet<String> {
    use crate::model::STD_FFI_EXPORTS;
    let mut out = HashSet::new();
    for d in &module.declarations {
        let Decl::Import { path, .. } = d else {
            continue;
        };
        let seg = &path.segments;
        if seg.len() < 2 || seg[0] != "std" || seg[1] != "ffi" {
            continue;
        }
        if seg.len() == 3 {
            // `use std::ffi::open`
            if STD_FFI_EXPORTS.contains(&seg[2].as_str()) {
                out.insert(seg[2].clone());
            }
        } else if path.items.is_empty() {
            out.extend(STD_FFI_EXPORTS.iter().map(|s| s.to_string()));
        } else {
            out.extend(
                path.items
                    .iter()
                    .filter(|i| STD_FFI_EXPORTS.contains(&i.as_str()))
                    .cloned(),
            );
        }
    }
    out
}

pub fn check_capabilities_mode(module: &Module, mode: CapabilityMode) -> Vec<Diagnostic> {
    let mut checker = CapabilityChecker::new(mode);
    checker.check_module(module);
    let mut diags = checker.diagnostics;
    attach_capability_fixes(module, &mut diags);
    diags
}

/// One dependency's capability ceiling (`[dependencies.caps]` in kryos.toml):
/// the most authority any code in `file_ids` may need.
#[derive(Debug, Clone)]
pub struct DepCeiling {
    /// The dependency kryos.toml gives the ceiling to.
    pub name: String,
    /// When the files belong to another package that only `name` imports
    /// (and so inherit its ceiling): that package's name, for the message.
    pub through: Option<String>,
    pub file_ids: HashSet<u32>,
    pub caps: CapabilitySet,
}

/// E0510 for every place a capped dependency needs more than its ceiling.
///
/// A second run of the checker, independent of the project's mode: every
/// function, method, trait method and actor declared in a capped file is
/// checked as if annotated `@capabilities(<ceiling>)` (its own annotation
/// must fit inside the ceiling), and the file's top-level `let` initializers
/// against the ceiling. Only errors inside capped files are reported; the
/// root program's diagnostics belong to the normal pass.
pub fn check_dependency_ceilings(module: &Module, ceilings: &[DepCeiling]) -> Vec<Diagnostic> {
    if ceilings.is_empty() {
        return Vec::new();
    }
    let owner = |file_id: u32| ceilings.iter().find(|c| c.file_ids.contains(&file_id));
    let mut out = Vec::new();
    let mut over = Vec::new();
    let mut capped = module.clone();
    impose_ceilings(&mut capped.declarations, &owner, &mut out, &mut over);
    let mut checker = CapabilityChecker::new(CapabilityMode::Inferred);
    for c in ceilings {
        for id in &c.file_ids {
            checker.file_ceilings.insert(*id, c.caps.clone());
        }
    }
    checker.check_module(&capped);
    for d in checker.diagnostics.into_iter().filter(|d| d.is_error()) {
        let capability_error = !d.missing_caps().is_empty()
            || d.code.as_deref().is_some_and(|c| ("E0501"..="E0507").contains(&c));
        let Some(at) = d.labels.iter().find(|l| l.is_primary).map(|l| l.span) else { continue };
        let (true, Some(c)) = (capability_error, owner(at.file_id)) else { continue };
        let missing = d.missing_caps().to_vec();
        // v1.6 D4: inside a function already reported for its annotation, a
        // body use of capabilities that annotation declared is the same
        // fault: show it on that diagnostic instead of a second E0510.
        let needs = CapabilitySet::from_annotations(&[Annotation {
            name: "capabilities".to_string(),
            args: missing.clone(),
            span: at,
            expr: None,
        }]);
        let same = over.iter().find(|o| {
            o.span.file_id == at.file_id
                && o.span.start <= at.start
                && at.end <= o.span.end
                && !missing.is_empty()
                && needs.is_subset_of(&o.declared)
        });
        if let Some(o) = same {
            out[o.diagnostic].labels.push(kryos_errors::Label {
                span: at,
                message: format!("used here: {}", missing.join(", ")),
                is_primary: false,
            });
            continue;
        }
        out.push(ceiling_diagnostic(c, d.message.clone(), d.labels.clone(), d.notes.clone(), missing));
    }
    out
}

/// A function or actor whose own `@capabilities` exceeded its ceiling, and
/// the index of the E0510 already reported for it.
struct OverAnnotated {
    span: Span,
    declared: CapabilitySet,
    diagnostic: usize,
}

fn cap_names(caps: &CapabilitySet) -> Vec<String> {
    let mut v: Vec<String> = caps.iter().map(|c| c.to_string()).collect();
    v.sort();
    v
}

fn ceiling_diagnostic(
    c: &DepCeiling,
    what: String,
    labels: Vec<kryos_errors::Label>,
    mut notes: Vec<String>,
    missing: Vec<String>,
) -> Diagnostic {
    // Annotating the dependency's function cannot help: the ceiling caps the
    // annotation too.
    notes.retain(|n| !n.contains("add `@capabilities"));
    notes.push(format!(
        "kryos.toml `[dependencies.caps]` allows `{}` only [{}]",
        c.name,
        cap_names(&c.caps).join(", ")
    ));
    let who = match &c.through {
        Some(pkg) => format!("`{pkg}`, imported through `{}`,", c.name),
        None => format!("`{}`", c.name),
    };
    let mut d = Diagnostic::error(format!("dependency {who} exceeds its capability ceiling: {what}"))
    .with_code(kryos_errors::codes::E0510)
    .with_caps(Vec::new(), missing);
    d.labels = labels;
    d.notes = notes;
    d.extra_mut().fixes.push(kryos_errors::Fix {
        message: format!(
            "do not edit the dependency: pin a version that fits, remove `{}`, or raise its ceiling in kryos.toml only if you trust the new authority",
            c.name
        ),
        span: None,
        replacement: None,
    });
    d
}

/// Give every function, method, trait method and actor of a capped file the
/// ceiling as its annotation. An own annotation beyond the ceiling is E0510
/// at the annotation and is replaced by the ceiling, so its body is still
/// held to the ceiling.
fn impose_ceilings<'c>(
    decls: &mut [Decl],
    owner: &dyn Fn(u32) -> Option<&'c DepCeiling>,
    out: &mut Vec<Diagnostic>,
    over: &mut Vec<OverAnnotated>,
) {
    for d in decls {
        let (annotations, span) = match d {
            Decl::Function { annotations, span, .. } | Decl::Actor { annotations, span, .. } => {
                (annotations, *span)
            }
            Decl::Impl { methods, .. } | Decl::Trait { methods, .. } => {
                impose_ceilings(methods, owner, out, over);
                continue;
            }
            _ => continue,
        };
        let Some(c) = owner(span.file_id) else { continue };
        let ceiling = Annotation {
            name: "capabilities".to_string(),
            args: cap_names(&c.caps),
            span,
            expr: None,
        };
        // Every `@capabilities` annotation counts: the checker unions them, so
        // comparing only the first let a second one carry the authority past
        // the ceiling.
        let own: Vec<&Annotation> = annotations.iter().filter(|a| a.name == "capabilities").collect();
        if own.is_empty() {
            annotations.push(ceiling);
            continue;
        }
        let declared = CapabilitySet::from_annotations(annotations);
        if !declared.is_subset_of(&c.caps) {
            let excess: Vec<String> =
                declared.excess_over(&c.caps).iter().map(|x| x.to_string()).collect();
            let args: Vec<String> = own.iter().flat_map(|a| a.args.iter().cloned()).collect();
            let at = own
                .iter()
                .find(|a| !CapabilitySet::from_annotations(std::slice::from_ref(*a)).is_subset_of(&c.caps))
                .map_or(own[0].span, |a| a.span);
            over.push(OverAnnotated { span, declared, diagnostic: out.len() });
            out.push(ceiling_diagnostic(
                c,
                format!("it declares `@capabilities({})`", args.join(", ")),
                vec![kryos_errors::Label {
                    span: at,
                    message: format!("declares {}", excess.join(", ")),
                    is_primary: true,
                }],
                Vec::new(),
                excess,
            ));
            annotations.retain(|a| a.name != "capabilities");
            annotations.push(ceiling);
        }
    }
}

/// A function or actor whose `@capabilities(..)` governs the code in `span`.
/// The checker unions every `@capabilities` on a declaration, so all of
/// them are kept (v1.6 D3); `others` are the spans of its other annotations.
struct CapOwner<'a> {
    span: Span,
    annotations: Vec<&'a Annotation>,
    others: Vec<Span>,
}

impl CapOwner<'_> {
    fn declared(&self) -> Vec<String> {
        self.annotations.iter().flat_map(|a| a.args.iter().cloned()).collect()
    }

    /// The span one rewrite may replace: from the first `@capabilities` to
    /// the last, or None when another annotation sits between them (the
    /// rewrite would delete it).
    fn annotation_range(&self) -> Option<Span> {
        let first = self.annotations.iter().map(|a| a.span).min_by_key(|s| s.start)?;
        let last = self.annotations.iter().map(|a| a.span).max_by_key(|s| s.end)?;
        let range = Span::new(first.file_id, first.start, last.end);
        let crosses = self.others.iter().any(|o| o.file_id == range.file_id && o.start < range.end && range.start < o.end);
        (!crosses).then_some(range)
    }
}

fn collect_cap_owners<'a>(decls: &'a [Decl], out: &mut Vec<CapOwner<'a>>) {
    for d in decls {
        match d {
            Decl::Function {
                annotations, span, ..
            }
            | Decl::Actor {
                annotations, span, ..
            } => out.push(CapOwner {
                span: *span,
                annotations: annotations.iter().filter(|a| a.name == "capabilities").collect(),
                others: annotations.iter().filter(|a| a.name != "capabilities").map(|a| a.span).collect(),
            }),
            // Not trait methods: the parser takes no annotation on them, so an
            // edit adding one would not parse. Their diagnostics get no fix.
            Decl::Impl { methods, .. } => collect_cap_owners(methods, out),
            _ => {}
        }
    }
}

/// For every diagnostic that names capabilities its site lacks
/// (`missing_caps`), record the set the enclosing function or actor must
/// declare (`caps`) and a fix that declares it. Diagnostics only gain data;
/// what is reported and rejected does not change.
fn attach_capability_fixes(module: &Module, diags: &mut [Diagnostic]) {
    let mut owners = Vec::new();
    collect_cap_owners(&module.declarations, &mut owners);
    // Pass 1: each diagnostic's innermost enclosing declaration, and the union
    // of what every diagnostic in that declaration lacks (v1.6 D3: one fix per
    // declaration, so applying any of them never conflicts with another).
    let site_owner = |d: &Diagnostic| -> Option<usize> {
        let at = d.labels.iter().find(|l| l.is_primary)?.span;
        owners
            .iter()
            .enumerate()
            .filter(|(_, o)| o.span.file_id == at.file_id && o.span.start <= at.start && at.end <= o.span.end)
            .min_by_key(|(_, o)| o.span.end - o.span.start)
            .map(|(i, _)| i)
    };
    let mut missing_by_owner: HashMap<usize, Vec<String>> = HashMap::new();
    for d in diags.iter().filter(|d| !d.missing_caps().is_empty()) {
        if d.missing_caps().iter().any(|c| c == "all") {
            continue;
        }
        if let Some(i) = site_owner(d) {
            missing_by_owner.entry(i).or_default().extend(d.missing_caps().iter().cloned());
        }
    }
    for d in diags.iter_mut().filter(|d| !d.missing_caps().is_empty()) {
        if d.missing_caps().iter().any(|c| c == "all") {
            // A function value of unproven authority: declaring `all` is never
            // the advice, so there is no set to infer and no edit.
            d.extra_mut().fixes.push(kryos_errors::Fix {
                message: "the authority of this function value is unknown: call the function by name, or declare the capabilities it carries".to_string(),
                span: None,
                replacement: None,
            });
            continue;
        }
        if !d.labels.iter().any(|l| l.is_primary) {
            d.extra_mut().caps = d.missing_caps().to_vec();
            continue;
        }
        let owner_ix = site_owner(d);
        let owner = owner_ix.map(|i| &owners[i]);
        let declared = owner.map(|o| o.declared()).unwrap_or_default();
        let lacking: &[String] = match owner_ix {
            Some(i) => &missing_by_owner[&i],
            None => d.missing_caps(),
        };
        let mut caps: Vec<String> = declared.iter().chain(lacking).cloned().collect();
        caps.sort();
        caps.dedup();
        d.extra_mut().caps = caps.clone();
        let Some(owner) = owner else { continue };
        let list = caps.join(", ");
        if d.missing_caps().iter().all(|c| declared.contains(c)) {
            // Already declared (e.g. the site is inside `deny!(..)`): an edit
            // would rewrite the annotation to itself.
            d.extra_mut().fixes.push(kryos_errors::Fix {
                message: format!("`@capabilities({list})` is already declared; the site is inside a `deny!(..)` block or a narrower scope that withholds it"),
                span: None,
                replacement: None,
            });
            continue;
        }
        let edit = if owner.annotations.is_empty() {
            Some((
                format!("add `@capabilities({list})` to the enclosing declaration"),
                Span::new(owner.span.file_id, owner.span.start, owner.span.start),
                format!("@capabilities({list}) "),
            ))
        } else {
            owner.annotation_range().map(|range| {
                (format!("change the annotation to `@capabilities({list})`"), range, format!("@capabilities({list})"))
            })
        };
        d.extra_mut().fixes.push(match edit {
            Some((message, span, replacement)) => kryos_errors::Fix {
                message,
                span: Some(span),
                replacement: Some(replacement),
            },
            None => kryos_errors::Fix {
                message: format!(
                    "declare `@capabilities({list})` as one annotation (another annotation sits between the current ones, so no edit is offered)"
                ),
                span: None,
                replacement: None,
            },
        });
    }
}

/// What the checker charges a CALLER for each top-level function of `module`
/// after a full check in `mode`: `(name, annotated, caps)`, sorted by name. An
/// annotated function's `caps` is its declared ceiling; an unannotated one's is
/// the set inferred from its body and callees (`Inferred` mode only; empty in
/// the other two). For audits and tooling: `tests/stdlib_authority.rs` uses it
/// to prove that no stdlib function exercises authority without declaring it.
#[doc(hidden)]
pub fn effective_function_capabilities(
    module: &Module,
    mode: CapabilityMode,
) -> Vec<(String, bool, CapabilitySet)> {
    let mut checker = CapabilityChecker::new(mode);
    checker.check_module(module);
    let mut out: Vec<(String, bool, CapabilitySet)> = module
        .declarations
        .iter()
        .filter_map(|d| match d {
            Decl::Function {
                name, annotations, ..
            } => Some((
                name.clone(),
                CapabilityChecker::has_capabilities_annotation(annotations),
                checker
                    .fn_capabilities
                    .get(name)
                    .cloned()
                    .unwrap_or_else(CapabilitySet::empty),
            )),
            _ => None,
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The name [`effective_capabilities_in_file`] reports a file's top-level
/// initializers under.
const INIT_ENTRY: &str = "<init>";

/// A gated call site inside one reported declaration: the builtin, extern or
/// qualified path it names (or a trusted function that exercises authority),
/// the capabilities that call demands, and its first argument when that is a
/// string literal (`env_get("AWS_SECRET_ACCESS_KEY")`). Unless that literal
/// is the only argument, `arg_span` covers all the arguments so a manifest
/// can record (and a diff compare) their source text; a raw pointer cast
/// (`as *T`) records its operand there.
#[derive(Debug, Clone, PartialEq)]
pub struct Sink {
    pub callee: String,
    pub caps: CapabilitySet,
    pub arg: Option<String>,
    pub arg_span: Option<Span>,
    pub span: Span,
}

/// The entry a gated call no reported declaration's range holds is reported
/// under, so a manifest never drops a sink.
pub const MODULE_ENTRY: &str = "<module>";

/// One entry of [`file_capability_report`]: a declaration's name (as
/// [`effective_capabilities_in_file`] spells it), whether it carries
/// `@capabilities`, its effective set, and the gated call sites in its body
/// (closures included), in source order.
#[derive(Debug, Clone, PartialEq)]
pub struct FnReport {
    pub name: String,
    pub annotated: bool,
    pub caps: CapabilitySet,
    pub sinks: Vec<Sink>,
}

#[derive(Debug, Clone)]
enum SinkKind {
    /// A builtin, extern or qualified path: these capabilities, always.
    Gated(CapabilitySet),
    /// A call into a function charged under this `fn_capabilities` key: a
    /// sink only when the function is declared in a trusted file and its set
    /// is not empty.
    Callee(String),
}

#[derive(Debug, Clone)]
struct SinkSite {
    callee: String,
    kind: SinkKind,
    arg: Option<String>,
    arg_span: Option<Span>,
    span: Span,
}

fn literal_first_arg(args: &[Expr]) -> Option<String> {
    match args.first() {
        Some(Expr::StringLiteral { value, .. }) => Some(value.clone()),
        _ => None,
    }
}

/// The span of every argument, unless the call's only argument is a string
/// literal (already recorded as `arg`): a later argument can change what a
/// sink does as much as the first (`file_write("p", data)`).
fn args_span(args: &[Expr]) -> Option<Span> {
    match args {
        [] | [Expr::StringLiteral { .. }] => None,
        [first, .., last] => {
            let (a, b) = (first.span(), last.span());
            Some(if a.file_id == b.file_id { Span { file_id: a.file_id, start: a.start, end: b.end } } else { a })
        }
        [only] => Some(only.span()),
    }
}

fn span_contains(outer: &Span, inner: &Span) -> bool {
    outer.file_id == inner.file_id && outer.start <= inner.start && inner.end <= outer.end
}

/// Like [`effective_function_capabilities`], restricted to what source file
/// `file_id` of a merged module (imports included) declares, so a
/// dependency's set is computed with its callees in view: functions, impl
/// methods (`Target::method`, charged their per-owner set), trait default
/// methods (`Trait::method`), actor handlers (`Actor::handler`, the actor's
/// declared set) and the file's top-level `let` initializers together
/// (`<init>`, what they reach when the program starts).
#[doc(hidden)]
pub fn effective_capabilities_in_file(
    module: &Module,
    mode: CapabilityMode,
    file_id: u32,
) -> Vec<(String, bool, CapabilitySet)> {
    file_capability_report(module, mode, file_id)
        .into_iter()
        .map(|r| (r.name, r.annotated, r.caps))
        .collect()
}

/// [`effective_capabilities_in_file`] with each declaration's gated call
/// sites. A call is a sink when it names a capability-gated builtin, an
/// extern or a gated qualified path, or when it calls (or takes as a value) a
/// function declared in ANOTHER file - the stdlib, a dependency or another
/// module of the program - whose effective set is not empty, so authority a
/// dependency gains shows in every file that reaches it. A call into a helper
/// of the same file is not a sink: the helper's own sinks are reported where
/// it is declared. A sink inside a closure belongs to the declaration that
/// contains the closure.
#[doc(hidden)]
pub fn file_capability_report(
    module: &Module,
    mode: CapabilityMode,
    file_id: u32,
) -> Vec<FnReport> {
    // The initializers, as the body of one unannotated function, so the
    // checker infers their set like any helper's.
    let mut init_spans: Vec<Span> = Vec::new();
    let inits: Vec<Stmt> = module
        .declarations
        .iter()
        .filter_map(|d| match d {
            Decl::Const { value, span, .. } if span.file_id == file_id => {
                init_spans.push(*span);
                Some(Stmt::Expr {
                    expr: (**value).clone(),
                    span: *span,
                })
            }
            _ => None,
        })
        .collect();
    let mut probe;
    let module = if inits.is_empty() {
        module
    } else {
        probe = module.clone();
        let span = Span { file_id, start: 0, end: 0 };
        probe.declarations.push(Decl::Function {
            name: INIT_ENTRY.to_string(),
            generics: Vec::new(),
            params: Vec::new(),
            ret_ty: None,
            body: Some(kryos_ast::Block { stmts: inits, span }),
            public: false,
            is_async: false,
            annotations: Vec::new(),
            doc_comments: Vec::new(),
            span,
        });
        &probe
    };
    let mut checker = CapabilityChecker::new(mode);
    checker.check_module(module);
    let charged = |key: &str, bare: &str| {
        checker
            .fn_capabilities
            .get(key)
            .or_else(|| checker.fn_capabilities.get(bare))
            .cloned()
            .unwrap_or_else(CapabilitySet::empty)
    };
    // Each entry with the source ranges whose call sites it owns.
    let mut entries: Vec<(FnReport, Vec<Span>)> = Vec::new();
    let entry = |name: String, annotated: bool, caps: CapabilitySet| FnReport {
        name,
        annotated,
        caps,
        sinks: Vec::new(),
    };
    // Which files declare each `fn_capabilities` key, to tell a call into
    // another file from a call into a helper of this one.
    let mut declared_in: HashMap<String, Vec<u32>> = HashMap::new();
    let mut declare = |key: String, file: u32| declared_in.entry(key).or_default().push(file);
    for decl in &module.declarations {
        match decl {
            Decl::Function { name, span, .. } => declare(name.clone(), span.file_id),
            Decl::Impl { target, generics, methods, span, .. } => {
                let owners = checker.impl_method_ctx(target, generics).qowners;
                for m in methods {
                    if let Decl::Function { name, .. } = m {
                        declare(name.clone(), span.file_id);
                        for o in &owners {
                            declare(CapabilityChecker::qkey(o, name), span.file_id);
                        }
                    }
                }
            }
            Decl::Trait { methods, span, .. } => {
                for m in methods {
                    if let Decl::Function { name, body: Some(_), .. } = m {
                        declare(name.clone(), span.file_id);
                    }
                }
            }
            _ => {}
        }
        if decl.span().file_id != file_id {
            continue;
        }
        match decl {
            Decl::Function {
                name,
                annotations,
                span,
                ..
            } if name != INIT_ENTRY => entries.push((
                entry(
                    // A free function the resolver renamed (a source name of
                    // that shape is E0509) is reported by its source name.
                    name.strip_prefix(kryos_errors::SHADOW_PREFIX).unwrap_or(name).to_string(),
                    CapabilityChecker::has_capabilities_annotation(annotations),
                    charged(name, name),
                ),
                vec![*span],
            )),
            Decl::Function { name, .. } => entries.push((
                entry(name.clone(), false, charged(name, name)),
                init_spans.clone(),
            )),
            Decl::Impl {
                target,
                generics,
                methods,
                ..
            } => {
                let owners = checker.impl_method_ctx(target, generics).qowners;
                for m in methods {
                    if let Decl::Function {
                        name, annotations, span, ..
                    } = m
                    {
                        let key = owners
                            .first()
                            .map(|o| CapabilityChecker::qkey(o, name))
                            .unwrap_or_else(|| name.clone());
                        entries.push((
                            entry(
                                format!("{target}::{name}"),
                                CapabilityChecker::has_capabilities_annotation(annotations),
                                charged(&key, name),
                            ),
                            vec![*span],
                        ));
                    }
                }
            }
            Decl::Trait { name: tr, methods, .. } => {
                for m in methods {
                    if let Decl::Function { name, annotations, body: Some(_), span, .. } = m {
                        entries.push((
                            entry(
                                format!("{tr}::{name}"),
                                CapabilityChecker::has_capabilities_annotation(annotations),
                                charged(name, name),
                            ),
                            vec![*span],
                        ));
                    }
                }
            }
            Decl::Actor { name: actor, handlers, annotations, .. } => {
                let caps = CapabilitySet::from_annotations(annotations);
                for h in handlers {
                    entries.push((
                        entry(
                            format!("{actor}::{}", h.name),
                            CapabilityChecker::has_capabilities_annotation(annotations),
                            caps.clone(),
                        ),
                        vec![h.span],
                    ));
                }
            }
            _ => {}
        }
    }
    // The walk can visit a call more than once (the fixpoint, a body both as
    // a declaration and as `<init>`): one sink per call site.
    let mut seen: HashSet<(u32, u32, u32, String)> = HashSet::new();
    let mut module_sinks: Vec<Sink> = Vec::new();
    // Free functions the resolver renamed because they are named like a
    // builtin (only the resolver can mint such a top-level name: E0509).
    let renamed: HashSet<&str> = module
        .declarations
        .iter()
        .filter_map(|d| match d {
            Decl::Function { name, .. } if name.starts_with(kryos_errors::SHADOW_PREFIX) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    for site in &checker.sink_sites {
        if site.span.file_id != file_id {
            continue;
        }
        let caps = match &site.kind {
            SinkKind::Gated(caps) => caps.clone(),
            SinkKind::Callee(key) => {
                let elsewhere = declared_in
                    .get(key)
                    .is_some_and(|files| files.iter().any(|f| *f != file_id));
                if !elsewhere {
                    continue;
                }
                let caps = charged(key, &site.callee);
                if caps.is_empty() {
                    continue;
                }
                caps
            }
        };
        // The innermost declaration whose range holds the call.
        let owner = entries
            .iter_mut()
            .filter(|(_, ranges)| ranges.iter().any(|r| span_contains(r, &site.span)))
            .min_by_key(|(_, ranges)| {
                ranges
                    .iter()
                    .filter(|r| span_contains(r, &site.span))
                    .map(|r| r.end - r.start)
                    .min()
                    .unwrap_or(u32::MAX)
            });
        let span = site.span;
        if !seen.insert((span.file_id, span.start, span.end, site.callee.clone())) {
            continue;
        }
        // A program function named like a builtin is renamed before checking;
        // the program calls it by its own name, marked so it never reads as
        // the builtin of that name.
        let callee = match site.callee.strip_prefix(kryos_errors::SHADOW_PREFIX) {
            Some(source) if renamed.contains(site.callee.as_str()) => format!("{source} (program fn)"),
            _ => site.callee.clone(),
        };
        let sink = Sink {
            callee,
            caps,
            arg: site.arg.clone(),
            arg_span: site.arg_span,
            span,
        };
        match owner {
            Some((report, _)) => report.sinks.push(sink),
            // No declaration holds the call: keep it under the module, never
            // drop it (a security review tool fails closed).
            None => module_sinks.push(sink),
        }
    }
    if !module_sinks.is_empty() {
        let caps = module_sinks
            .iter()
            .fold(CapabilitySet::empty(), |acc, s| acc.union(&s.caps));
        let mut r = entry(MODULE_ENTRY.to_string(), false, caps);
        r.sinks = module_sinks;
        entries.push((r, Vec::new()));
    }
    let mut out: Vec<FnReport> = entries
        .into_iter()
        .map(|(mut r, _)| {
            r.sinks.sort_by_key(|s| (s.span.start, s.span.end));
            r
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Run the capability checking pass over a module.
///
/// Back-compat shim over [`check_capabilities_mode`]: `strict == true` maps to
/// [`CapabilityMode::Strict`], `false` to [`CapabilityMode::Permissive`]. New
/// callers should use `check_capabilities_mode` directly to opt into
/// [`CapabilityMode::Inferred`].
pub fn check_capabilities(module: &Module, strict: bool) -> Vec<Diagnostic> {
    let mode = if strict {
        CapabilityMode::Strict
    } else {
        CapabilityMode::Permissive
    };
    check_capabilities_mode(module, mode)
}

/// The statically-resolved authority carried by a first-class FUNCTION VALUE
/// (a closure literal, a named-function reference, or the result of a call
/// to a function that returns one) at the point it flows into a call that
/// invokes it.
///
/// This is the mechanism that closes the closure/fn-value capability escape
/// (`tests/security/cap_escape_closure_launder.kry`): `fn_capabilities` is
/// keyed by NAME and only ever answers "what does calling this NAMED
/// function require", which says nothing about calling a VALUE flowing
/// through a local/parameter binding. `ClosureCapsResult` tracks that value's
/// own intrinsic requirement (or the fact that it depends on a parameter of
/// the function currently being analyzed, or that it cannot be resolved at
/// all) so a call through an fn-typed PARAMETER can be attributed to the
/// actual closure supplied at each call site, not blanket-denied (which
/// cascades through every `std::iter` HOF) or silently ignored (the escape).
#[derive(Debug, Clone, PartialEq)]
enum ClosureCapsResult {
    /// The value's exact required capability set is known statically.
    Known(CapabilitySet),
    /// The value IS one of the current function's own fn-typed parameters
    /// (or resolves transitively to one) - its real requirement depends on
    /// whatever the CALLER of the current function supplies, so it must not
    /// be charged to the current function itself; `hot_params` propagation
    /// defers the charge to the current function's own call sites instead.
    DependsOnParam(String),
    /// The value's provenance cannot be traced statically (read out of an
    /// array/map/struct field, chosen by a runtime condition, received via
    /// an actor message with no resolvable origin, ...). Sound handling is
    /// the same stance documented for the raw-memory escape: if the checker
    /// cannot prove what a callback does, require the caller to hold `all`.
    Unknown,
}

/// One step of a field/index access chain rooted at a parameter, used to
/// close the CONTAINER residual of the closure-laundering fix (a closure
/// stored in a struct field / array element / map value, read back out and
/// invoked by code that never held the capability it carries - see LEDGER
/// item 1). `Field(name)` is a precise, per-name struct field access
/// (`reg.reader`); `Index` is an array-element or map-value access, which is
/// deliberately name/index-INSENSITIVE (arrays and maps have no static
/// per-slot tracking, so a path ending in `Index` matches ANY element/value
/// written into that container - conservative, matching the same stance
/// `ClosureCapsResult::Unknown` already documents for other unresolvable
/// shapes).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PathStep {
    Field(String),
    Index,
}

/// Which kind of declaration owns a parameter (see [`DenyCallbackDecl`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeclKind {
    /// A free function.
    Free,
    /// An `impl` or `trait` method.
    Method,
    /// An actor message handler.
    Handler,
}

/// How a call site names its callee (see `check_deny_callback_args`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallForm {
    /// `f(args)`
    Bare,
    /// `receiver.f(args)`
    Method,
    /// `Type::f(args)` or `module::f(args)`
    Static,
}

/// LEDGER ASSAULT-F6. Where a function or method is declared, as far as
/// receiver-directed method resolution needs to know it.
#[derive(Debug, Clone, Default)]
struct MethodCtx {
    /// `Self` inside an `impl` of a declared struct/enum. `None` for a free
    /// function, a trait body, and an impl whose target is anything else (a
    /// primitive, a generic parameter, a type alias, a trait).
    self_owner: Option<String>,
    /// The generic parameter names of the enclosing `impl` / `trait`.
    generics: Vec<String>,
    /// The declared types whose `(owner, method)` entry this declaration's
    /// capability set feeds: the impl target for an impl method, every
    /// implementor of the trait for a trait method (a default body or an
    /// annotated declaration), nothing for a free function.
    qowners: Vec<String>,
}

/// One function or method that has a body, with the context it was declared in.
struct FnEntry<'a> {
    name: String,
    annotated: bool,
    body: &'a kryos_ast::Block,
    params: &'a [Param],
    fn_generics: &'a [kryos_ast::GenericParam],
    ctx: MethodCtx,
}

/// LEDGER ASSAULT-F2. One declaration with a callback parameter that it
/// invokes inside a `deny!` block: a parameter used ONLY as the callee of a
/// direct call (`cb(x)`), with at least one such call inside a `deny!`.
///
/// For such a parameter the call inside the block is not charged `all` (the
/// rule of invariant 2, which no argument can satisfy); the denial is enforced
/// at every call site instead, where the argument is in view
/// (`check_deny_callback_args`).
#[derive(Debug, Clone)]
struct DenyCallbackDecl {
    kind: DeclKind,
    /// The declaration's own `params` start with a `self` receiver.
    has_self: bool,
    /// `(index in the declaration's own params, parameter name, the
    /// capabilities named by every `deny!` block around a call of it, the
    /// parameter's default value)`. A call that leaves the argument out gets the
    /// default, which is judged like an argument.
    params: Vec<(usize, String, CapabilitySet, Option<Expr>)>,
}

/// LEDGER ASSAULT-F1. A fn-typed message parameter that an actor handler
/// stores into a fn-typed state field which the actor also invokes
/// (`self.f = p` in one handler, `self.f()` in another).
///
/// The invocation is charged the actor's declared ceiling instead of `all`,
/// and every closure handed to such a parameter must therefore stay inside
/// that ceiling (`check_stored_fn_param_args`).
#[derive(Debug, Clone)]
struct StoredFnParam {
    actor: String,
    field: String,
    /// The handler's own `params` start with a `self` receiver.
    has_self: bool,
    /// Index of the parameter in the handler's own `params`.
    idx: usize,
    param: String,
    /// The actor's declared capabilities (empty when it declares none).
    ceiling: CapabilitySet,
}

/// The `deny!` blocks lexically enclosing a node of the AST, outermost first:
/// each entry is the (recognised) capabilities one block names. Maintained by
/// the `walk_*_deep` helpers below.
type DenyStack = Vec<Vec<Capability>>;

/// Visit every statement and every expression reachable from `block`, entering
/// nested blocks, lambda bodies, match and select arms, spawn bodies and
/// `deny!` bodies. `on_stmt` / `on_expr` see a node BEFORE its children, with
/// the `deny!` blocks that enclose it.
///
/// The `walk_*_deep` functions are written as EXHAUSTIVE matches with no
/// wildcard arm on purpose: the structural analyses built on them
/// (`analyze_deny_callbacks`, `compute_actor_delegated_fields`) conclude
/// "nothing else mentions this name" from having seen every node, so a new AST
/// variant must fail the build here rather than be skipped silently.
fn walk_block_deep(
    block: &kryos_ast::Block,
    deny: &mut DenyStack,
    on_stmt: &mut dyn FnMut(&Stmt, &DenyStack),
    on_expr: &mut dyn FnMut(&Expr, &DenyStack),
) {
    for stmt in &block.stmts {
        walk_stmt_deep(stmt, deny, on_stmt, on_expr);
    }
}

fn walk_pattern_deep(
    pat: &kryos_ast::Pattern,
    deny: &mut DenyStack,
    on_stmt: &mut dyn FnMut(&Stmt, &DenyStack),
    on_expr: &mut dyn FnMut(&Expr, &DenyStack),
) {
    use kryos_ast::Pattern;
    match pat {
        Pattern::Wildcard { .. } | Pattern::Ident { .. } => {}
        Pattern::Literal { expr, .. } => walk_expr_deep(expr, deny, on_stmt, on_expr),
        Pattern::Tuple { elements, .. } => {
            for p in elements {
                walk_pattern_deep(p, deny, on_stmt, on_expr);
            }
        }
        Pattern::Struct { fields, .. } => {
            for (_, p) in fields {
                walk_pattern_deep(p, deny, on_stmt, on_expr);
            }
        }
        Pattern::Enum { fields, .. } => {
            for p in fields {
                walk_pattern_deep(p, deny, on_stmt, on_expr);
            }
        }
        Pattern::Or { patterns, .. } => {
            for p in patterns {
                walk_pattern_deep(p, deny, on_stmt, on_expr);
            }
        }
    }
}

fn walk_stmt_deep(
    stmt: &Stmt,
    deny: &mut DenyStack,
    on_stmt: &mut dyn FnMut(&Stmt, &DenyStack),
    on_expr: &mut dyn FnMut(&Expr, &DenyStack),
) {
    on_stmt(stmt, deny);
    match stmt {
        Stmt::Let { value, pattern, .. } => {
            if let Some(e) = value {
                walk_expr_deep(e, deny, on_stmt, on_expr);
            }
            if let Some(p) = pattern {
                walk_pattern_deep(p, deny, on_stmt, on_expr);
            }
        }
        Stmt::Assign { target, value, .. } => {
            walk_expr_deep(target, deny, on_stmt, on_expr);
            walk_expr_deep(value, deny, on_stmt, on_expr);
        }
        Stmt::Return { value, .. } => {
            if let Some(e) = value {
                walk_expr_deep(e, deny, on_stmt, on_expr);
            }
        }
        Stmt::If {
            condition,
            then_block,
            elif_clauses,
            else_block,
            ..
        } => {
            walk_expr_deep(condition, deny, on_stmt, on_expr);
            walk_block_deep(then_block, deny, on_stmt, on_expr);
            for (c, b) in elif_clauses {
                walk_expr_deep(c, deny, on_stmt, on_expr);
                walk_block_deep(b, deny, on_stmt, on_expr);
            }
            if let Some(b) = else_block {
                walk_block_deep(b, deny, on_stmt, on_expr);
            }
        }
        Stmt::For {
            pattern,
            iterable,
            body,
            ..
        } => {
            walk_pattern_deep(pattern, deny, on_stmt, on_expr);
            walk_expr_deep(iterable, deny, on_stmt, on_expr);
            walk_block_deep(body, deny, on_stmt, on_expr);
        }
        Stmt::While { condition, body, .. } => {
            walk_expr_deep(condition, deny, on_stmt, on_expr);
            walk_block_deep(body, deny, on_stmt, on_expr);
        }
        Stmt::Break { .. } | Stmt::Continue { .. } => {}
        Stmt::Expr { expr, .. } | Stmt::Spawn { expr, .. } | Stmt::Throw { expr, .. } => {
            walk_expr_deep(expr, deny, on_stmt, on_expr);
        }
        Stmt::Select {
            branches, timeout, ..
        } => {
            for branch in branches {
                walk_expr_deep(&branch.channel, deny, on_stmt, on_expr);
                walk_block_deep(&branch.body, deny, on_stmt, on_expr);
            }
            if let Some(t) = timeout {
                walk_expr_deep(&t.duration_ms, deny, on_stmt, on_expr);
                walk_block_deep(&t.body, deny, on_stmt, on_expr);
            }
        }
        Stmt::TryCatch {
            try_block,
            catch_block,
            ..
        } => {
            walk_block_deep(try_block, deny, on_stmt, on_expr);
            walk_block_deep(catch_block, deny, on_stmt, on_expr);
        }
        Stmt::DenyBlock { denied, body, .. } => {
            deny.push(denied.iter().filter_map(|s| Capability::from_str(s)).collect());
            walk_block_deep(body, deny, on_stmt, on_expr);
            deny.pop();
        }
    }
}

fn walk_expr_deep(
    expr: &Expr,
    deny: &mut DenyStack,
    on_stmt: &mut dyn FnMut(&Stmt, &DenyStack),
    on_expr: &mut dyn FnMut(&Expr, &DenyStack),
) {
    on_expr(expr, deny);
    match expr {
        Expr::IntLiteral { .. }
        | Expr::FloatLiteral { .. }
        | Expr::StringLiteral { .. }
        | Expr::CharLiteral { .. }
        | Expr::BoolLiteral { .. }
        | Expr::NoneLiteral { .. }
        | Expr::Identifier { .. } => {}
        Expr::InterpolatedString { parts, .. } => {
            for part in parts {
                if let kryos_ast::StringPart::Expr(e) = part {
                    walk_expr_deep(e, deny, on_stmt, on_expr);
                }
            }
        }
        Expr::FieldAccess { object, .. } => walk_expr_deep(object, deny, on_stmt, on_expr),
        Expr::IndexAccess { object, index, .. } => {
            walk_expr_deep(object, deny, on_stmt, on_expr);
            walk_expr_deep(index, deny, on_stmt, on_expr);
        }
        Expr::BinaryOp { left, right, .. } | Expr::PipeExpr { left, right, .. } => {
            walk_expr_deep(left, deny, on_stmt, on_expr);
            walk_expr_deep(right, deny, on_stmt, on_expr);
        }
        Expr::UnaryOp { operand, .. } => walk_expr_deep(operand, deny, on_stmt, on_expr),
        Expr::FnCall { callee, args, .. } => {
            walk_expr_deep(callee, deny, on_stmt, on_expr);
            for a in args {
                walk_expr_deep(a, deny, on_stmt, on_expr);
            }
        }
        Expr::MethodCall { object, args, .. } => {
            walk_expr_deep(object, deny, on_stmt, on_expr);
            for a in args {
                walk_expr_deep(a, deny, on_stmt, on_expr);
            }
        }
        Expr::StaticMethodCall { args, .. } => {
            for a in args {
                walk_expr_deep(a, deny, on_stmt, on_expr);
            }
        }
        Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
            for e in elements {
                walk_expr_deep(e, deny, on_stmt, on_expr);
            }
        }
        Expr::MapLiteral { entries, .. } => {
            for (k, v) in entries {
                walk_expr_deep(k, deny, on_stmt, on_expr);
                walk_expr_deep(v, deny, on_stmt, on_expr);
            }
        }
        Expr::StructLiteral { fields, .. } => {
            for (_, e) in fields {
                walk_expr_deep(e, deny, on_stmt, on_expr);
            }
        }
        Expr::Lambda { params, body, .. } => {
            for p in params {
                if let Some(d) = &p.default {
                    walk_expr_deep(d, deny, on_stmt, on_expr);
                }
            }
            walk_expr_deep(body, deny, on_stmt, on_expr);
        }
        Expr::IfExpr {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            walk_expr_deep(condition, deny, on_stmt, on_expr);
            walk_block_deep(then_branch, deny, on_stmt, on_expr);
            if let Some(b) = else_branch {
                walk_block_deep(b, deny, on_stmt, on_expr);
            }
        }
        Expr::MatchExpr { subject, arms, .. } => {
            walk_expr_deep(subject, deny, on_stmt, on_expr);
            for arm in arms {
                walk_pattern_deep(&arm.pattern, deny, on_stmt, on_expr);
                if let Some(g) = &arm.guard {
                    walk_expr_deep(g, deny, on_stmt, on_expr);
                }
                walk_expr_deep(&arm.body, deny, on_stmt, on_expr);
            }
        }
        Expr::RangeExpr { start, end, .. } => {
            if let Some(s) = start {
                walk_expr_deep(s, deny, on_stmt, on_expr);
            }
            if let Some(e) = end {
                walk_expr_deep(e, deny, on_stmt, on_expr);
            }
        }
        Expr::Borrow { inner, .. }
        | Expr::Deref { inner, .. }
        | Expr::SharedExpr { inner, .. }
        | Expr::MoveExpr { inner, .. }
        | Expr::WeakExpr { inner, .. } => walk_expr_deep(inner, deny, on_stmt, on_expr),
        Expr::ComptimeBlock { body, .. }
        | Expr::QuantumBlock { body, .. }
        | Expr::UnsafeBlock { body, .. } => walk_block_deep(body, deny, on_stmt, on_expr),
        Expr::Cast { expr: inner, .. } => walk_expr_deep(inner, deny, on_stmt, on_expr),
        Expr::Block { block, .. } => walk_block_deep(block, deny, on_stmt, on_expr),
        Expr::Await { value, .. } => walk_expr_deep(value, deny, on_stmt, on_expr),
    }
}

/// LEDGER ASSAULT-F2. The fn-typed parameters of one declaration that are used
/// ONLY as the callee of a direct call (`cb(x)`), with at least one such call
/// inside a `deny!` block: `(index in `params`, name, the capabilities named by
/// every `deny!` block that encloses a call of it)`.
///
/// "Used only as a callee" is counted over every node of the body (the walker
/// is exhaustive): an `Identifier` that names the parameter anywhere else (an
/// argument, a `let` initializer, an alias, a field of a literal, an
/// interpolation, a pipe operand) disqualifies it, so no alias or forwarding
/// the checker resolves by other means can reach the relaxation in
/// `deferred_own_param_caps`.
fn analyze_deny_callbacks(
    params: &[Param],
    body: &kryos_ast::Block,
) -> Vec<(usize, String, CapabilitySet)> {
    let mut candidates: HashMap<&str, usize> = HashMap::new();
    for (i, p) in params.iter().enumerate() {
        if p.name != "self" && matches!(&p.ty, Some(TypeExpr::Function { .. })) {
            candidates.insert(p.name.as_str(), i);
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let mut mentions: HashMap<String, usize> = HashMap::new();
    let mut calls: HashMap<String, usize> = HashMap::new();
    let mut denied: HashMap<String, Vec<Capability>> = HashMap::new();
    let mut under_deny: HashSet<String> = HashSet::new();
    walk_block_deep(
        body,
        &mut Vec::new(),
        &mut |_, _| {},
        &mut |e, deny| match e {
            Expr::Identifier { name, .. } if candidates.contains_key(name.as_str()) => {
                *mentions.entry(name.clone()).or_insert(0) += 1;
            }
            Expr::FnCall { callee, .. } => {
                if let Expr::Identifier { name, .. } = callee.as_ref() {
                    if candidates.contains_key(name.as_str()) {
                        *calls.entry(name.clone()).or_insert(0) += 1;
                        if !deny.is_empty() {
                            under_deny.insert(name.clone());
                            denied
                                .entry(name.clone())
                                .or_default()
                                .extend(deny.iter().flatten().copied());
                        }
                    }
                }
            }
            _ => {}
        },
    );
    let mut out = Vec::new();
    for (name, idx) in candidates {
        let m = mentions.get(name).copied().unwrap_or(0);
        let c = calls.get(name).copied().unwrap_or(0);
        if c > 0 && m == c && under_deny.contains(name) {
            let mut set = CapabilitySet::empty();
            for cap in denied.get(name).into_iter().flatten() {
                set.insert(*cap);
            }
            out.push((idx, name.to_string(), set));
        }
    }
    out.sort_by_key(|(i, _, _)| *i);
    out
}

/// `analyze_deny_callbacks`'s result with each parameter's default value.
fn with_defaults(
    params: &[Param],
    found: Vec<(usize, String, CapabilitySet)>,
) -> Vec<(usize, String, CapabilitySet, Option<Expr>)> {
    found
        .into_iter()
        .map(|(i, n, d)| {
            let default = params.get(i).and_then(|p| p.default.as_deref().cloned());
            (i, n, d, default)
        })
        .collect()
}

/// One assignment found by `scan_body_writes`.
struct WriteInfo {
    /// Every field name that appears anywhere in the assignment target.
    fields: Vec<String>,
    /// Every bare identifier that appears anywhere in the assignment target.
    idents: Vec<String>,
    /// `Some(f)` when the target is exactly `self.f`.
    self_field: Option<String>,
    /// The operator is plain `=`.
    plain_assign: bool,
    /// `Some(p)` when the assigned value is the bare identifier `p`.
    value_ident: Option<String>,
}

/// What `scan_body_writes` found in one body.
struct BodyScan {
    /// Every assignment.
    writes: Vec<WriteInfo>,
    /// Every field or identifier that sits under a `&mut` borrow (a write
    /// through the borrow would not show up as an assignment to the field).
    borrowed: Vec<String>,
    /// Every name the body (re)binds anywhere: `let` names and patterns, `for`
    /// patterns, `catch` names, `select` binders, lambda parameters, `match`
    /// patterns, the bare target of an assignment. A parameter whose name is in
    /// this set may not be the value the body means by that name.
    binders: HashSet<String>,
}

/// Every assignment, `&mut` borrow and binder in `block`. Used by
/// `compute_actor_delegated_fields`.
fn scan_body_writes(block: &kryos_ast::Block) -> BodyScan {
    let mut writes: Vec<WriteInfo> = Vec::new();
    let mut borrowed: Vec<String> = Vec::new();
    let mut binders_stmt: HashSet<String> = HashSet::new();
    let mut binders_expr: HashSet<String> = HashSet::new();
    walk_block_deep(
        block,
        &mut Vec::new(),
        &mut |s, _| match s {
            Stmt::Assign {
                target, op, value, ..
            } => {
                let mut fields = Vec::new();
                let mut idents = Vec::new();
                walk_expr_deep(
                    target,
                    &mut Vec::new(),
                    &mut |_, _| {},
                    &mut |e, _| match e {
                        Expr::FieldAccess { field, .. } => fields.push(field.clone()),
                        Expr::Identifier { name, .. } => idents.push(name.clone()),
                        _ => {}
                    },
                );
                if let Expr::Identifier { name, .. } = target {
                    binders_stmt.insert(name.clone());
                }
                let self_field = match target {
                    Expr::FieldAccess { object, field, .. }
                        if matches!(object.as_ref(), Expr::Identifier { name, .. } if name == "self") =>
                    {
                        Some(field.clone())
                    }
                    _ => None,
                };
                let value_ident = match value {
                    Expr::Identifier { name, .. } => Some(name.clone()),
                    _ => None,
                };
                writes.push(WriteInfo {
                    fields,
                    idents,
                    self_field,
                    plain_assign: matches!(op, kryos_ast::AssignOp::Assign),
                    value_ident,
                });
            }
            Stmt::Let { name, pattern, .. } => {
                binders_stmt.insert(name.clone());
                if let Some(p) = pattern {
                    CapabilityChecker::pattern_names(p, &mut binders_stmt);
                }
            }
            Stmt::For { pattern, .. } => {
                CapabilityChecker::pattern_names(pattern, &mut binders_stmt)
            }
            Stmt::TryCatch { catch_name, .. } => {
                binders_stmt.insert(catch_name.clone());
            }
            Stmt::Select { branches, .. } => {
                for b in branches {
                    binders_stmt.insert(b.pattern.clone());
                }
            }
            Stmt::Return { .. }
            | Stmt::If { .. }
            | Stmt::While { .. }
            | Stmt::Break { .. }
            | Stmt::Continue { .. }
            | Stmt::Expr { .. }
            | Stmt::Spawn { .. }
            | Stmt::Throw { .. }
            | Stmt::DenyBlock { .. } => {}
        },
        &mut |e, _| match e {
            Expr::Borrow {
                inner,
                mutable: true,
                ..
            } => {
                walk_expr_deep(
                    inner,
                    &mut Vec::new(),
                    &mut |_, _| {},
                    &mut |x, _| match x {
                        Expr::FieldAccess { field, .. } => borrowed.push(field.clone()),
                        Expr::Identifier { name, .. } => borrowed.push(name.clone()),
                        _ => {}
                    },
                );
            }
            Expr::Lambda { params, .. } => {
                for p in params {
                    binders_expr.insert(p.name.clone());
                }
            }
            Expr::MatchExpr { arms, .. } => {
                for arm in arms {
                    CapabilityChecker::pattern_names(&arm.pattern, &mut binders_expr);
                }
            }
            _ => {}
        },
    );
    binders_stmt.extend(binders_expr);
    BodyScan {
        writes,
        borrowed,
        binders: binders_stmt,
    }
}


/// A capability scope entry on the stack.
///
/// Tracks both the capability set and whether this scope was explicitly
/// annotated with `@capabilities(...)`. Unannotated scopes are "ambient" - 
/// they don't enforce builtin or cross-function capability checks.
#[derive(Debug, Clone)]
struct CapabilityScope {
    capabilities: CapabilitySet,
    /// `true` if the enclosing declaration had a `@capabilities(...)` annotation.
    annotated: bool,
}

/// Per callee, per hot parameter slot: the companion (parameter index,
/// field path) each internal invocation decomposes to, `None` when it does not.
type HotParamCompanions = HashMap<String, HashMap<usize, Vec<Option<(usize, Vec<PathStep>)>>>>;
/// Internal checker state.
struct CapabilityChecker {
    /// Stack of capability scopes. Each entry is the capability set for
    /// the current enclosing scope (function, actor, etc.).
    scope_stack: Vec<CapabilityScope>,
    /// `scope_stack.len()` immediately after the CURRENT function/actor's own
    /// boundary scope was pushed (`check_function` / `check_actor`) - 
    /// i.e., the depth BEFORE any `deny!` block nested inside its body has
    /// pushed a further, NARROWER scope. Only meaningful during the
    /// enforcement walk (`check_decl`'s traversal); the inference passes
    /// (`compute_inferred_capabilities` and friends) run before any scope is
    /// ever pushed, so `scope_stack` stays at its initial length there and
    /// this field's default is correspondingly inert.
    ///
    /// Used by `accumulate_hot_extra_caps`'s `DependsOnParam` handling: a
    /// caller-supplied fn-typed parameter that a function invokes (directly
    /// or through a HOF) INSIDE a `deny!` block nested in that SAME
    /// function's own body cannot be soundly deferred to the function's own
    /// call sites the way an un-narrowed forward can. The call site that
    /// supplies the parameter's real value is checked against THIS
    /// function's own (wider) ENTRY scope, not against the narrower scope
    /// actually in effect at the point of invocation - confirmed live: `fn
    /// outer(reader: fn()->str) -> str { deny!(fs:read) { return
    /// zero_cap_tool(reader) } }`, called from an `@capabilities(fs:read)`
    /// caller, compiled clean and printed the secret from inside the denied
    /// scope pre-fix, with NO decoy or generic involved at all - a plain,
    /// direct forward. `scope_stack.len() > current_fn_entry_scope_depth` at
    /// the point of the invocation detects exactly this: a deny! (or any
    /// future scope-narrowing construct) is active between this function's
    /// entry and the current call, so the deferral is unsound and the full
    /// capability set must be required instead.
    current_fn_entry_scope_depth: usize,
    /// The subset of `current_fn_typed_params` that were added by
    /// `check_expr`'s `Expr::Lambda` arm (a lambda's OWN bound parameter
    /// names, folded in ONLY for the duration of checking that lambda's own
    /// body) rather than being one of the ENCLOSING function/handler's real
    /// declared parameters. A reference to one of these names resolving to
    /// `DependsOnParam` is a KNOWN, already-fully-handled duplicate of the
    /// check `accumulate_hot_extra_caps` performs at the ENCLOSING call site
    /// (see that field's `Lambda` arm doc) -- re-flagging it here, inside
    /// the lambda's own body, would be a spurious second diagnostic for a
    /// call the outer machinery already resolves precisely. This is
    /// distinguished from a REAL enclosing function's own parameter
    /// (`current_fn_entry_scope_depth`'s scope-narrowing check DOES apply to
    /// those, per the live `fn outer(r: fn()->str) { deny!(fs:read) { r() }
    /// }` finding) so a lambda's transparent self-forwarding is never
    /// over-rejected merely because it happens to run inside a `deny!`
    /// block the OUTER analysis has already correctly accounted for.
    transparent_lambda_params: HashSet<String>,
    /// Nesting depth of an in-progress STRUCTURAL sub-evaluation of a fresh
    /// lambda literal's own body, done by `resolve_closure_caps`'s `Lambda`
    /// arm purely to CLASSIFY that literal (does it require anything beyond
    /// transparently forwarding its own bound parameter?) -- entirely
    /// independent of, and NOT gated by, the real ambient enforcement scope
    /// at whatever call site happens to be resolving the lambda's authority.
    /// `Cell`, not a plain field, because `resolve_closure_caps` takes
    /// `&self` (it is shared, read-only resolution logic reused by both the
    /// enforcement and inference passes).
    ///
    /// Needed because that sub-evaluation reuses the SAME `collect_caps_expr`
    /// / `resolve_direct_invoke_caps` / `deferred_own_param_caps` machinery
    /// as a REAL enforcement-time direct invocation, and `deferred_own_param_caps`
    /// otherwise cannot tell the two apart: a bare `|c| c()` lambda's own
    /// classification pass calls `c()` INSIDE that sub-evaluation, "c" is
    /// (correctly) `own_params`-classified there too, and the AMBIENT
    /// `scope_stack`/`current_fn_entry_scope_depth` at that moment reflects
    /// wherever the REAL call site happens to be (e.g. inside a `deny!`
    /// block) -- with no distinguishing signal, that ambient narrowing
    /// wrongly made every transparent-forwarding lambda passed into a
    /// `deny!`'d call resolve to `Known(all)` instead of the correct
    /// `DependsOnParam`, breaking the `hot_param_companions` relief for the
    /// most common case (`map`/`filter`/... invoked inside ANY `deny!`
    /// block, even over provably pure closures). While this counter is
    /// nonzero, `deferred_own_param_caps` always defers (empty), matching
    /// its ORIGINAL, scope-independent behavior -- correct for a structural
    /// classification, which must not depend on the ambient call site at
    /// all.
    structural_lambda_eval_depth: std::cell::Cell<u32>,
    /// 1.4.1 verifier round 36 (V36-8): nesting depth of
    /// `resolve_container_path_caps`. A field store whose value reads the
    /// same field back through an accessor (`h.f = h.get()`, `get` returning
    /// `self.f`) makes the provenance walk cyclic; past the bound the value
    /// resolves to the fail-closed `Unknown` (charged as `all`).
    container_path_depth: std::cell::Cell<u32>,
    /// Accumulated diagnostics.
    diagnostics: Vec<Diagnostic>,
    /// Every named call site the enforcement walk visits, recorded before the
    /// enforcing-scope check so it does not depend on mode; read only by
    /// [`file_capability_report`].
    sink_sites: Vec<SinkSite>,
    /// Map from function name to the capability set used for cross-function
    /// propagation checks. In every mode this holds each *annotated* function's
    /// declared set (its ceiling). In [`CapabilityMode::Inferred`] it also holds
    /// each *unannotated* function's inferred set, so a caller is checked
    /// against what its callee transitively requires.
    fn_capabilities: HashMap<String, CapabilitySet>,
    /// Dependency ceilings by file id ([`check_dependency_ceilings`] only): a
    /// top-level `let` initializer in such a file is checked against its
    /// dependency's ceiling instead of `main`'s declaration.
    file_ceilings: HashMap<u32, CapabilitySet>,
    /// Every function name declared in an `extern { ... }` block anywhere in
    /// the module. Calls to these are the raw FFI surface: a `kryos_*` name
    /// maps to the same semantic capability as its builtin (e.g.
    /// `kryos_env_get` -> `process`); any other extern name requires `ffi`.
    /// Without this call-side gate, a user-declared extern block was a
    /// deny-by-default bypass (declared top-level, called from unannotated
    /// code, no capability ever demanded).
    extern_fns: std::collections::HashSet<String>,
    /// The extern-declared functions whose declared signature names a raw
    /// pointer type (`*T` / `*mut T`) anywhere (G4-V1).
    pointer_externs: std::collections::HashSet<String>,
    /// The parameter count each extern-declared function is declared with
    /// (SEC-1: a native with no parameter receives no caller-supplied address;
    /// a scalar-only ambient native must be declared with its runtime arity).
    extern_arity: std::collections::HashMap<String, usize>,
    /// Names bound as LOCALS (params + let/for/match/catch bindings) in the
    /// function currently being checked. A value-position identifier in this
    /// set is a local variable, NOT a function reference, so it must not be
    /// attributed a same-named function's capabilities -- without this, any
    /// local named like one of the 1000+ stdlib functions (`query`, `connect`,
    /// `find`, ...) spuriously inherited its capability.
    current_locals: std::collections::HashSet<String>,
    /// Every USER-defined FREE function name in the module (top-level
    /// `Decl::Function`, imported modules' free functions included once the
    /// declarations are merged; NOT extern items, NOT impl/trait methods). A
    /// free function that SHADOWS a gated builtin's name (`fn http_get(x) { x+1 }`)
    /// resolves to the user function, so its calls must NOT be attributed the
    /// builtin's capability -- the checker otherwise gated by name alone and
    /// spuriously required, e.g., `net:http` for a pure user `http_get`.
    ///
    /// Methods are deliberately NOT in this set. A bare call `f(..)` resolves
    /// to a free function, a builtin, a local, an actor/variant constructor or
    /// an extern -- never to a method: MIR lowers a method to `Type__name`
    /// (LEDGER bypass class B1/B2), and the type checker rejects a bare call to
    /// a sibling method (`undefined variable`). Recording method names here let
    /// `impl X { fn env_get(..) }`, or a bodiless `trait T { fn env_get(..) }`,
    /// silence the builtin's charge on every bare `env_get(..)` while codegen
    /// still ran the builtin.
    defined_fns: std::collections::HashSet<String>,
    /// Every STRUCT and ENUM type name declared in the module. `Type::name(..)`
    /// on one of these is a call to that type's own static method (MIR lowers
    /// it to `Type__name`, never to a builtin), so a static method that happens
    /// to be named like a gated builtin (`Db::exec(..)`) must not be charged the
    /// builtin's capability. Any other `Name::f(..)` (a module alias, an unknown
    /// type) lowers to the bare name `f`, builtin included, and is charged.
    declared_type_names: std::collections::HashSet<String>,
    /// Every ACTOR type name declared in the module. Actors are constructed
    /// with `Name()` call syntax (see CLAUDE.md) -- a `Expr::FnCall` whose
    /// callee is the actor's bare name, NOT a reference to a first-class
    /// fn-value. Without tracking this separately, the fail-closed default
    /// (`resolve_direct_invoke_caps`) cannot tell `Account()` (a constructor)
    /// from `r()` (invoking an unresolved closure named `r`), since actors
    /// are not recorded in `defined_fns` (they are a distinct `Decl`
    /// variant, not a function).
    actor_names: std::collections::HashSet<String>,
    /// Every ENUM VARIANT name declared in the module (`Some`, `None`, `Ok`,
    /// `Err`, and any user-declared enum's variants). A tuple-variant
    /// construction (`Some(x)`, `None()`) is `Expr::FnCall`/`StaticMethodCall`
    /// syntax with the variant's bare name as the callee, NOT a reference to
    /// a first-class fn-value -- same reasoning as `actor_names`, and the
    /// same reason the fail-closed default (`resolve_direct_invoke_caps`)
    /// needs this list: `Option`/`Result` (from `std::option`/`std::result`)
    /// are used constantly, so without this EVERY `Some(..)`/`Ok(..)`/
    /// `Err(..)`/`None()` construction anywhere in the program would be
    /// misread as an unresolvable closure invocation.
    enum_variant_names: std::collections::HashSet<String>,
    /// Every function/method's parameter LIST, keyed by bare name (same
    /// keying convention as `fn_capabilities` - a name shared by two impls'
    /// methods collides, a pre-existing modeling simplification this reuses
    /// rather than widens). Used to find which parameter INDEX is fn-typed
    /// and to map a forwarded-argument index back to a parameter name.
    fn_params: HashMap<String, Vec<Param>>,
    /// Every function/method's DECLARED return type, keyed by bare name.
    /// Only functions whose return type is itself `fn(...) -> ...` are
    /// candidates for `fn_return_closure_caps`.
    fn_ret_ty: HashMap<String, TypeExpr>,
    /// Every actor MESSAGE HANDLER name. Unlike a struct `impl` method (which
    /// the language requires to declare an EXPLICIT `self: T` as its own
    /// `params[0]`), an actor handler's `params` list has NO implicit or
    /// explicit receiver slot - `w.run(x)` maps argument 0 straight to
    /// `run`'s `params[0]`, not `params[1]`. Dispatch-index translation
    /// (`compute_hot_params` propagation, `accumulate_hot_extra_caps`) must
    /// use a zero offset for these names even though the call syntax is
    /// `MethodCall`-shaped, or a hot parameter at index 0 is never reached
    /// (an off-by-one that silently dropped actor-handler coverage).
    actor_handler_names: HashSet<String>,
    /// Every struct's field list, keyed by struct NAME, as `(field_name,
    /// declared_type)` pairs. Feeds `is_fn_bearing_type`/`resolve_type_path`
    /// -- the container-closure-laundering fix (LEDGER item 1) needs to know
    /// whether a parameter typed as a struct actually carries a
    /// function-typed field somewhere in its shape.
    struct_field_types: HashMap<String, Vec<(String, TypeExpr)>>,
    /// Every struct's generic parameter names, in declaration order
    /// (`struct List<T> { .. }` -> `["T"]`). Feeds `struct_fields_for`'s
    /// generic-argument substitution.
    struct_generic_params: HashMap<String, Vec<String>>,
    /// For every user-defined method whose receiver is literally named
    /// `self` and whose every return path decomposes to the SAME
    /// self-rooted field/index chain, the method NAME -> that self-relative
    /// `PathStep` chain. Feeds `resolve_type_path`'s transparent-accessor
    /// fallback (see `collect_transparent_accessor_paths`) -- what lets
    /// `list.get(i)` on a `std::collections::List<fn() -> str>` be
    /// recognized as reaching the same slot `list.data[i]` would, instead of
    /// being invisible because `decompose_container_path` only understands
    /// direct field/index syntax, not a call through a helper method.
    /// Keyed by `(struct name, method name)`, NOT bare method name - unlike
    /// `fn_params`/`fn_capabilities`'s pre-existing bare-name-collision
    /// tolerance, a name collision here would be actively WRONG rather than
    /// just imprecise: `std::collections::List.get` and `Dict.get` both
    /// exist in the SAME stdlib module and return DIFFERENT self-relative
    /// paths (`[data, Index]` vs `[store, Index]`), so a bare-name map would
    /// let one clobber the other and silently stop recognizing the loser's
    /// accessor - verified live during development (this exact collision
    /// initially broke `List<fn() -> str>.get()` detection because `Dict`'s
    /// `get` is declared later in the file and won the collision).
    transparent_accessor_paths: HashMap<(String, String), Vec<PathStep>>,
    /// For each function name, for each PARAMETER INDEX that is invoked - 
    /// either DIRECTLY as a bare `p(...)` call, or by drilling into a
    /// CONTAINER value (`p.field(...)`, `p[i](...)`, or a chain of these) - 
    /// the set of field/index PATHS (see `PathStep`) from the parameter's
    /// own value down to the invoked slot. A bare direct call records the
    /// EMPTY path (the parameter's own value IS the closure). Populated
    /// structurally by `compute_hot_params`; a call site passing an argument
    /// into one of these (index, path) pairs must additionally require
    /// whatever authority that SPECIFIC path resolves to within the actual
    /// argument (see `accumulate_hot_extra_caps` /
    /// `resolve_container_path_caps`); the function declaring the hot
    /// parameter itself requires nothing extra, which is what keeps
    /// `std::iter`'s HOFs annotation-free.
    hot_params: HashMap<String, HashMap<usize, HashSet<Vec<PathStep>>>>,
    /// For each function name, for each of ITS OWN parameter indices that is
    /// directly invoked (a hot callback slot, `hot_params`'s empty-path
    /// case), the DATA-FLOW-PROVEN companion: for every argument POSITION
    /// passed at the SAME function's OWN internal call site(s) that invoke
    /// that callback parameter, which of the function's OTHER OWN
    /// parameters (by index) and PATH the argument expression actually
    /// decomposes to -- e.g. `map`'s body, `f(arr[i])`, proves the callback
    /// (param 1) is invoked at argument position 0 with `arr[i]`, so
    /// position 0 maps to `(param 0, [Index])`.
    ///
    /// This is the SOLE relief mechanism for a caller-supplied lambda that
    /// only forwards its own bound parameter (`|f| f(10)` passed as the
    /// callback to `map`/`filter`/`reduce`/... or a user-written HOF fitting
    /// the same shape) - see `accumulate_hot_extra_caps`'s `DependsOnParam`
    /// handling. It is deliberately NOT a repeat of the shape-based
    /// `find_companion_container_arg` heuristic four rounds of this file's
    /// history proved unsound (matching a callback parameter's DECLARED
    /// element type against another parameter's DECLARED container type,
    /// first match wins - defeated by an empty decoy of the same declared
    /// shape, confirmed live). This instead traces the CALLEE'S OWN, FIXED
    /// function body: the companion is whatever parameter its actual source
    /// code passes into the callback invocation, a property of the
    /// declaration itself that no caller-supplied argument can influence, so
    /// a decoy argument at the call site cannot change which parameter is
    /// found here. A position with disagreeing or unresolvable call sites
    /// (multiple internal invocations of the same callback that decompose
    /// differently, or don't decompose to another own-parameter at all)
    /// records `None` at that slot - resolved the same as an unresolvable
    /// value elsewhere in this file: `Capability::All`, never a guess.
    /// Populated once by `compute_hot_param_companions`, alongside
    /// `hot_params`.
    hot_param_companions: HotParamCompanions,
    /// For each function whose declared return type is `fn(...) -> ...`, the
    /// statically-resolved authority carried by the closure it returns (see
    /// `compute_fn_return_closure_caps`). Lets a call site resolve `let
    /// reader = make_secret_reader(path)` back to the authority the returned
    /// closure actually carries.
    fn_return_closure_caps: HashMap<String, ClosureCapsResult>,
    /// For every ZERO-PARAMETER function whose every RETURN-position
    /// expression (see `collect_return_exprs`) agrees on the SAME
    /// struct/array/map LITERAL (directly, or via a `let`-bound local
    /// literal traced within that function's own body), the literal
    /// template itself - see `compute_fn_return_container_lits`. Lets
    /// `build_local_container_lits` splice `let registry = build_registry()`
    /// in as if `registry` had been bound to the literal directly, so the
    /// EXISTING literal-tracing machinery resolves the REAL, PRECISE
    /// capability of whatever a no-arg factory function actually built,
    /// instead of the blunt `Unknown -> all` fallback
    /// `resolve_method_field_invoke_caps`'s type-based case falls back to
    /// when a factory function's construction can't be traced this way
    /// (has parameters, a non-literal/disagreeing return, ...). Closes the
    /// container-BY-LOCAL-VARIABLE residual (LEDGER item 1's ASSAULT round
    /// 3 finding) PRECISELY for the common case, avoiding the cascade a
    /// purely type-based `all` fallback would otherwise force onto every
    /// ordinary, non-privileged factory-built registry/dispatch-table.
    fn_return_container_lits: HashMap<String, Expr>,
    /// The fn-typed PARAMETER NAMES of the function currently being checked
    /// (enforcement walk only). An `Identifier` reference to one of these
    /// resolves to `ClosureCapsResult::DependsOnParam`, deferring its charge
    /// to the CURRENT function's own call sites rather than requiring `all`
    /// inside a function that merely forwards its own callback parameter.
    current_fn_typed_params: HashSet<String>,
    /// A best-effort, flat (not scope-precise - see `build_local_closure_caps`)
    /// map from each `let`-bound local in the function currently being
    /// checked to the resolved authority of its initializer, when that
    /// initializer is plausibly a function value (a lambda literal, a
    /// function reference, or a call to a closure-returning function).
    current_local_closure_caps: HashMap<String, ClosureCapsResult>,
    /// A best-effort, flat (same precision level as
    /// `current_local_closure_caps`) map from each `let`-bound local in the
    /// function currently being checked to its initializer EXPRESSION, when
    /// that initializer is a struct/array/map LITERAL (or a bare alias of
    /// another already-tracked container local). Lets
    /// `resolve_container_path_caps` trace `let reg = Registry { reader: r }`
    /// / `zero_cap_tool(reg)` back to the literal `reg` was built from,
    /// without re-deriving a `ClosureCapsResult` at bind time (a container's
    /// authority depends on WHICH field/index path is later invoked, which
    /// isn't known yet when the `let` is bound).
    current_local_container_lits: HashMap<String, Expr>,
    /// **Closes the container-BY-LOCAL-VARIABLE residual of the closure/
    /// fn-value laundering fix (see LEDGER item 1's ASSAULT round 3
    /// finding).** `current_local_container_lits` only tracks a local bound
    /// to a struct/array/map LITERAL (or a bare alias of one) - a local
    /// bound to a FACTORY FUNCTION's return value (`let registry =
    /// build_registry()`) has no literal to snapshot (the literal lives
    /// inside `build_registry`'s own body), so it is invisible there and
    /// `resolve_method_field_invoke_caps` fell through to `empty()` rather
    /// than the sound fail-closed default. This map records that local's
    /// STATICALLY KNOWN TYPE instead - from an explicit `let` annotation,
    /// or (the common unannotated case) the declared return type of a
    /// directly-called named function, or an alias of another tracked
    /// local - which is enough to positively confirm (via
    /// `resolve_type_path`, same mechanism `hot_params`' Seed B already
    /// uses for a container-typed PARAMETER) that a later `.field()` access
    /// reaches a genuine fn-typed field/element, without needing to trace
    /// the actual runtime value. Populated alongside
    /// `current_local_container_lits` everywhere that map is built.
    current_local_container_types: HashMap<String, TypeExpr>,
    /// **Actor-state fail-closed set (closes LEDGER item 18,
    /// `actor-state-stored-closure-cap-escape`).** The FN-TYPED state field
    /// names of the actor whose handler body is currently being checked. A
    /// message handler runs at an arbitrary later time relative to whichever
    /// OTHER handler last wrote the field (`self.reader = r` in `stash`,
    /// read+invoked in a separate dispatch `invoke`), so unlike an ordinary
    /// local struct literal (`current_local_container_lits`, whose value is
    /// pinned to source visible within THIS function), there is no sound way
    /// to trace which value a `self.<field>` call site actually holds at
    /// runtime - the write could come from any handler, any message, in any
    /// order. `resolve_method_field_invoke_caps` intentionally returns empty
    /// for this shape (its precise struct-literal tracking never covers
    /// `self`, since `self` is never a locally-tracked container literal),
    /// and ordinary method-call handling ALSO contributes nothing because no
    /// function or handler is actually named after the field - the two gaps
    /// compounded into an unresolvable call being attributed EMPTY authority
    /// instead of the sound fail-closed default. `self.<name>()` where `name`
    /// is in this set is therefore always charged `Capability::All`
    /// (`resolve_actor_self_field_invoke_caps`), matching the standing rule
    /// used everywhere else in this file: "Unknown must mean deny, not this
    /// call needs nothing." Populated per-actor by `check_actor`, cleared
    /// after its handlers are checked (actors do not nest).
    current_actor_fn_state_fields: HashSet<String>,
    /// Locals bound DIRECTLY to a `self.<path>` expression inside the
    /// current actor handler (`let x = self.b`), mapped to the actor state
    /// field the binding's path starts with (`Some("b")`), or `None` when
    /// the path starts with an unnameable step (`self.arr[i]` - an `Index`
    /// step; fails closed unconditionally rather than being silently
    /// dropped). Deliberately narrow and syntactic (one hop, no chained
    /// alias-of-an-alias tracking) - this exists ONLY to close the specific
    /// residual `resolve_method_field_invoke_caps`'s literal-only tracking
    /// leaves open: a fn-bearing state field aliased into a local BEFORE
    /// being invoked (`let x = self.b; x.f()`), where the ordinary
    /// "positively confirmed literal, else charge nothing" stance would
    /// otherwise attribute the call empty authority because `x` is not a
    /// tracked struct literal. See `resolve_actor_self_field_invoke_caps`.
    /// A broader fix (consulting the general `local_caps` provenance map
    /// for ANY unresolved method-call root) was tried and reverted - it
    /// over-rejected ordinary code broadly; see that function's doc for the
    /// measured cost. Populated per-actor-handler by `check_actor`, cleared
    /// after each handler is checked.
    current_actor_state_alias_locals: HashMap<String, Option<String>>,
    /// LEDGER ASSAULT-F2: every declaration that invokes a callback parameter
    /// inside a `deny!` block, by declaration name (see `DenyCallbackDecl`).
    /// Computed once, structurally, before the enforcement walk.
    deny_callback_params: HashMap<String, Vec<DenyCallbackDecl>>,
    /// ASSAULT-F2: the names of the declaration being checked whose callback
    /// parameters qualify for `deferred_own_param_caps`'s relaxation (used only
    /// as the callee of a direct call, at least once inside a `deny!`).
    current_deny_callback_params: HashSet<String>,
    /// LEDGER ASSAULT-F1: per actor, its fn-typed state fields that are invoked
    /// as `self.f(..)` and written only from message parameters (see
    /// `compute_actor_delegated_fields`).
    actor_delegated_fn_fields: HashMap<String, HashSet<String>>,
    /// ASSAULT-F1: handler name -> the parameters it stores into such a field.
    stored_fn_params: HashMap<String, Vec<StoredFnParam>>,
    /// ASSAULT-F1: `actor_delegated_fn_fields` of the actor being checked.
    current_actor_delegated_fields: HashSet<String>,
    /// ASSAULT-F1: the declared capabilities of the actor being checked.
    current_actor_ceiling: CapabilitySet,
    /// LEDGER ASSAULT-F6 (receiver-directed method resolution). Every
    /// `(owner, method)` pair that a call on a receiver whose static type is
    /// the declared struct/enum `owner` can dispatch to: the methods of every
    /// `impl` block whose target is `owner` (inherent or trait impl), plus the
    /// default-bodied methods of every trait `owner` implements.
    method_owners: HashSet<(String, String)>,
    /// Method names that are never resolved by receiver type: a name declared
    /// by an `impl` whose target is a generic parameter (a blanket impl), a
    /// type alias or a trait, or by a trait such an impl implements. Such an
    /// impl can answer a call on a receiver of ANY declared type, so a
    /// `(owner, method)` entry would not bound the dispatch.
    unqualifiable_methods: HashSet<String>,
    /// Trait name -> the declared structs/enums with an `impl Trait for T`.
    trait_implementors: HashMap<String, Vec<String>>,
    /// Trait and type-alias names: a name in this set is not a struct/enum
    /// even if a struct/enum of that name is also declared.
    non_struct_type_names: HashSet<String>,
    /// Every top-level `let` / `let mut` name. An identifier that names one is
    /// a global, never a local whose type a function body can prove.
    global_value_names: HashSet<String>,
    /// ASSAULT-F6. The method-call nodes whose receiver has a statically
    /// proven declared type (see `resolve_method_receivers`), keyed by the
    /// ADDRESS of the `Expr::MethodCall` node in the module being checked
    /// (stable: the module is borrowed for the whole run), valued by the
    /// owner. A node that is not in the map (a clone of an expression, a call
    /// on a `dyn`, a generic or a call result) is charged by bare method name,
    /// the union over every method of that name, exactly as before.
    resolved_calls: HashMap<usize, String>,
    /// The active enforcement mode.
    mode: CapabilityMode,
}

impl CapabilityChecker {
    fn new(mode: CapabilityMode) -> Self {
        Self {
            scope_stack: Vec::new(),
            current_fn_entry_scope_depth: 0,
            transparent_lambda_params: HashSet::new(),
            structural_lambda_eval_depth: std::cell::Cell::new(0),
            container_path_depth: std::cell::Cell::new(0),
            diagnostics: Vec::new(),
            sink_sites: Vec::new(),
            fn_capabilities: HashMap::new(),
            file_ceilings: HashMap::new(),
            extern_fns: std::collections::HashSet::new(),
            pointer_externs: std::collections::HashSet::new(),
            extern_arity: std::collections::HashMap::new(),
            current_locals: std::collections::HashSet::new(),
            defined_fns: std::collections::HashSet::new(),
            declared_type_names: std::collections::HashSet::new(),
            actor_names: std::collections::HashSet::new(),
            enum_variant_names: std::collections::HashSet::new(),
            fn_params: HashMap::new(),
            fn_ret_ty: HashMap::new(),
            actor_handler_names: HashSet::new(),
            struct_field_types: HashMap::new(),
            struct_generic_params: HashMap::new(),
            transparent_accessor_paths: HashMap::new(),
            hot_params: HashMap::new(),
            hot_param_companions: HashMap::new(),
            fn_return_closure_caps: HashMap::new(),
            fn_return_container_lits: HashMap::new(),
            current_fn_typed_params: HashSet::new(),
            current_local_closure_caps: HashMap::new(),
            current_local_container_lits: HashMap::new(),
            current_local_container_types: HashMap::new(),
            current_actor_fn_state_fields: HashSet::new(),
            current_actor_state_alias_locals: HashMap::new(),
            deny_callback_params: HashMap::new(),
            current_deny_callback_params: HashSet::new(),
            actor_delegated_fn_fields: HashMap::new(),
            stored_fn_params: HashMap::new(),
            current_actor_delegated_fields: HashSet::new(),
            current_actor_ceiling: CapabilitySet::empty(),
            method_owners: HashSet::new(),
            unqualifiable_methods: HashSet::new(),
            trait_implementors: HashMap::new(),
            non_struct_type_names: HashSet::new(),
            global_value_names: HashSet::new(),
            resolved_calls: HashMap::new(),
            mode,
        }
    }

    // ---------------------------------------------------------------------
    // LEDGER ASSAULT-F1, F2, F3: three over-rejections of capability-safe
    // code (`tests/security/ctl_assault_f*.kry`). Each one narrows a
    // fail-closed rule to the shape it was written for, and a program without
    // that shape (a callback parameter called inside a `deny!`, an actor that
    // invokes a fn-typed state field, a body that is one `deny!`) is judged
    // exactly as before.
    // ---------------------------------------------------------------------

    /// ASSAULT-F3. `Some(denied)` when the ENTIRE body of a declaration is one
    /// `deny!` block: every operation in it then runs under the narrowed scope
    /// `ceiling.without(denied)`, and the walk in `check_deny_block` has already
    /// proven each of them to fit that scope.
    fn whole_body_denied(body: Option<&kryos_ast::Block>) -> Option<Vec<Capability>> {
        match body?.stmts.as_slice() {
            [Stmt::DenyBlock { denied, .. }] => {
                Some(denied.iter().filter_map(|s| Capability::from_str(s)).collect())
            }
            _ => None,
        }
    }

    /// ASSAULT-F3. What a CALL to a declaration with the declared ceiling
    /// `declared` must hold. The ceiling bounds the body, but a body that is
    /// one `deny!` can exercise only what the narrowing leaves; charging a
    /// caller the full ceiling rejected a properly sandboxed handler for every
    /// caller that did not itself hold what the handler denies (an
    /// orchestrator with no authority could not message its sandbox).
    fn charged_ceiling(declared: CapabilitySet, body: Option<&kryos_ast::Block>) -> CapabilitySet {
        match Self::whole_body_denied(body) {
            Some(denied) => declared.without(&denied),
            None => declared,
        }
    }

    /// ASSAULT-F2. Every declaration with a callback parameter that it invokes
    /// inside a `deny!` block, by declaration NAME (a name shared by several
    /// declarations keeps one entry each). Structural, so every call site sees
    /// the complete table whatever order the declarations are checked in.
    fn compute_deny_callback_params(
        &self,
        decls: &[Decl],
    ) -> HashMap<String, Vec<DenyCallbackDecl>> {
        let mut out = HashMap::new();
        self.visit_deny_callback_decls(decls, false, &mut out);
        out
    }

    fn visit_deny_callback_decls(
        &self,
        decls: &[Decl],
        in_type: bool,
        out: &mut HashMap<String, Vec<DenyCallbackDecl>>,
    ) {
        for d in decls {
            match d {
                Decl::Function {
                    name,
                    params,
                    body: Some(b),
                    ..
                } => {
                    let found = with_defaults(params, self.deny_callbacks_of(params, b));
                    if !found.is_empty() {
                        out.entry(name.clone()).or_default().push(DenyCallbackDecl {
                            kind: if in_type { DeclKind::Method } else { DeclKind::Free },
                            has_self: params.first().is_some_and(|p| p.name == "self"),
                            params: found,
                        });
                    }
                }
                Decl::Impl { methods, .. } | Decl::Trait { methods, .. } => {
                    self.visit_deny_callback_decls(methods, true, out)
                }
                Decl::Actor { handlers, .. } => {
                    for h in handlers {
                        let found =
                            with_defaults(&h.params, self.deny_callbacks_of(&h.params, &h.body));
                        if !found.is_empty() {
                            out.entry(h.name.clone()).or_default().push(DenyCallbackDecl {
                                kind: DeclKind::Handler,
                                has_self: h.params.first().is_some_and(|p| p.name == "self"),
                                params: found,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// ASSAULT-F2. `analyze_deny_callbacks` without the parameters whose name is
    /// also a function, method, handler, actor, enum variant, extern or builtin
    /// name. A call `name(..)` has two readings there (the parameter shadows the
    /// global, bypass class B1b), so such a parameter keeps the immediate `all`.
    fn deny_callbacks_of(
        &self,
        params: &[Param],
        body: &kryos_ast::Block,
    ) -> Vec<(usize, String, CapabilitySet)> {
        let mut found = analyze_deny_callbacks(params, body);
        found.retain(|(_, name, _)| {
            !(self.fn_params.contains_key(name)
                || self.actor_names.contains(name)
                || self.enum_variant_names.contains(name)
                || self.extern_fns.contains(name)
                || is_known_builtin_name(name)
                || required_capability_for_builtin(name).is_some())
        });
        found
    }

    /// ASSAULT-F1. For every actor, the fn-typed state fields it invokes as
    /// `self.f(..)` and whose value can only have come from a message
    /// parameter, and the handler parameters that carry those values in.
    ///
    /// A field qualifies when NO assignment anywhere in the module writes a
    /// field of that name except `self.f = p` inside a handler of the same
    /// actor, with `p` one of that handler's own fn-typed parameters; and no
    /// `&mut` borrow reaches a field of that name. The test is by field NAME
    /// over every body of the module (functions, methods, trait defaults,
    /// handlers, lambdas, top-level initializers), so another actor's field of
    /// the same name, a write through a second variable and a write from
    /// `main` all disqualify it rather than being missed.
    ///
    /// For a qualifying field every value ever stored in it arrived as a
    /// message argument, and `check_stored_fn_param_args` bounds each of those
    /// by the actor's ceiling at the send site.
    fn compute_actor_delegated_fields(
        decls: &[Decl],
    ) -> (
        HashMap<String, HashSet<String>>,
        HashMap<String, Vec<StoredFnParam>>,
    ) {
        // Candidates: (actor, field, ceiling) for each fn-typed state field that
        // some handler of the actor invokes as `self.<field>(..)`.
        let mut cands: Vec<(String, String, CapabilitySet)> = Vec::new();
        for d in decls {
            let Decl::Actor {
                name,
                state_fields,
                handlers,
                annotations,
                ..
            } = d
            else {
                continue;
            };
            let fn_fields: HashSet<&str> = state_fields
                .iter()
                .filter(|f| matches!(f.ty, TypeExpr::Function { .. }))
                .map(|f| f.name.as_str())
                .collect();
            if fn_fields.is_empty() {
                continue;
            }
            let mut invoked: Vec<String> = Vec::new();
            for h in handlers {
                walk_block_deep(&h.body, &mut Vec::new(), &mut |_, _| {}, &mut |e, _| {
                    if let Expr::MethodCall { object, method, .. } = e {
                        if matches!(object.as_ref(), Expr::Identifier { name, .. } if name == "self")
                            && fn_fields.contains(method.as_str())
                            && !invoked.contains(method)
                        {
                            invoked.push(method.clone());
                        }
                    }
                });
            }
            invoked.sort();
            let ceiling = CapabilitySet::from_annotations(annotations);
            for f in invoked {
                cands.push((name.clone(), f, ceiling.clone()));
            }
        }
        if cands.is_empty() {
            return (HashMap::new(), HashMap::new());
        }
        let cand_names: HashSet<String> = cands.iter().map(|(_, f, _)| f.clone()).collect();

        // Every write to a field of a candidate name, anywhere in the module.
        let mut poisoned: HashSet<String> = HashSet::new();
        // (actor, field, handler, handler has `self`, param index, param name)
        let mut stores: Vec<(String, String, String, bool, usize, String)> = Vec::new();

        // The bodies of the module, each with the actor handler it belongs to.
        struct Body<'a> {
            block: Option<&'a kryos_ast::Block>,
            expr: Option<&'a Expr>,
            ctx: Option<(&'a str, &'a str, &'a [Param])>,
        }
        fn collect<'a>(decls: &'a [Decl], out: &mut Vec<Body<'a>>) {
            for d in decls {
                match d {
                    Decl::Function { body, .. } => out.push(Body {
                        block: body.as_ref(),
                        expr: None,
                        ctx: None,
                    }),
                    Decl::Impl { methods, .. } | Decl::Trait { methods, .. } => {
                        collect(methods, out)
                    }
                    Decl::Extern { items, .. } => collect(items, out),
                    Decl::Actor {
                        name,
                        handlers,
                        state_fields,
                        ..
                    } => {
                        for h in handlers {
                            out.push(Body {
                                block: Some(&h.body),
                                expr: None,
                                ctx: Some((name.as_str(), h.name.as_str(), h.params.as_slice())),
                            });
                        }
                        for f in state_fields {
                            if let Some(e) = &f.default {
                                out.push(Body {
                                    block: None,
                                    expr: Some(e),
                                    ctx: None,
                                });
                            }
                        }
                    }
                    Decl::Struct { fields, .. } => {
                        for f in fields {
                            if let Some(e) = &f.default {
                                out.push(Body {
                                    block: None,
                                    expr: Some(e),
                                    ctx: None,
                                });
                            }
                        }
                    }
                    Decl::Const { value, .. } => out.push(Body {
                        block: None,
                        expr: Some(value.as_ref()),
                        ctx: None,
                    }),
                    Decl::Enum { .. } | Decl::TypeAlias { .. } | Decl::Import { .. } => {}
                }
            }
        }
        let mut bodies: Vec<Body> = Vec::new();
        collect(decls, &mut bodies);

        for body in &bodies {
            let mut writes: Vec<WriteInfo> = Vec::new();
            let mut borrowed: Vec<String> = Vec::new();
            let mut binders: HashSet<String> = HashSet::new();
            if let Some(b) = body.block {
                let scan = scan_body_writes(b);
                writes.extend(scan.writes);
                borrowed.extend(scan.borrowed);
                binders.extend(scan.binders);
            }
            if let Some(e) = body.expr {
                // A bare expression (a top-level initializer, a field default):
                // wrap-free scan through the same walker.
                let blk = kryos_ast::Block {
                    stmts: vec![Stmt::Expr {
                        expr: e.clone(),
                        span: e.span(),
                    }],
                    span: e.span(),
                };
                let scan = scan_body_writes(&blk);
                writes.extend(scan.writes);
                borrowed.extend(scan.borrowed);
                binders.extend(scan.binders);
            }
            for name in borrowed {
                if cand_names.contains(&name) {
                    poisoned.insert(name);
                }
            }
            for w in writes {
                // Which candidate names does this assignment touch?
                let mut touched: Vec<&String> = w
                    .fields
                    .iter()
                    .filter(|f| cand_names.contains(*f))
                    .collect();
                if body.ctx.is_some() {
                    // Inside an actor handler a bare `f = ..` writes the state field.
                    touched.extend(w.idents.iter().filter(|i| cand_names.contains(*i)));
                }
                for f in touched {
                    let stored = match (&body.ctx, &w.self_field, &w.value_ident) {
                        (Some((actor, handler, params)), Some(sf), Some(p))
                            if w.plain_assign
                                && sf == f
                                && !binders.contains("self")
                                && !binders.contains(p)
                                && cands.iter().any(|(a, cf, _)| a == actor && cf == f) =>
                        {
                            params
                                .iter()
                                .position(|q| {
                                    q.name == *p
                                        && q.name != "self"
                                        && matches!(&q.ty, Some(TypeExpr::Function { .. }))
                                })
                                .map(|idx| {
                                    (
                                        actor.to_string(),
                                        f.clone(),
                                        handler.to_string(),
                                        params.first().is_some_and(|q| q.name == "self"),
                                        idx,
                                        p.clone(),
                                    )
                                })
                        }
                        _ => None,
                    };
                    match stored {
                        Some(s) => stores.push(s),
                        None => {
                            poisoned.insert(f.clone());
                        }
                    }
                }
            }
        }

        let mut delegated: HashMap<String, HashSet<String>> = HashMap::new();
        let mut stored_params: HashMap<String, Vec<StoredFnParam>> = HashMap::new();
        for (actor, field, ceiling) in &cands {
            if poisoned.contains(field) {
                continue;
            }
            delegated
                .entry(actor.clone())
                .or_default()
                .insert(field.clone());
            for (a, f, handler, has_self, idx, param) in &stores {
                if a == actor && f == field {
                    stored_params
                        .entry(handler.clone())
                        .or_default()
                        .push(StoredFnParam {
                            actor: actor.clone(),
                            field: field.clone(),
                            has_self: *has_self,
                            idx: *idx,
                            param: param.clone(),
                            ceiling: ceiling.clone(),
                        });
                }
            }
        }
        (delegated, stored_params)
    }

    /// ASSAULT-F1 / ASSAULT-F2. The authority a callback ARGUMENT carries when
    /// it can be read off the argument itself: a named free function or builtin
    /// used as a value, or a closure literal. Every other shape (a local or a
    /// parameter, a call result, a container element, ...) is `Err` with the
    /// reason, and the caller treats it as not proven.
    ///
    /// A named function reads `fn_capabilities` directly instead of going
    /// through `resolve_closure_caps`: that resolver consults the flat,
    /// per-function `local_caps` map first, so a `let` of the same name in some
    /// other block could stand in for the global and report less authority than
    /// the global carries.
    fn syntactic_callback_caps(&self, arg: &Expr) -> Result<CapabilitySet, &'static str> {
        match arg {
            Expr::Lambda { .. } => match self.resolve_closure_caps(
                arg,
                &self.fn_capabilities,
                &self.fn_return_closure_caps,
                &self.current_local_closure_caps,
                &self.current_local_container_lits,
                &self.current_fn_typed_params,
            ) {
                ClosureCapsResult::Known(c) => Ok(c),
                _ => Err("the closure forwards or hides authority the checker cannot bound"),
            },
            Expr::Identifier { name, .. } => {
                if self.current_locals.contains(name) {
                    return Err("it is a local variable or a parameter, not a function name");
                }
                if self.defined_fns.contains(name) {
                    if self.hot_params.get(name).is_some_and(|m| !m.is_empty()) {
                        return Err("that function itself invokes a callback it is handed");
                    }
                    return Ok(self
                        .fn_capabilities
                        .get(name)
                        .cloned()
                        .unwrap_or_else(CapabilitySet::empty));
                }
                if let Some(cap) = required_capability_for_builtin(name) {
                    let mut s = CapabilitySet::empty();
                    s.insert(cap);
                    return Ok(s);
                }
                Err("it is not a function the checker can name")
            }
            _ => Err("it is neither a named function nor a closure literal"),
        }
    }

    /// ASSAULT-F2. The call-site half of the relaxation in
    /// `deferred_own_param_caps`: a callee that invokes its callback parameter
    /// inside `deny!(D)` is not charged `all`; instead the callback each caller
    /// passes must be a named function or a closure literal whose authority is
    /// known and does not overlap `D`. Anything else (a local, a call result, a
    /// container element, a forwarded parameter) is refused, as it was by the
    /// old rule.
    fn check_deny_callback_args(
        &mut self,
        name: &str,
        args: &[Expr],
        form: CallForm,
        span: Span,
    ) {
        if self.deny_callback_params.is_empty()
            || !(self.strict_mode() || self.has_annotated_scope())
        {
            return;
        }
        if form == CallForm::Bare && self.current_locals.contains(name) {
            return;
        }
        let Some(decls) = self.deny_callback_params.get(name).cloned() else {
            return;
        };
        for decl in &decls {
            for (idx, pname, denied, default) in &decl.params {
                let arg_idx = match (form, decl.kind) {
                    (CallForm::Bare, DeclKind::Free) => Some(*idx),
                    (CallForm::Method, DeclKind::Method | DeclKind::Handler) => {
                        if decl.has_self {
                            idx.checked_sub(1)
                        } else {
                            Some(*idx)
                        }
                    }
                    (CallForm::Static, _) => Some(*idx),
                    _ => None,
                };
                // A call that leaves the argument out runs with the parameter's default.
                let Some(k) = arg_idx else {
                    continue;
                };
                let Some(arg) = args.get(k).or(default.as_ref()) else {
                    continue;
                };
                if denied.is_empty() {
                    continue;
                }
                let why = match self.syntactic_callback_caps(arg) {
                    Ok(carried) => {
                        let mut overlap: Vec<String> = carried
                            .iter()
                            .filter(|c| denied.iter().any(|d| c.overlaps(d)))
                            .map(|c| c.to_string())
                            .collect();
                        if overlap.is_empty() {
                            continue;
                        }
                        overlap.sort();
                        format!("the callback carries [{}]", overlap.join(", "))
                    }
                    Err(reason) => format!("its authority cannot be proven disjoint: {reason}"),
                };
                let mut denied_names: Vec<String> = denied.iter().map(|c| c.to_string()).collect();
                denied_names.sort();
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "callback passed to `{name}` for `{pname}` may use a capability that `{name}` denies around it"
                    ))
                    .with_label(arg.span(), why.clone())
                    .with_label(span, format!("`{name}` calls `{pname}` inside deny!({})", denied_names.join(", ")))
                    .with_note(format!(
                        "`{name}` invokes its parameter `{pname}` inside a `deny!` block, so the \
                         authority is bounded here, where the argument is in view: pass a named \
                         function or a closure literal whose authority is known and does not \
                         overlap [{}] ({why})",
                        denied_names.join(", ")
                    ))
                    .with_code(kryos_errors::codes::E0507),
                );
            }
        }
    }

    /// ASSAULT-F1. The send-site half of the relaxation in
    /// `resolve_actor_self_field_invoke_caps`: a closure handed to a handler
    /// parameter that the handler stores into the actor's state is invoked
    /// later with the actor's authority, so it must stay inside the actor's
    /// declared ceiling. The argument must be a named function or a closure
    /// literal whose authority is known and fits the ceiling.
    fn check_stored_fn_param_args(
        &mut self,
        name: &str,
        args: &[Expr],
        form: CallForm,
        span: Span,
    ) {
        if self.stored_fn_params.is_empty() || !(self.strict_mode() || self.has_annotated_scope())
        {
            return;
        }
        let Some(entries) = self.stored_fn_params.get(name).cloned() else {
            return;
        };
        for e in &entries {
            let arg_idx = match form {
                CallForm::Method => {
                    if e.has_self {
                        e.idx.checked_sub(1)
                    } else {
                        Some(e.idx)
                    }
                }
                CallForm::Static => Some(e.idx),
                CallForm::Bare => None,
            };
            let Some(arg) = arg_idx.and_then(|k| args.get(k)) else {
                continue;
            };
            let why = match self.syntactic_callback_caps(arg) {
                Ok(carried) if carried.is_subset_of(&e.ceiling) => continue,
                Ok(carried) => {
                    let mut over: Vec<String> = carried
                        .excess_over(&e.ceiling)
                        .iter()
                        .map(|c| c.to_string())
                        .collect();
                    over.sort();
                    format!("the closure carries [{}] beyond the actor's capabilities", over.join(", "))
                }
                Err(reason) => format!("its authority cannot be proven within the actor's capabilities: {reason}"),
            };
            self.diagnostics.push(
                Diagnostic::error(format!(
                    "closure passed to `{name}` is stored in the state of actor `{}` and may exceed its capabilities",
                    e.actor
                ))
                .with_label(arg.span(), why.clone())
                .with_label(span, format!("`{name}` stores `{}` in `{}.{}`", e.param, e.actor, e.field))
                .with_note(format!(
                    "the actor invokes `{}` later, under its own declared capabilities, so what it \
                     is given must fit them: pass a named function or a closure literal whose \
                     authority is known and covered by the actor's `@capabilities` ({why})",
                    e.field
                ))
                .with_code(kryos_errors::codes::E0507),
            );
        }
    }

    /// SEC-1 (1.4.0 close-out): a `kryos_*` native that carries authority
    /// (`fs:*`, `net:*`, `process`, `db`, ..) takes its path / buffer / argv /
    /// output-array arguments as raw addresses. Declared by a USER module (the
    /// raw-memory gate is on for every user module, never for the stdlib) any
    /// integer reaches it as an address: `kryos_dir_list(4096, 1, 0, 0)` read
    /// and wrote arbitrary memory under `fs:read` alone. Such a call needs
    /// `ffi` IN ADDITION to the native's own capability (never instead of it).
    /// Exempt only a native that takes no argument in the RUNTIME (the vetted
    /// list below) AND is declared with none: a user declaration's parameter
    /// list is not trusted (`fn kryos_dir_list() -> i64` would still hand the
    /// native whatever sits in the argument registers).
    fn user_native_needs_ffi(&self, name: &str) -> bool {
        const ZERO_ARG_AUTHORITY_NATIVES: &[&str] = &[
            "ed25519_generate_ks", "env_cwd", "env_home", "term_height",
            "term_raw_disable", "term_raw_enable", "term_width",
        ];
        if !crate::model::raw_memory_gated() || !self.is_extern_fn(name) {
            return false;
        }
        match name.strip_prefix("kryos_") {
            Some(stripped)
                if self.extern_fns.contains(name)
                    && self.extern_arity.get(name) == Some(&0)
                    && ZERO_ARG_AUTHORITY_NATIVES.contains(&stripped) =>
            {
                false
            }
            Some(stripped) => matches!(
                required_capability_for_native_symbol(stripped),
                Some(cap) if cap != Capability::Ffi
            ),
            None => false,
        }
    }

    /// The capability a CALL to `name` requires because `name` is an
    /// extern-declared function. `kryos_*` runtime exports resolve through the
    /// NATIVE-SYMBOL table (which maps the raw runtime symbol names -- `_ks`
    /// suffixes, `builtin_` prefixes, and verb-order-different spellings like
    /// `dir_create`/`process_exec_simple` -- to the SAME authority as the
    /// builtin they back); genuinely ambient `kryos_*` plumbing (allocators,
    /// pointer/string helpers) stays ungated; every non-`kryos_` extern (user
    /// C libraries) requires `ffi`. Mapping only the builtin spellings left the
    /// authority-bearing natives ambient -- a hand-declared
    /// `extern { fn kryos_process_exec_simple }` reached arbitrary process exec
    /// from a zero-capability `main` (deny-by-default bypass).
    fn required_capability_for_extern(&self, name: &str) -> Option<Capability> {
        if !self.is_extern_fn(name) {
            return None;
        }
        // G4-V1: a user extern that declares a raw-pointer parameter or return
        // turns whatever integer the native returns into a dereferenceable
        // address (`extern { fn kryos_time_now_millis() -> *i64 }`); that is
        // ffi authority whatever the native is.
        if crate::model::raw_memory_gated() && self.pointer_externs.contains(name) {
            return Some(Capability::Ffi);
        }
        match name.strip_prefix("kryos_") {
            Some(stripped) => match required_capability_for_native_symbol(stripped) {
                // C05: an AMBIENT native is authority-free only on the handles
                // the stdlib hands it. Declared by a user module (this runs with
                // the raw-memory gate on for every user module, never for the
                // stdlib) it takes any integer as a handle: a forged json/regex/
                // mutex/channel handle reads or writes arbitrary memory, and a
                // kept `regex_check_text` token outlives the string it checked.
                // The ARC allocators dereference no caller-supplied address and
                // stay ambient (pinned by tests/inferred_soundness.sh), but only
                // declared with the parameter count the runtime takes.
                None if crate::model::raw_memory_gated()
                    && !crate::native_symbols::USER_EXTERN_AMBIENT_NATIVES
                        .iter()
                        .any(|&(n, arity)| n == stripped && self.extern_arity.get(name) == Some(&arity)) =>
                {
                    Some(Capability::Ffi)
                }
                other => other,
            },
            None => Some(Capability::Ffi),
        }
    }

    /// [`Self::required_capability_for_extern`], narrowed by the call's
    /// ARGUMENTS where one native symbol carries two authorities.
    ///
    /// `kryos_file_open(path_ptr, path_len, mode)` opens a file for reading
    /// (`mode` 0), for writing with create + truncate (1) or for appending
    /// (2). The native table can only name one capability per symbol, so it
    /// names the strictest (`fs:write`); a call whose `mode` is the literal `0`
    /// is a read-only open and needs only `fs:read`. Anything else, including
    /// a `mode` the checker cannot see (a parameter, an expression), keeps
    /// `fs:write`. `args` is `None` where no call is in view (an extern used as
    /// a value), which also keeps the strict answer.
    fn required_capability_for_extern_call(
        &self,
        name: &str,
        args: Option<&[Expr]>,
    ) -> Option<Capability> {
        let cap = self.required_capability_for_extern(name)?;
        if name == "kryos_file_open" && cap == Capability::FsWrite {
            if let Some([_, _, Expr::IntLiteral { value: 0, .. }, ..]) = args {
                return Some(Capability::FsRead);
            }
        }
        Some(cap)
    }

    /// Whether `name` is an extern native for gating purposes: declared in
    /// this module's own `extern` block, or (user module only, raw-memory gate
    /// on) a `kryos_*` name the module uses without declaring it. The second
    /// case is a native that an imported stdlib module's PRIVATE `extern`
    /// block put into the flat namespace (`use std::tensor::{tensor_zeros}`
    /// made `kryos_tensor_zeros(4096, 1)` callable under `deny!(all)` and
    /// dereference address 4096). Such a call is judged exactly like a native
    /// the user declared with parameters: the native's own capability plus
    /// `ffi`, never the stdlib's exemption. A user function or local of that
    /// name is not a native.
    fn is_extern_fn(&self, name: &str) -> bool {
        self.extern_fns.contains(name)
            || (crate::model::raw_memory_gated()
                && name.starts_with("kryos_")
                && !self.defined_fns.contains(name)
                && !self.current_locals.contains(name))
    }

    /// Collect every extern-declared function name (recursing into nested
    /// declaration containers) so call sites can be gated.
    fn collect_extern_fns(&mut self, decls: &[Decl]) {
        for d in decls {
            match d {
                Decl::Extern { items, .. } => {
                    for item in items {
                        if let Decl::Function {
                            name,
                            params,
                            ret_ty,
                            ..
                        } = item
                        {
                            self.extern_fns.insert(name.clone());
                            // Two declarations with different counts match no
                            // vetted arity (fail closed).
                            let arity = self.extern_arity.entry(name.clone()).or_insert(params.len());
                            if *arity != params.len() {
                                *arity = usize::MAX;
                            }
                            if params.iter().any(|p| p.ty.as_ref().is_some_and(type_expr_has_pointer))
                                || ret_ty.as_ref().is_some_and(type_expr_has_pointer)
                            {
                                self.pointer_externs.insert(name.clone());
                            }
                        }
                    }
                }
                Decl::Impl { methods, .. } | Decl::Trait { methods, .. } => {
                    self.collect_extern_fns(methods);
                }
                _ => {}
            }
        }
    }

    /// Record every USER-defined (non-extern) FREE function name so a call to
    /// a user function that shadows a gated builtin's name is not force-gated by
    /// the builtin table (see `defined_fns`). Does NOT recurse into `impl` or
    /// `trait` bodies: a method never answers a bare call (B1/B2), so its name
    /// must not suppress the builtin of the same name. Actors and enum variants
    /// are top-level declarations, so nothing was lost by not recursing.
    fn collect_defined_fns(&mut self, decls: &[Decl]) {
        for d in decls {
            match d {
                Decl::Function { name, .. } => {
                    self.defined_fns.insert(name.clone());
                }
                Decl::Actor { name, .. } => {
                    self.actor_names.insert(name.clone());
                }
                Decl::Struct { name, .. } => {
                    self.declared_type_names.insert(name.clone());
                }
                Decl::Enum { name, variants, .. } => {
                    self.declared_type_names.insert(name.clone());
                    for v in variants {
                        self.enum_variant_names.insert(v.name.clone());
                    }
                }
                _ => {}
            }
        }
    }

    // ---------------------------------------------------------------------
    // LEDGER ASSAULT-F6: receiver-directed method resolution.
    //
    // The capability layer sees the AST only, and every method table below
    // (`fn_capabilities`, the inference map, ...) is keyed by BARE method
    // name, so `PlainFormatter.run` was charged what the unrelated
    // `SecretLoader.run` needs. Every method is now ALSO filed under
    // `qkey(owner, method)`, and a method call whose receiver has a type that
    // its own function body proves (a typed parameter, `Self`, a `let` with
    // an annotation or a struct literal initializer, with EVERY binding of
    // that name in the function agreeing) is charged the owner's entry. The
    // bare-name entry stays the union over every method of the name and still
    // answers every call that is not resolved: a `dyn`, a generic bound, a
    // call result, a field, a name bound twice with different types. An entry
    // is never larger than the bare-name union, so the change can only turn a
    // rejection of a call on a proven type into an acceptance, never the
    // reverse; `resolve_method_receivers` and `collect_method_owners` say why
    // that acceptance is sound.
    // ---------------------------------------------------------------------

    /// The key under which the capability set of `method` as declared on the
    /// declared type `owner` is filed, beside the bare-name entry. `::` cannot
    /// occur in an identifier, so a qualified key never collides with the name
    /// of a function.
    fn qkey(owner: &str, method: &str) -> String {
        format!("{owner}::{method}")
    }

    /// The key a method CALL node is charged under: the qualified
    /// `(owner, method)` entry when `resolve_method_receivers` proved the
    /// receiver's declared type, the bare method name otherwise.
    fn method_caps_key(&self, call: &Expr, method: &str) -> String {
        match self.resolved_calls.get(&(call as *const Expr as usize)) {
            Some(owner) => Self::qkey(owner, method),
            None => method.to_string(),
        }
    }

    /// Record, once per module, which declared types answer which method names
    /// (`method_owners`), which structs/enums implement which trait
    /// (`trait_implementors`), and which method names must keep answering by
    /// the whole-name union (`unqualifiable_methods`). Needs
    /// `declared_type_names`, so it runs right after `collect_defined_fns`.
    ///
    /// For a receiver whose static type is the declared struct/enum `T` (never
    /// a `dyn`, a generic parameter or a trait, which are not in
    /// `declared_type_names` or are shadowed), a call `x.m()` dispatches
    /// statically to a method named `m` of an `impl` block whose target is `T`
    /// (inherent or trait impl: the type checker rejects a second `m` on one
    /// type, and the entries of several blocks are unioned anyway), or to a
    /// default body `m` of a trait that `T` implements. Those are exactly the
    /// `(T, m)` pairs recorded here. An `impl` whose target is a generic
    /// parameter (`impl<T> Tr for T`), a type alias or a trait is NOT filed
    /// under any one type: it can answer a call on a receiver of any declared
    /// type, so its method names (and, for a trait impl, every method name of
    /// that trait, defaults included) stay unqualifiable.
    fn collect_method_owners(&mut self, decls: &[Decl]) {
        // Every method name of each trait, and the default-bodied subset.
        let mut trait_methods: HashMap<String, Vec<String>> = HashMap::new();
        let mut trait_defaults: HashMap<String, Vec<String>> = HashMap::new();
        for d in decls {
            match d {
                Decl::Trait { name, methods, .. } => {
                    self.non_struct_type_names.insert(name.clone());
                    for m in methods {
                        if let Decl::Function {
                            name: mname, body, ..
                        } = m
                        {
                            trait_methods
                                .entry(name.clone())
                                .or_default()
                                .push(mname.clone());
                            if body.is_some() {
                                trait_defaults
                                    .entry(name.clone())
                                    .or_default()
                                    .push(mname.clone());
                            }
                        }
                    }
                }
                Decl::TypeAlias { name, .. } => {
                    self.non_struct_type_names.insert(name.clone());
                }
                Decl::Const { name, .. } => {
                    self.global_value_names.insert(name.clone());
                }
                _ => {}
            }
        }
        for d in decls {
            let Decl::Impl {
                target,
                trait_name,
                generics,
                methods,
                ..
            } = d
            else {
                continue;
            };
            let blanket = generics.iter().any(|g| g.name == *target)
                || self.non_struct_type_names.contains(target);
            if blanket {
                for m in methods {
                    if let Decl::Function { name, .. } = m {
                        self.unqualifiable_methods.insert(name.clone());
                    }
                }
                if let Some(all) = trait_name.as_ref().and_then(|t| trait_methods.get(t)) {
                    self.unqualifiable_methods.extend(all.iter().cloned());
                }
                continue;
            }
            if !self.declared_type_names.contains(target) {
                // A primitive, an array, a builtin: never the static type of a
                // struct/enum receiver.
                continue;
            }
            for m in methods {
                if let Decl::Function { name, .. } = m {
                    self.method_owners.insert((target.clone(), name.clone()));
                }
            }
            if let Some(tr) = trait_name {
                let implementors = self.trait_implementors.entry(tr.clone()).or_default();
                if !implementors.contains(target) {
                    implementors.push(target.clone());
                }
                if let Some(defaults) = trait_defaults.get(tr) {
                    for dm in defaults {
                        self.method_owners.insert((target.clone(), dm.clone()));
                    }
                }
            }
        }
    }

    /// The `MethodCtx` of the methods of `impl <target>`: filed under
    /// `(target, name)` only when `collect_method_owners` filed the block's
    /// methods under the target (a declared struct/enum that no generic
    /// parameter of the block, alias or trait shadows).
    fn impl_method_ctx(&self, target: &str, generics: &[kryos_ast::GenericParam]) -> MethodCtx {
        let qualifiable = self.declared_type_names.contains(target)
            && !self.non_struct_type_names.contains(target)
            && !generics.iter().any(|g| g.name == target);
        MethodCtx {
            self_owner: qualifiable.then(|| target.to_string()),
            generics: generics.iter().map(|g| g.name.clone()).collect(),
            qowners: if qualifiable {
                vec![target.to_string()]
            } else {
                Vec::new()
            },
        }
    }

    /// The `MethodCtx` of the methods of `trait <name>`: a default body or an
    /// annotated declaration feeds the `(implementor, method)` entry of every
    /// declared type that implements the trait.
    fn trait_method_ctx(&self, name: &str, generics: &[kryos_ast::GenericParam]) -> MethodCtx {
        MethodCtx {
            self_owner: None,
            generics: generics.iter().map(|g| g.name.clone()).collect(),
            qowners: self
                .trait_implementors
                .get(name)
                .cloned()
                .unwrap_or_default(),
        }
    }

    /// `collect_functions` with the context each function was declared in.
    /// Same traversal: every function with a body, in `impl` and `trait` blocks
    /// too (not actor handlers).
    fn collect_functions_ex<'a>(
        &self,
        decls: &'a [Decl],
        ctx: &MethodCtx,
        out: &mut Vec<FnEntry<'a>>,
    ) {
        for d in decls {
            match d {
                Decl::Function {
                    name,
                    annotations,
                    body: Some(b),
                    params,
                    generics,
                    ..
                } => out.push(FnEntry {
                    name: name.clone(),
                    annotated: Self::has_capabilities_annotation(annotations),
                    body: b,
                    params: params.as_slice(),
                    fn_generics: generics.as_slice(),
                    ctx: ctx.clone(),
                }),
                Decl::Impl {
                    target,
                    generics,
                    methods,
                    ..
                } => {
                    let ictx = self.impl_method_ctx(target, generics);
                    self.collect_functions_ex(methods, &ictx, out);
                }
                Decl::Trait {
                    name,
                    generics,
                    methods,
                    ..
                } => {
                    let tctx = self.trait_method_ctx(name, generics);
                    self.collect_functions_ex(methods, &tctx, out);
                }
                _ => {}
            }
        }
    }

    /// The declared struct/enum a type expression denotes as a method
    /// receiver, if it provably denotes exactly one: a plain or generic
    /// reference to a declared type that is not shadowed by a generic
    /// parameter in scope, a trait or an alias, `Self` inside an `impl` of a
    /// declared type, or a reference `&T` to either. A `dyn Trait`, an
    /// optional, an array, a function type, a pointer, a generic parameter
    /// and everything else is `None`.
    fn recv_type_of(
        &self,
        ty: &TypeExpr,
        generics: &HashSet<&str>,
        self_owner: Option<&str>,
    ) -> Option<String> {
        match ty {
            TypeExpr::Simple { name, .. } | TypeExpr::Generic { name, .. } => {
                if name == "Self" {
                    return self_owner.map(str::to_string);
                }
                if generics.contains(name.as_str())
                    || self.non_struct_type_names.contains(name)
                    || !self.declared_type_names.contains(name)
                {
                    return None;
                }
                Some(name.clone())
            }
            TypeExpr::Reference { inner, .. } => self.recv_type_of(inner, generics, self_owner),
            _ => None,
        }
    }

    /// The declared struct a struct literal `Name { .. }` builds, when the
    /// name denotes nothing else in scope.
    fn recv_struct_literal_type(&self, name: &str, generics: &HashSet<&str>) -> Option<String> {
        if generics.contains(name)
            || self.non_struct_type_names.contains(name)
            || self.enum_variant_names.contains(name)
            || !self.declared_type_names.contains(name)
        {
            return None;
        }
        Some(name.to_string())
    }

    /// The names of one function whose EVERY binding in the body agrees on one
    /// declared struct/enum, mapped to it. Flat and flow-insensitive on
    /// purpose: a name bound twice (shadowing, two branches, a loop variable,
    /// a lambda parameter, a `match`/`catch`/`select` binder, a destructuring
    /// pattern, the bare target of an assignment) with different types, or
    /// once with a type the function does not state, is dropped. A parameter
    /// counts as one binding, with its declared type; a name that is also a
    /// top-level `let` is dropped (before its local binding the name means the
    /// global). The walk is the exhaustive `walk_block_deep`, so no nested
    /// block, lambda, spawn or `deny!` body is skipped.
    fn build_recv_locals(
        &self,
        params: &[Param],
        fn_generics: &[kryos_ast::GenericParam],
        ctx: &MethodCtx,
        body: &kryos_ast::Block,
    ) -> HashMap<String, String> {
        use std::collections::hash_map::Entry;
        let generics: HashSet<&str> = ctx
            .generics
            .iter()
            .map(String::as_str)
            .chain(fn_generics.iter().map(|g| g.name.as_str()))
            .collect();
        let self_owner = ctx.self_owner.as_deref();
        // name -> Some(type) while every binding seen so far agrees, None once
        // two disagree or one is not a declared type.
        let state: std::cell::RefCell<HashMap<String, Option<String>>> =
            std::cell::RefCell::new(HashMap::new());
        let bind = |name: &str, ty: Option<String>| match state.borrow_mut().entry(name.to_string())
        {
            Entry::Occupied(mut e) => {
                if *e.get() != ty {
                    *e.get_mut() = None;
                }
            }
            Entry::Vacant(v) => {
                v.insert(ty);
            }
        };
        for p in params {
            let t = p
                .ty
                .as_ref()
                .and_then(|t| self.recv_type_of(t, &generics, self_owner));
            bind(&p.name, t);
        }
        walk_block_deep(
            body,
            &mut Vec::new(),
            &mut |s, _| match s {
                Stmt::Let {
                    name,
                    ty,
                    value,
                    pattern,
                    ..
                } => match pattern {
                    Some(p) => {
                        let mut names = HashSet::new();
                        Self::pattern_names(p, &mut names);
                        for n in &names {
                            bind(n, None);
                        }
                        bind(name, None);
                    }
                    None => {
                        let t = match (ty, value) {
                            (Some(t), _) => self.recv_type_of(t, &generics, self_owner),
                            (None, Some(Expr::StructLiteral { name: sname, .. })) => {
                                self.recv_struct_literal_type(sname, &generics)
                            }
                            _ => None,
                        };
                        bind(name, t);
                    }
                },
                Stmt::Assign {
                    target: Expr::Identifier { name, .. },
                    ..
                } => bind(name, None),
                Stmt::For { pattern, .. } => {
                    let mut names = HashSet::new();
                    Self::pattern_names(pattern, &mut names);
                    for n in &names {
                        bind(n, None);
                    }
                }
                Stmt::TryCatch { catch_name, .. } => bind(catch_name, None),
                Stmt::Select { branches, .. } => {
                    for b in branches {
                        bind(&b.pattern, None);
                    }
                }
                _ => {}
            },
            &mut |e, _| match e {
                Expr::Lambda { params, .. } => {
                    for p in params {
                        bind(&p.name, None);
                    }
                }
                Expr::MatchExpr { arms, .. } => {
                    for arm in arms {
                        let mut names = HashSet::new();
                        Self::pattern_names(&arm.pattern, &mut names);
                        for n in &names {
                            bind(n, None);
                        }
                    }
                }
                _ => {}
            },
        );
        state
            .into_inner()
            .into_iter()
            .filter_map(|(k, v)| v.map(|t| (k, t)))
            .filter(|(k, _)| !self.global_value_names.contains(k))
            .collect()
    }

    /// Fill `resolved_calls`: for every function with a body, every method call
    /// `x.m(..)` whose receiver is a bare identifier that `build_recv_locals`
    /// proved to be the declared type `T`, and for which `(T, m)` is a known
    /// method of `T` (`method_owners`) that no blanket impl can also answer
    /// (`unqualifiable_methods`).
    ///
    /// Why charging `(T, m)` instead of the bare-name union is sound: the type
    /// checker gives the call a static `Struct`/`Enum` receiver type, there is
    /// no subtyping between declared types (`dyn`, generic bounds and trait
    /// objects are the polymorphism, and a receiver of those types is never
    /// resolved here), so the call can only run a method `collect_method_owners`
    /// filed under `(T, m)`, and the entry of that pair is the union of every
    /// such method's declared or inferred capabilities. Keyed by the address
    /// of the call node, so an expression the checker clones or reads out of
    /// ANOTHER function's body (a literal returned by a factory, say) is never
    /// resolved against the wrong function's bindings: it is simply absent.
    fn resolve_method_receivers(&mut self, decls: &[Decl]) {
        let mut fns: Vec<FnEntry> = Vec::new();
        self.collect_functions_ex(decls, &MethodCtx::default(), &mut fns);
        let mut resolved: HashMap<usize, String> = HashMap::new();
        for f in &fns {
            let locals = self.build_recv_locals(f.params, f.fn_generics, &f.ctx, f.body);
            if locals.is_empty() {
                continue;
            }
            walk_block_deep(
                f.body,
                &mut Vec::new(),
                &mut |_, _| {},
                &mut |e, _| {
                    let Expr::MethodCall { object, method, .. } = e else {
                        return;
                    };
                    let Expr::Identifier { name, .. } = object.as_ref() else {
                        return;
                    };
                    let Some(owner) = locals.get(name) else {
                        return;
                    };
                    if self.method_owners.contains(&(owner.clone(), method.clone()))
                        && !self.unqualifiable_methods.contains(method)
                    {
                        resolved.insert(e as *const Expr as usize, owner.clone());
                    }
                },
            );
        }
        self.resolved_calls = resolved;
    }

    /// Whether a parameter's declared type is a function type (`fn(...) -> ...`).
    fn is_fn_typed(ty: &Option<TypeExpr>) -> bool {
        matches!(ty, Some(TypeExpr::Function { .. }))
    }

    /// Record every struct's field list (name -> [(field_name, field_type)])
    /// AND its generic parameter names in declaration order (name ->
    /// ["T", ...]). Feeds `is_fn_bearing_type` / `resolve_type_path` - the
    /// container-closure-laundering fix needs to know whether a struct type
    /// carries a function-typed field somewhere in its shape, INCLUDING when
    /// that field's declared type is a generic parameter (`List<T>`'s
    /// `data: [T]`) that a specific reference instantiates with a function
    /// type (`List<fn() -> str>`) - see `struct_fields_for`. Actor state
    /// fields are deliberately NOT included: an actor is a message-passing
    /// boundary, not a value ever passed around and drilled into like an
    /// ordinary struct (see `check_actor`'s own, separate handling).
    fn collect_struct_field_types(&mut self, decls: &[Decl]) {
        for d in decls {
            if let Decl::Struct { name, fields, generics, .. } = d {
                self.struct_field_types.insert(
                    name.clone(),
                    fields.iter().map(|f| (f.name.clone(), f.ty.clone())).collect(),
                );
                self.struct_generic_params
                    .insert(name.clone(), generics.iter().map(|g| g.name.clone()).collect());
            }
        }
    }

    /// `struct_name`'s field list with its OWN generic parameters
    /// substituted for `type_args` (positional, by declaration order), so a
    /// reference to `List<fn() -> str>`'s `data` field resolves to
    /// `[fn() -> str]`, not the raw declared `[T]`. Falls back to the
    /// UNSUBSTITUTED field list when the struct has no generic parameters,
    /// `type_args` is empty (a bare non-generic reference), or the arity
    /// doesn't line up (a partially-applied/malformed reference - `zip`
    /// simply stops at the shorter side, so this degrades gracefully rather
    /// than panicking).
    fn struct_fields_for(&self, struct_name: &str, type_args: &[TypeExpr]) -> Option<Vec<(String, TypeExpr)>> {
        let fields = self.struct_field_types.get(struct_name)?;
        if type_args.is_empty() {
            return Some(fields.clone());
        }
        let Some(generic_names) = self.struct_generic_params.get(struct_name) else {
            return Some(fields.clone());
        };
        if generic_names.is_empty() {
            return Some(fields.clone());
        }
        let subst: HashMap<&str, &TypeExpr> = generic_names
            .iter()
            .map(String::as_str)
            .zip(type_args.iter())
            .collect();
        Some(
            fields
                .iter()
                .map(|(n, t)| (n.clone(), Self::substitute_generic_type(t, &subst)))
                .collect(),
        )
    }

    /// Recursively replace every `TypeExpr::Simple { name, .. }` that names a
    /// key in `subst` with its substituted type. Used to instantiate a
    /// generic struct's declared field types (`T`, `[T]`, `map<K, T>`, ...)
    /// against the concrete type arguments at a specific reference.
    fn substitute_generic_type(ty: &TypeExpr, subst: &HashMap<&str, &TypeExpr>) -> TypeExpr {
        match ty {
            TypeExpr::Simple { name, .. } => match subst.get(name.as_str()) {
                Some(replacement) => (*replacement).clone(),
                None => ty.clone(),
            },
            TypeExpr::Generic { name, args, span } => TypeExpr::Generic {
                name: name.clone(),
                args: args.iter().map(|a| Self::substitute_generic_type(a, subst)).collect(),
                span: *span,
            },
            TypeExpr::Array { element, size, span } => TypeExpr::Array {
                element: Box::new(Self::substitute_generic_type(element, subst)),
                size: *size,
                span: *span,
            },
            TypeExpr::Tuple { elements, span } => TypeExpr::Tuple {
                elements: elements.iter().map(|e| Self::substitute_generic_type(e, subst)).collect(),
                span: *span,
            },
            TypeExpr::Function { params, ret, caps, span } => TypeExpr::Function {
                params: params.iter().map(|p| Self::substitute_generic_type(p, subst)).collect(),
                ret: Box::new(Self::substitute_generic_type(ret, subst)),
                caps: caps.clone(),
                span: *span,
            },
            TypeExpr::Optional { inner, span } => TypeExpr::Optional {
                inner: Box::new(Self::substitute_generic_type(inner, subst)),
                span: *span,
            },
            TypeExpr::Reference { inner, mutable, span } => TypeExpr::Reference {
                inner: Box::new(Self::substitute_generic_type(inner, subst)),
                mutable: *mutable,
                span: *span,
            },
            TypeExpr::Shared { inner, span } => TypeExpr::Shared {
                inner: Box::new(Self::substitute_generic_type(inner, subst)),
                span: *span,
            },
            TypeExpr::Weak { inner, span } => TypeExpr::Weak {
                inner: Box::new(Self::substitute_generic_type(inner, subst)),
                span: *span,
            },
            TypeExpr::Pointer { inner, mutable, span } => TypeExpr::Pointer {
                inner: Box::new(Self::substitute_generic_type(inner, subst)),
                mutable: *mutable,
                span: *span,
            },
            TypeExpr::DynTrait { .. } | TypeExpr::Inferred { .. } => ty.clone(),
        }
    }

    /// Whether a type could carry a function VALUE somewhere within its
    /// shape, reachable by field/index access - i.e. whether it is worth
    /// treating a parameter of this type as a "container candidate" for the
    /// `hot_params` container-invocation seed pass. `Function` itself
    /// qualifies (the pre-existing direct case); so does an array whose
    /// element type qualifies, a `map<K, V>` whose VALUE type qualifies, an
    /// `Option<T>` whose inner type qualifies, and a struct with at least one
    /// field whose type qualifies (recursively). `depth` bounds the
    /// recursion so a self-referential or mutually-recursive struct
    /// definition (`struct Node { next: Node }`) cannot loop forever; it is
    /// NOT needed for the separate field/index PATH walk in
    /// `resolve_type_path`, which is bounded by the actual (finite) access
    /// chain written in the source, not by the type graph.
    fn is_fn_bearing_type(&self, ty: &Option<TypeExpr>) -> bool {
        match ty {
            Some(t) => self.is_fn_bearing_type_inner(t, 0),
            None => false,
        }
    }

    /// Exhaustive over `TypeExpr` (structural guarantee - no wildcard arm;
    /// see `docs/capability-soundness.md` §3 "the structural guarantee").
    /// Adding a new `TypeExpr` variant to the AST fails this match at
    /// compile time until someone explicitly decides whether it can carry a
    /// function value, rather than silently falling through a `_ => false`
    /// that would misclassify a genuinely fn-bearing new type as safe.
    /// `DynTrait` and `Inferred` resolve to `true` (fail closed): a trait
    /// object's or an unresolved type's transitive shape cannot be proven
    /// NOT to carry a function value from here, and this helper's whole
    /// contract is "definitely does not carry a fn value" == `false`,
    /// everything else must be `true`.
    fn is_fn_bearing_type_inner(&self, ty: &TypeExpr, depth: u32) -> bool {
        if depth > 8 {
            // Recursion-depth bound, reached on a self-/mutually-recursive
            // struct graph (`struct Node { next: Node }`, `struct Tree {
            // kids: [Tree] }`) - these are common, legitimate, and almost
            // always NOT fn-bearing, so unlike every other branch in this
            // match, "false" here is the historically-measured-safe
            // default, not a soundness gap: a cycle that never crosses a
            // `Function` within 8 levels of DECLARED-type nesting (not
            // runtime depth - this walks the type graph, so a self-
            // referential type re-enters at the SAME logical depth on every
            // recursive field) has no way to introduce one at level 9 that
            // it didn't already have at level 8. Flipping this to `true`
            // was tried and reverted: it makes every self-referential
            // struct type "fn-bearing" purely from the depth cap, which
            // would force `all` on any actor state field of a recursive
            // struct type regardless of whether it holds a closure - 
            // measured as a large, unjustified false-positive class, not a
            // real closure escape.
            return false;
        }
        match ty {
            TypeExpr::Function { .. } => true,
            TypeExpr::Array { element, .. } => self.is_fn_bearing_type_inner(element, depth + 1),
            TypeExpr::Tuple { elements, .. } => elements
                .iter()
                .any(|e| self.is_fn_bearing_type_inner(e, depth + 1)),
            TypeExpr::Optional { inner, .. } => self.is_fn_bearing_type_inner(inner, depth + 1),
            TypeExpr::Reference { inner, .. } => self.is_fn_bearing_type_inner(inner, depth + 1),
            TypeExpr::Shared { inner, .. } => self.is_fn_bearing_type_inner(inner, depth + 1),
            TypeExpr::Weak { inner, .. } => self.is_fn_bearing_type_inner(inner, depth + 1),
            TypeExpr::Pointer { inner, .. } => self.is_fn_bearing_type_inner(inner, depth + 1),
            TypeExpr::Generic { name, args, .. } if (name == "map" || name == "Map") && args.len() == 2 => {
                self.is_fn_bearing_type_inner(&args[1], depth + 1)
            }
            TypeExpr::Simple { name, .. } => self
                .struct_fields_for(name, &[])
                .is_some_and(|fields| {
                    fields.iter().any(|(_, fty)| self.is_fn_bearing_type_inner(fty, depth + 1))
                }),
            TypeExpr::Generic { name, args, .. } => self
                .struct_fields_for(name, args)
                .is_some_and(|fields| {
                    fields.iter().any(|(_, fty)| self.is_fn_bearing_type_inner(fty, depth + 1))
                }),
            TypeExpr::DynTrait { .. } | TypeExpr::Inferred { .. } => true,
        }
    }

    /// Resolve the TYPE reached by walking `path` (a field/index access
    /// chain) starting from `ty`. Returns `None` if the path doesn't
    /// correspond to a real field/index chain on this type (an ordinary
    /// method call that happens to share a field's name, an index into a
    /// non-container, a drill through an opaque/unmodeled type, ...) - used
    /// to distinguish a genuine container-closure invocation from an
    /// ordinary method call before marking a parameter hot.
    ///
    /// A `Field(fname)` step that does NOT name a genuine struct field falls
    /// back to checking whether `fname` is a TRANSPARENT ACCESSOR METHOD
    /// (`transparent_accessor_paths` - `List.get`, `Stack.peek`,
    /// `Queue.front`, `Deque`'s accessors, and any user method shaped the
    /// same way): if so, that method's own self-relative path is spliced in
    /// and resolution continues against the SAME `ty` with the combined
    /// path. This is what makes `list.get(i)()` on a
    /// `std::collections::List<fn() -> str>` resolve exactly like
    /// `list.data[i]()` would, instead of "get" failing to match any real
    /// field on `List` and silently being treated as an ordinary,
    /// non-hot method call.
    fn resolve_type_path(&self, ty: &TypeExpr, path: &[PathStep]) -> Option<TypeExpr> {
        self.resolve_type_path_inner(ty, path, 0)
    }

    fn resolve_type_path_inner(&self, ty: &TypeExpr, path: &[PathStep], depth: u32) -> Option<TypeExpr> {
        if depth > 16 {
            return None;
        }
        let Some((head, rest)) = path.split_first() else {
            return Some(ty.clone());
        };
        match (head, ty) {
            (_, TypeExpr::Optional { inner, .. }) => self.resolve_type_path_inner(inner, path, depth + 1),
            (PathStep::Field(fname), TypeExpr::Simple { name, .. }) => {
                if let Some(fields) = self.struct_fields_for(name, &[]) {
                    if let Some((_, fty)) = fields.iter().find(|(n, _)| n == fname) {
                        return self.resolve_type_path_inner(&fty.clone(), rest, depth + 1);
                    }
                }
                let accessor_path = self
                    .transparent_accessor_paths
                    .get(&(name.clone(), fname.clone()))?;
                let mut combined = accessor_path.clone();
                combined.extend(rest.iter().cloned());
                self.resolve_type_path_inner(ty, &combined, depth + 1)
            }
            (PathStep::Field(fname), TypeExpr::Generic { name, args, .. }) => {
                if let Some(fields) = self.struct_fields_for(name, args) {
                    if let Some((_, fty)) = fields.iter().find(|(n, _)| n == fname) {
                        return self.resolve_type_path_inner(&fty.clone(), rest, depth + 1);
                    }
                }
                let accessor_path = self
                    .transparent_accessor_paths
                    .get(&(name.clone(), fname.clone()))?;
                let mut combined = accessor_path.clone();
                combined.extend(rest.iter().cloned());
                self.resolve_type_path_inner(ty, &combined, depth + 1)
            }
            (PathStep::Index, TypeExpr::Array { element, .. }) => {
                self.resolve_type_path_inner(element, rest, depth + 1)
            }
            (PathStep::Index, TypeExpr::Generic { name, args, .. })
                if (name == "map" || name == "Map") && args.len() == 2 =>
            {
                self.resolve_type_path_inner(&args[1], rest, depth + 1)
            }
            _ => None,
        }
    }

    /// Compute, for every user-defined method whose receiver parameter is
    /// literally named `self` and whose every RETURN-position expression
    /// (see `collect_return_exprs`) decomposes to the SAME self-rooted
    /// field/index chain, `(the method's OWN struct name, method name) ->`
    /// that self-relative `PathStep` chain (an accompanying branch that
    /// never returns - a bounds-check `throw` - is fine; every path that
    /// DOES return must agree). This is what lets a call through a
    /// `std::collections`-style accessor method (`list.get(i)`,
    /// `stack.peek()`, `queue.front()`, `deque.back()` - all of which are,
    /// in their entirety modulo a bounds guard, a bare
    /// `return self.<field>[...]` / `return self.<field>`) be recognized by
    /// `resolve_type_path` as reaching the same slot the field access it
    /// wraps would reach.
    ///
    /// Deliberately walks `Decl::Impl` directly (each method paired with its
    /// OWN `target` struct name) instead of reusing `fn_params`/
    /// `collect_functions` (both keyed by bare method name - the
    /// pre-existing modeling simplification `hot_params`/`fn_capabilities`
    /// already accept). A bare-name key here would be actively WRONG, not
    /// just imprecise: `List.get` and `Dict.get` both live in the SAME
    /// stdlib module and return DIFFERENT self-relative paths (`[data,
    /// Index]` vs `[store, Index]`) - verified live during development that
    /// a bare-name map lets `Dict.get` (declared later in the file) clobber
    /// `List.get`, silently breaking detection for `List<fn() -> str>`
    /// specifically, the flagship shape this fix targets.
    fn collect_transparent_accessor_paths(decls: &[Decl]) -> HashMap<(String, String), Vec<PathStep>> {
        let mut result = HashMap::new();
        Self::collect_transparent_accessor_paths_walk(decls, &mut result);
        result
    }

    fn collect_transparent_accessor_paths_walk(
        decls: &[Decl],
        result: &mut HashMap<(String, String), Vec<PathStep>>,
    ) {
        for d in decls {
            let Decl::Impl { target, methods, .. } = d else {
                continue;
            };
            for m in methods {
                let Decl::Function {
                    name: method_name,
                    params,
                    body: Some(body),
                    ..
                } = m
                else {
                    continue;
                };
                if params.first().map(|p| p.name.as_str()) != Some("self") {
                    continue;
                }
                let mut returns: Vec<&Expr> = Vec::new();
                Self::collect_return_exprs(body, &mut returns);
                if returns.is_empty() {
                    continue;
                }
                let mut agreed: Option<Vec<PathStep>> = None;
                let mut ok = true;
                for r in &returns {
                    let Some((root, path)) = Self::decompose_container_path(r) else {
                        ok = false;
                        break;
                    };
                    if root != "self" {
                        ok = false;
                        break;
                    }
                    match &agreed {
                        None => agreed = Some(path),
                        Some(existing) if *existing == path => {}
                        Some(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    if let Some(path) = agreed {
                        result.insert((target.clone(), method_name.clone()), path);
                    }
                }
            }
        }
    }

    /// Decompose an expression into `(root identifier name, path of
    /// field/index accesses from the root to `expr` itself)`, when `expr` is
    /// a chain of `FieldAccess`/`IndexAccess` rooted at a bare `Identifier`.
    /// `None` for any other shape (a call, a literal, a binary op, ...) - 
    /// those are not "a value read out of a container reachable from a bare
    /// name", so the container-invocation heuristic does not apply.
    fn decompose_container_path(expr: &Expr) -> Option<(&str, Vec<PathStep>)> {
        match expr {
            Expr::Identifier { name, .. } => Some((name.as_str(), Vec::new())),
            Expr::FieldAccess { object, field, .. } => {
                let (root, mut path) = Self::decompose_container_path(object)?;
                path.push(PathStep::Field(field.clone()));
                Some((root, path))
            }
            Expr::IndexAccess { object, .. } => {
                let (root, mut path) = Self::decompose_container_path(object)?;
                path.push(PathStep::Index);
                Some((root, path))
            }
            // `&x` / `*x` name the SAME storage as `x` -- they are transparent
            // indirections, not new roots -- so they must not interrupt the
            // path. Omitting them meant `(&holder).f()` / `(*holder).f()` fell
            // into the `_ => None` arm below and was therefore never gated at
            // all, while the identical call without the `&`/`*` was (LEDGER
            // item 37). Nothing else about the access chain changes, so the
            // path is passed straight through.
            Expr::Borrow { inner, .. } | Expr::Deref { inner, .. } => {
                Self::decompose_container_path(inner)
            }
            // NOTE (LEDGER items 30/32/33/34/35/36/38): this `None` is
            // load-bearing and currently WRONG in direction. It conflates two
            // very different answers -- "this expression provably needs no
            // authority" and "I cannot tell what this invokes" -- and every
            // caller reads it as the former. That is the single root behind
            // the remaining capability escapes: any callee shape not listed
            // above (a tuple-index call, a pipe, an `if`/`match` receiver, an
            // accessor-call receiver, an actor message parameter) resolves to
            // `None` and is silently ungated. Fixing it means returning an
            // explicit "unresolvable" that callers must treat as requiring
            // `all`, the same fail-closed stance `CapRow::Unknown` already
            // takes on the inference side. Do NOT paper over individual shapes
            // here without flipping that direction -- the last several rounds
            // did exactly that and each one just moved the escape to the next
            // syntactic dress.
            _ => None,
        }
    }

    /// Record every function/method's parameter list and declared return
    /// type, keyed by bare name (recursing into impl/trait methods and actor
    /// handlers). Feeds `hot_params` and `fn_return_closure_caps`.
    fn collect_fn_signatures(&mut self, decls: &[Decl]) {
        for d in decls {
            match d {
                Decl::Function {
                    name,
                    params,
                    ret_ty,
                    ..
                } => {
                    self.fn_params.insert(name.clone(), params.clone());
                    if let Some(rt) = ret_ty {
                        self.fn_ret_ty.insert(name.clone(), rt.clone());
                    }
                }
                Decl::Impl { methods, .. } | Decl::Trait { methods, .. } => {
                    self.collect_fn_signatures(methods);
                }
                Decl::Actor { handlers, .. } => {
                    for h in handlers {
                        self.fn_params.insert(h.name.clone(), h.params.clone());
                        if let Some(rt) = &h.ret_ty {
                            self.fn_ret_ty.insert(h.name.clone(), rt.clone());
                        }
                        self.actor_handler_names.insert(h.name.clone());
                    }
                }
                _ => {}
            }
        }
    }

    /// Every call site reachable inside `expr`: `(callee_bare_name, args,
    /// is_method_or_static)`. `args` never includes a method/static
    /// receiver, matching how `MethodCall`/`StaticMethodCall` already store
    /// them - callers translate an arg index to a `fn_params` index by
    /// adding 1 (for the leading `self`) when `is_method_or_static` is true.
    /// Used only for the STRUCTURAL hot-parameter analysis (which parameter
    /// POSITIONS are invoked/forwarded) - not for capability values.
    fn walk_calls_expr<'a>(expr: &'a Expr, out: &mut Vec<(&'a str, &'a [Expr], bool)>) {
        match expr {
            Expr::FnCall { callee, args, .. } => {
                if let Expr::Identifier { name, .. } = callee.as_ref() {
                    out.push((name.as_str(), args.as_slice(), false));
                }
                Self::walk_calls_expr(callee, out);
                for a in args {
                    Self::walk_calls_expr(a, out);
                }
            }
            Expr::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                out.push((method.as_str(), args.as_slice(), true));
                Self::walk_calls_expr(object, out);
                for a in args {
                    Self::walk_calls_expr(a, out);
                }
            }
            Expr::StaticMethodCall { method, args, .. } => {
                out.push((method.as_str(), args.as_slice(), true));
                for a in args {
                    Self::walk_calls_expr(a, out);
                }
            }
            Expr::FieldAccess { object, .. } => Self::walk_calls_expr(object, out),
            Expr::IndexAccess { object, index, .. } => {
                Self::walk_calls_expr(object, out);
                Self::walk_calls_expr(index, out);
            }
            Expr::BinaryOp { left, right, .. } => {
                Self::walk_calls_expr(left, out);
                Self::walk_calls_expr(right, out);
            }
            Expr::UnaryOp { operand, .. } => Self::walk_calls_expr(operand, out),
            Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
                for e in elements {
                    Self::walk_calls_expr(e, out);
                }
            }
            Expr::MapLiteral { entries, .. } => {
                for (k, v) in entries {
                    Self::walk_calls_expr(k, out);
                    Self::walk_calls_expr(v, out);
                }
            }
            Expr::StructLiteral { fields, .. } => {
                for (_, e) in fields {
                    Self::walk_calls_expr(e, out);
                }
            }
            Expr::Lambda { body, .. } => Self::walk_calls_expr(body, out),
            Expr::IfExpr {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                Self::walk_calls_expr(condition, out);
                Self::walk_calls_block(then_branch, out);
                if let Some(b) = else_branch {
                    Self::walk_calls_block(b, out);
                }
            }
            Expr::MatchExpr { subject, arms, .. } => {
                Self::walk_calls_expr(subject, out);
                for arm in arms {
                    Self::walk_calls_expr(&arm.body, out);
                    if let Some(g) = &arm.guard {
                        Self::walk_calls_expr(g, out);
                    }
                }
            }
            Expr::PipeExpr { left, right, .. } => {
                Self::walk_calls_expr(left, out);
                Self::walk_calls_expr(right, out);
            }
            Expr::Borrow { inner, .. }
            | Expr::Deref { inner, .. }
            | Expr::SharedExpr { inner, .. }
            | Expr::MoveExpr { inner, .. }
            | Expr::WeakExpr { inner, .. } => Self::walk_calls_expr(inner, out),
            Expr::ComptimeBlock { body, .. }
            | Expr::QuantumBlock { body, .. }
            | Expr::UnsafeBlock { body, .. } => Self::walk_calls_block(body, out),
            Expr::Cast { expr, .. } => Self::walk_calls_expr(expr, out),
            Expr::Block { block, .. } => Self::walk_calls_block(block, out),
            Expr::Await { value, .. } => Self::walk_calls_expr(value, out),
            Expr::RangeExpr { start, end, .. } => {
                if let Some(s) = start {
                    Self::walk_calls_expr(s, out);
                }
                if let Some(e) = end {
                    Self::walk_calls_expr(e, out);
                }
            }
            Expr::InterpolatedString { parts, .. } => {
                for part in parts {
                    if let kryos_ast::StringPart::Expr(e) = part {
                        Self::walk_calls_expr(e, out);
                    }
                }
            }
            Expr::Identifier { .. }
            | Expr::IntLiteral { .. }
            | Expr::FloatLiteral { .. }
            | Expr::StringLiteral { .. }
            | Expr::CharLiteral { .. }
            | Expr::BoolLiteral { .. }
            | Expr::NoneLiteral { .. } => {}
        }
    }

    fn walk_calls_block<'a>(block: &'a kryos_ast::Block, out: &mut Vec<(&'a str, &'a [Expr], bool)>) {
        for stmt in &block.stmts {
            Self::walk_calls_stmt(stmt, out);
        }
    }

    fn walk_calls_stmt<'a>(stmt: &'a Stmt, out: &mut Vec<(&'a str, &'a [Expr], bool)>) {
        match stmt {
            Stmt::Let { value, .. } => {
                if let Some(e) = value {
                    Self::walk_calls_expr(e, out);
                }
            }
            Stmt::Assign { value, target, .. } => {
                Self::walk_calls_expr(target, out);
                Self::walk_calls_expr(value, out);
            }
            Stmt::Return { value, .. } => {
                if let Some(e) = value {
                    Self::walk_calls_expr(e, out);
                }
            }
            Stmt::If {
                condition,
                then_block,
                elif_clauses,
                else_block,
                ..
            } => {
                Self::walk_calls_expr(condition, out);
                Self::walk_calls_block(then_block, out);
                for (cond, block) in elif_clauses {
                    Self::walk_calls_expr(cond, out);
                    Self::walk_calls_block(block, out);
                }
                if let Some(block) = else_block {
                    Self::walk_calls_block(block, out);
                }
            }
            Stmt::For { iterable, body, .. } => {
                Self::walk_calls_expr(iterable, out);
                Self::walk_calls_block(body, out);
            }
            Stmt::While {
                condition, body, ..
            } => {
                Self::walk_calls_expr(condition, out);
                Self::walk_calls_block(body, out);
            }
            Stmt::Expr { expr, .. } => Self::walk_calls_expr(expr, out),
            Stmt::Spawn { expr, .. } => Self::walk_calls_expr(expr, out),
            Stmt::TryCatch {
                try_block,
                catch_block,
                ..
            } => {
                Self::walk_calls_block(try_block, out);
                Self::walk_calls_block(catch_block, out);
            }
            Stmt::Throw { expr, .. } => Self::walk_calls_expr(expr, out),
            Stmt::Select { branches, timeout, .. } => {
                for branch in branches {
                    Self::walk_calls_expr(&branch.channel, out);
                    Self::walk_calls_block(&branch.body, out);
                }
                // The timeout is a branch like any other: its body runs, and
                // its duration is an expression that can call anything. All
                // four Select arms in this file destructured `{ branches, .. }`
                // and dropped it, so nothing in the capability pass ever saw
                // either -- a gated builtin in a `timeout N => { }` body ran
                // with no capability declared anywhere, in all three modes
                // (tests/security/attack_select_timeout_body_zero_cap.kry).
                if let Some(t) = timeout {
                    Self::walk_calls_expr(&t.duration_ms, out);
                    Self::walk_calls_block(&t.body, out);
                }
            }
            Stmt::DenyBlock { body, .. } => Self::walk_calls_block(body, out),
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
        }
    }

    /// Every CONTAINER-shaped invocation anywhere in `expr`, reduced to
    /// `(root identifier the access chain is rooted at, the field/index PATH
    /// from that root to the invoked slot)` - see `decompose_container_path`
    /// / `PathStep`. Mirrors `walk_calls_expr`'s full traversal (so no call
    /// site is missed) but reconstructs the WHOLE access chain instead of a
    /// bare callee name, which is what lets `compute_hot_params` check,
    /// against the root's own declared type (`resolve_type_path`), whether a
    /// given path actually terminates in a function-typed slot before
    /// marking it hot. A `MethodCall` is speculatively included (`method`
    /// treated as a trailing `Field` step) because the parser cannot
    /// distinguish `reg.reader()` (a struct field holding a closure) from an
    /// ordinary `reg.some_method()` at parse time (see the parser's own
    /// comment on this ambiguity) - `resolve_type_path` rejects the ones
    /// that don't actually resolve to a function-typed slot, so an ordinary
    /// method call never gets misclassified as hot.
    fn walk_container_calls_expr<'a>(expr: &'a Expr, out: &mut Vec<(&'a str, Vec<PathStep>)>) {
        match expr {
            Expr::FnCall { callee, args, .. } => {
                if let Some((root, path)) = Self::decompose_container_path(callee) {
                    if !path.is_empty() {
                        out.push((root, path));
                    }
                }
                Self::walk_container_calls_expr(callee, out);
                for a in args {
                    Self::walk_container_calls_expr(a, out);
                }
            }
            Expr::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                if let Some((root, mut path)) = Self::decompose_container_path(object) {
                    path.push(PathStep::Field(method.clone()));
                    out.push((root, path));
                }
                Self::walk_container_calls_expr(object, out);
                for a in args {
                    Self::walk_container_calls_expr(a, out);
                }
            }
            Expr::StaticMethodCall { args, .. } => {
                for a in args {
                    Self::walk_container_calls_expr(a, out);
                }
            }
            Expr::FieldAccess { object, .. } => Self::walk_container_calls_expr(object, out),
            Expr::IndexAccess { object, index, .. } => {
                Self::walk_container_calls_expr(object, out);
                Self::walk_container_calls_expr(index, out);
            }
            Expr::BinaryOp { left, right, .. } => {
                Self::walk_container_calls_expr(left, out);
                Self::walk_container_calls_expr(right, out);
            }
            Expr::UnaryOp { operand, .. } => Self::walk_container_calls_expr(operand, out),
            Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
                for e in elements {
                    Self::walk_container_calls_expr(e, out);
                }
            }
            Expr::MapLiteral { entries, .. } => {
                for (k, v) in entries {
                    Self::walk_container_calls_expr(k, out);
                    Self::walk_container_calls_expr(v, out);
                }
            }
            Expr::StructLiteral { fields, .. } => {
                for (_, e) in fields {
                    Self::walk_container_calls_expr(e, out);
                }
            }
            Expr::Lambda { body, .. } => Self::walk_container_calls_expr(body, out),
            Expr::IfExpr {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                Self::walk_container_calls_expr(condition, out);
                Self::walk_container_calls_block(then_branch, out);
                if let Some(b) = else_branch {
                    Self::walk_container_calls_block(b, out);
                }
            }
            Expr::MatchExpr { subject, arms, .. } => {
                Self::walk_container_calls_expr(subject, out);
                for arm in arms {
                    Self::walk_container_calls_expr(&arm.body, out);
                    if let Some(g) = &arm.guard {
                        Self::walk_container_calls_expr(g, out);
                    }
                }
            }
            Expr::PipeExpr { left, right, .. } => {
                Self::walk_container_calls_expr(left, out);
                Self::walk_container_calls_expr(right, out);
            }
            Expr::Borrow { inner, .. }
            | Expr::Deref { inner, .. }
            | Expr::SharedExpr { inner, .. }
            | Expr::MoveExpr { inner, .. }
            | Expr::WeakExpr { inner, .. } => Self::walk_container_calls_expr(inner, out),
            Expr::ComptimeBlock { body, .. }
            | Expr::QuantumBlock { body, .. }
            | Expr::UnsafeBlock { body, .. } => Self::walk_container_calls_block(body, out),
            Expr::Cast { expr, .. } => Self::walk_container_calls_expr(expr, out),
            Expr::Block { block, .. } => Self::walk_container_calls_block(block, out),
            Expr::Await { value, .. } => Self::walk_container_calls_expr(value, out),
            Expr::RangeExpr { start, end, .. } => {
                if let Some(s) = start {
                    Self::walk_container_calls_expr(s, out);
                }
                if let Some(e) = end {
                    Self::walk_container_calls_expr(e, out);
                }
            }
            Expr::InterpolatedString { parts, .. } => {
                for part in parts {
                    if let kryos_ast::StringPart::Expr(e) = part {
                        Self::walk_container_calls_expr(e, out);
                    }
                }
            }
            Expr::Identifier { .. }
            | Expr::IntLiteral { .. }
            | Expr::FloatLiteral { .. }
            | Expr::StringLiteral { .. }
            | Expr::CharLiteral { .. }
            | Expr::BoolLiteral { .. }
            | Expr::NoneLiteral { .. } => {}
        }
    }

    fn walk_container_calls_block<'a>(block: &'a kryos_ast::Block, out: &mut Vec<(&'a str, Vec<PathStep>)>) {
        for stmt in &block.stmts {
            Self::walk_container_calls_stmt(stmt, out);
        }
    }

    fn walk_container_calls_stmt<'a>(stmt: &'a Stmt, out: &mut Vec<(&'a str, Vec<PathStep>)>) {
        match stmt {
            Stmt::Let { value, .. } => {
                if let Some(e) = value {
                    Self::walk_container_calls_expr(e, out);
                }
            }
            Stmt::Assign { value, target, .. } => {
                Self::walk_container_calls_expr(target, out);
                Self::walk_container_calls_expr(value, out);
            }
            Stmt::Return { value, .. } => {
                if let Some(e) = value {
                    Self::walk_container_calls_expr(e, out);
                }
            }
            Stmt::If {
                condition,
                then_block,
                elif_clauses,
                else_block,
                ..
            } => {
                Self::walk_container_calls_expr(condition, out);
                Self::walk_container_calls_block(then_block, out);
                for (cond, block) in elif_clauses {
                    Self::walk_container_calls_expr(cond, out);
                    Self::walk_container_calls_block(block, out);
                }
                if let Some(block) = else_block {
                    Self::walk_container_calls_block(block, out);
                }
            }
            Stmt::For { iterable, body, .. } => {
                Self::walk_container_calls_expr(iterable, out);
                Self::walk_container_calls_block(body, out);
            }
            Stmt::While {
                condition, body, ..
            } => {
                Self::walk_container_calls_expr(condition, out);
                Self::walk_container_calls_block(body, out);
            }
            Stmt::Expr { expr, .. } => Self::walk_container_calls_expr(expr, out),
            Stmt::Spawn { expr, .. } => Self::walk_container_calls_expr(expr, out),
            Stmt::TryCatch {
                try_block,
                catch_block,
                ..
            } => {
                Self::walk_container_calls_block(try_block, out);
                Self::walk_container_calls_block(catch_block, out);
            }
            Stmt::Throw { expr, .. } => Self::walk_container_calls_expr(expr, out),
            Stmt::Select { branches, timeout, .. } => {
                for branch in branches {
                    Self::walk_container_calls_expr(&branch.channel, out);
                    Self::walk_container_calls_block(&branch.body, out);
                }
                if let Some(t) = timeout {
                    Self::walk_container_calls_expr(&t.duration_ms, out);
                    Self::walk_container_calls_block(&t.body, out);
                }
            }
            Stmt::DenyBlock { body, .. } => Self::walk_container_calls_block(body, out),
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
        }
    }

    /// Append every actor message handler's `(name, false, body)` so the
    /// STRUCTURAL closure-flow passes (`compute_hot_params`,
    /// `compute_fn_return_closure_caps`) see handler bodies too - a handler
    /// with a fn-typed parameter that it invokes must mark that parameter
    /// hot exactly like an ordinary function, or a closure laundered through
    /// an actor message is invisible to the fix (see
    /// `tests/security/cap_escape_closure_launder_actor.kry`).
    ///
    /// Deliberately NOT folded into `collect_functions` itself: that helper
    /// also feeds `compute_inferred_capabilities`, which has its own,
    /// separate, already-correct handling of actor ceilings (`check_actor`
    /// checks each handler body directly against the actor's OWN declared
    /// scope) - adding handlers there would let a handler's inferred set
    /// leak into `fn_capabilities` and risk widening actor call-site checks
    /// unrelated to this fix. This helper's `false` "not annotated" tag is
    /// meaningful ONLY to the two structural passes above, which don't
    /// special-case annotation at all.
    fn collect_actor_handler_bodies<'a>(
        decls: &'a [Decl],
        out: &mut Vec<(String, bool, &'a kryos_ast::Block, &'a [Param])>,
    ) {
        for d in decls {
            if let Decl::Actor { handlers, .. } = d {
                for h in handlers {
                    out.push((h.name.clone(), false, &h.body, h.params.as_slice()));
                }
            }
        }
    }

    /// Compute, for every function name, the set of PARAMETER INDICES that
    /// are invoked anywhere in the whole program, each mapped to the set of
    /// field/index PATHS (see `PathStep`) through which they are invoked - 
    /// either DIRECTLY (`p(...)`, empty path) or via a CONTAINER drill
    /// (`p.field(...)`, `p[i](...)`, or a chain of these - non-empty path,
    /// the residual this closes, LEDGER item 1) - or by being FORWARDED as a
    /// bare argument into another (transitively) hot parameter position of a
    /// different call. A monotone fixed point over a finite lattice
    /// (function x parameter-index x path triples, drawn from the finite set
    /// of field names and index steps that actually appear in the source),
    /// so it terminates.
    ///
    /// This is the structural half of the closure-laundering fix: it never
    /// looks at what capability the forwarded value carries, only at WHICH
    /// positions (and, for containers, which paths) in the call graph a
    /// closure gets invoked. `std::iter::map`'s callback parameter is hot
    /// (its body calls it directly); `map` itself still requires nothing
    /// extra - only a CALL to `map` with a SPECIFIC closure argument does
    /// (see `accumulate_hot_extra_caps`), which is what keeps ordinary HOF
    /// usage annotation-free instead of cascading.
    fn compute_hot_params(
        &self,
        decls: &[Decl],
    ) -> HashMap<String, HashMap<usize, HashSet<Vec<PathStep>>>> {
        let mut fns: Vec<(String, bool, &kryos_ast::Block, &[Param])> = Vec::new();
        Self::collect_functions(decls, &mut fns);
        Self::collect_actor_handler_bodies(decls, &mut fns);

        let mut hot: HashMap<String, HashMap<usize, HashSet<Vec<PathStep>>>> = HashMap::new();

        // Seed A: a function's own fn-typed parameter invoked DIRECTLY - 
        // records the EMPTY path (the parameter's own value IS the closure).
        for (name, _annotated, body, params) in &fns {
            let mut calls: Vec<(&str, &[Expr], bool)> = Vec::new();
            Self::walk_calls_block(body, &mut calls);
            for (i, p) in params.iter().enumerate() {
                if !Self::is_fn_typed(&p.ty) {
                    continue;
                }
                if calls
                    .iter()
                    .any(|(cname, _args, is_method)| !is_method && *cname == p.name)
                {
                    hot.entry(name.clone())
                        .or_default()
                        .entry(i)
                        .or_default()
                        .insert(Vec::new());
                }
            }
        }

        // Seed B: a function's own CONTAINER-typed parameter (struct field /
        // array element / map value / nested combination) whose contents are
        // invoked via a field/index access chain - the residual this closes.
        for (name, _annotated, body, params) in &fns {
            let mut occurrences: Vec<(&str, Vec<PathStep>)> = Vec::new();
            Self::walk_container_calls_block(body, &mut occurrences);
            for (i, p) in params.iter().enumerate() {
                let Some(ty) = &p.ty else { continue };
                for (root, path) in &occurrences {
                    if *root != p.name {
                        continue;
                    }
                    if matches!(self.resolve_type_path(ty, path), Some(TypeExpr::Function { .. })) {
                        hot.entry(name.clone())
                            .or_default()
                            .entry(i)
                            .or_default()
                            .insert(path.clone());
                    }
                }
            }
        }

        // Propagate: forwarding a fn-typed/container-typed parameter as a
        // bare argument into another (already-known-hot) parameter
        // position. The forwarded value is unchanged (a bare identifier
        // forward, not a further field/index drill), so the callee's own
        // recorded PATHS at that position carry over verbatim.
        loop {
            let mut changed = false;
            for (name, _annotated, body, params) in &fns {
                let mut calls: Vec<(&str, &[Expr], bool)> = Vec::new();
                Self::walk_calls_block(body, &mut calls);
                for (i, p) in params.iter().enumerate() {
                    if !self.is_fn_bearing_type(&p.ty) {
                        continue;
                    }
                    for (cname, cargs, is_method) in &calls {
                        // An actor handler's `MethodCall`-shaped dispatch has
                        // NO receiver slot in its own `params` (unlike a
                        // struct `impl` method, which requires an explicit
                        // `self` as `params[0]`) - see `actor_handler_names`.
                        let has_self_offset = *is_method && self.has_receiver_slot(cname);
                        let offset = if has_self_offset { 1usize } else { 0usize };
                        for (j, a) in cargs.iter().enumerate() {
                            if let Expr::Identifier { name: an, .. } = a {
                                if an == &p.name {
                                    let idx = j + offset;
                                    let forwarded: Option<HashSet<Vec<PathStep>>> =
                                        hot.get(*cname).and_then(|m| m.get(&idx)).cloned();
                                    if let Some(paths) = forwarded {
                                        let entry = hot
                                            .entry(name.clone())
                                            .or_default()
                                            .entry(i)
                                            .or_default();
                                        let before = entry.len();
                                        entry.extend(paths);
                                        if entry.len() != before {
                                            changed = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }

        hot
    }

    /// Compute `hot_param_companions` (see its field doc for the full
    /// rationale): for every function's own DIRECTLY-invoked (Seed-A-style)
    /// fn-typed parameter, and for every argument POSITION passed at each of
    /// that function's OWN internal call sites which invoke it, the OTHER
    /// own parameter (by index) and path the argument expression actually
    /// decomposes to via `decompose_container_path` -- real, per-declaration
    /// data flow, never a guess from declared type shape. `None` at a
    /// position means no single companion could be proven (multiple
    /// disagreeing internal call sites, or an argument expression that
    /// doesn't decompose to another of the SAME function's own parameters at
    /// all) -- callers of this map must treat `None` as unresolvable, not as
    /// "no capability needed".
    fn compute_hot_param_companions(
        &self,
        decls: &[Decl],
    ) -> HotParamCompanions {
        let mut fns: Vec<(String, bool, &kryos_ast::Block, &[Param])> = Vec::new();
        Self::collect_functions(decls, &mut fns);
        Self::collect_actor_handler_bodies(decls, &mut fns);

        let mut result: HotParamCompanions = HashMap::new();

        for (name, _annotated, body, params) in &fns {
            let mut calls: Vec<(&str, &[Expr], bool)> = Vec::new();
            Self::walk_calls_block(body, &mut calls);
            for (i, p) in params.iter().enumerate() {
                if !Self::is_fn_typed(&p.ty) {
                    continue;
                }
                // Every DIRECT invocation of THIS parameter, bare-call-shaped
                // (matching Seed A's own detection), within the SAME body.
                let sites: Vec<&[Expr]> = calls
                    .iter()
                    .filter(|(cname, _args, is_method)| !is_method && *cname == p.name)
                    .map(|(_, args, _)| *args)
                    .collect();
                if sites.is_empty() {
                    continue;
                }
                let max_arity = sites.iter().map(|a| a.len()).max().unwrap_or(0);
                let mut per_slot: Vec<Option<(usize, Vec<PathStep>)>> = vec![None; max_arity];
                for (slot, per_slot_entry) in per_slot.iter_mut().enumerate() {
                    let mut candidate: Option<(usize, Vec<PathStep>)> = None;
                    let mut ok = true;
                    for site in &sites {
                        let Some(arg_expr) = site.get(slot) else {
                            ok = false;
                            break;
                        };
                        let Some((root, path)) = Self::decompose_container_path(arg_expr) else {
                            ok = false;
                            break;
                        };
                        let Some(comp_idx) = params
                            .iter()
                            .position(|q| q.name == root && q.name != p.name)
                        else {
                            ok = false;
                            break;
                        };
                        match &candidate {
                            None => candidate = Some((comp_idx, path)),
                            Some((ci, cp)) if *ci == comp_idx && *cp == path => {}
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        *per_slot_entry = candidate;
                    }
                }
                result.entry(name.clone()).or_default().insert(i, per_slot);
            }
        }

        result
    }

    /// Every RETURN-position expression in `block`: explicit `return expr`
    /// statements (recursing through if/for/while/try-catch so a return
    /// nested in a branch still counts), plus the block's own trailing tail
    /// expression (a best-effort implicit-return heuristic - nested tail
    /// positions inside a branch used as the function's overall value, e.g.
    /// a trailing `if/else` with no final `return`, are NOT covered; explicit
    /// `return` is the documented/preferred style, so this is a deliberately
    /// bounded approximation, not full control-flow return analysis).
    fn collect_return_exprs<'a>(block: &'a kryos_ast::Block, out: &mut Vec<&'a Expr>) {
        let last_idx = block.stmts.len().checked_sub(1);
        for (i, stmt) in block.stmts.iter().enumerate() {
            match stmt {
                Stmt::Return { value: Some(e), .. } => out.push(e),
                Stmt::If {
                    then_block,
                    elif_clauses,
                    else_block,
                    ..
                } => {
                    Self::collect_return_exprs(then_block, out);
                    for (_, b) in elif_clauses {
                        Self::collect_return_exprs(b, out);
                    }
                    if let Some(b) = else_block {
                        Self::collect_return_exprs(b, out);
                    }
                }
                Stmt::For { body, .. } | Stmt::While { body, .. } => {
                    Self::collect_return_exprs(body, out)
                }
                Stmt::TryCatch {
                    try_block,
                    catch_block,
                    ..
                } => {
                    Self::collect_return_exprs(try_block, out);
                    Self::collect_return_exprs(catch_block, out);
                }
                Stmt::Expr { expr, .. } if Some(i) == last_idx => out.push(expr),
                _ => {}
            }
        }
    }

    /// Merge two `ClosureCapsResult`s discovered for the SAME function's
    /// different return paths. `Known` sets union (both paths are equally
    /// real); anything else disagreeing collapses to `Unknown` (sound: a
    /// function whose return authority isn't uniformly resolvable is treated
    /// as opaque, never silently narrowed).
    fn merge_closure_caps(a: ClosureCapsResult, b: ClosureCapsResult) -> ClosureCapsResult {
        match (a, b) {
            (ClosureCapsResult::Known(x), ClosureCapsResult::Known(y)) => {
                ClosureCapsResult::Known(x.union(&y))
            }
            (ClosureCapsResult::DependsOnParam(x), ClosureCapsResult::DependsOnParam(y))
                if x == y =>
            {
                ClosureCapsResult::DependsOnParam(x)
            }
            _ => ClosureCapsResult::Unknown,
        }
    }

    /// Resolve the statically-known authority carried by an expression that
    /// evaluates to a first-class FUNCTION VALUE.
    ///
    /// - A lambda literal's authority is its body's own capability
    ///   requirement (reuses `collect_caps_expr`, the same computation
    ///   already trusted for ordinary inference).
    /// - A `let`-bound local resolves through `local_caps` (see
    ///   `build_local_closure_caps`).
    /// - One of the CURRENT function's own fn-typed parameters resolves to
    ///   `DependsOnParam` - deferred to the current function's own call
    ///   sites (see `hot_params`), never charged here.
    /// - A reference to a NAMED function/builtin hands out that function's
    ///   own (declared/inferred) capability set - the existing rule already
    ///   enforced at the reference site by `check_builtin_value_ref`.
    /// - A call to a function with a known `fn_return_closure_caps` entry
    ///   resolves through it (recursing into the ACTUAL argument when the
    ///   callee's return depends on one of ITS OWN parameters - a simple
    ///   passthrough function).
    /// - Everything else (array/map/struct-field reads, method calls,
    ///   conditionals, ...) is `Unknown` - the sound, conservative default.
    #[allow(clippy::too_many_arguments)]
    fn resolve_closure_caps(
        &self,
        expr: &Expr,
        working: &HashMap<String, CapabilitySet>,
        fn_return_caps: &HashMap<String, ClosureCapsResult>,
        local_caps: &HashMap<String, ClosureCapsResult>,
        local_container_lits: &HashMap<String, Expr>,
        own_params: &HashSet<String>,
    ) -> ClosureCapsResult {
        match expr {
            // NOTE: passes an empty container-literal map for the lambda's
            // OWN body, not the enclosing function's `local_container_lits`.
            // A lambda literal's body is a single EXPRESSION (no `let`
            // statements of its own - see `Expr::Lambda`), so there is
            // nothing new to build here; the narrow gap this leaves (an
            // inline lambda argument's body itself drilling into an
            // ENCLOSING container local, e.g. `zero_cap_tool(|| reg.reader())`)
            // is not one of the shapes this fix targets (LEDGER item 1 is
            // about a container VALUE flowing through a parameter/local, not
            // a fresh closure literal referencing one from its lexical
            // scope) and falls back to the existing sound `Unknown` default.
            //
            // TRANSPARENT-FORWARDING LAMBDA: an inline callback whose ONLY
            // capability-relevant behavior is invoking its OWN bound
            // parameter (`|f| f()`, `|f| f(10)`) -- the shape `map`/`filter`/
            // any elementwise HOF needs when the array being mapped holds
            // CLOSURES rather than plain data (a plugin/tool registry). Such
            // a lambda carries no authority OF ITS OWN; its authority is
            // whatever gets bound to its own parameter at each invocation,
            // which is determined by the ENCLOSING CALL, not by this lambda.
            // Detected the same way Seed A detects a NAMED function's own
            // hot parameter (a bare call to the param's own name); resolved
            // to `DependsOnParam(<the LAMBDA's own param name>)`, which the
            // call-site resolver (`accumulate_hot_extra_caps`) distinguishes
            // from the ENCLOSING function's own hot parameter (already
            // `own_params`-gated there) by checking whether the name is even
            // IN `own_params` -- if not, it must belong to this argument
            // lambda's own scope, whose real binding at runtime is
            // determined by the callee's body, not by this call site's
            // argument shapes; provenance can't be proven here, so the FULL
            // capability set is charged (see `accumulate_hot_extra_caps`'s
            // `DependsOnParam` arm -- a prior shape-matching relief mechanism
            // here was removed as unsound; see the ledger for why).
            Expr::Lambda { params, body, .. } => {
                // NOTE: an inline lambda's fn-typed parameter is almost
                // always UNANNOTATED (`|f| f(10)`, not `|f: fn(i64)->i64|
                // f(10)`) -- its real type is inferred from context (the
                // HOF's own signature). So, unlike a NAMED function's own
                // parameters (where `is_fn_typed` on the DECLARED type is
                // exact), candidacy here is "any of this lambda's own bound
                // parameter names", filtered down to the ones actually
                // invoked directly in the body below -- not gated on a type
                // annotation that is normally absent.
                let lambda_own_params: HashSet<String> =
                    params.iter().map(|p| p.name.clone()).collect();
                let mut calls: Vec<(&str, &[Expr], bool)> = Vec::new();
                Self::walk_calls_expr(body, &mut calls);
                if !lambda_own_params.is_empty() {
                    let hot_own_param = lambda_own_params.iter().find(|pname| {
                        calls
                            .iter()
                            .any(|(cname, _args, is_method)| !is_method && *cname == pname.as_str())
                    });
                    if let Some(hot_p) = hot_own_param {
                        let mut ext_own_params = own_params.clone();
                        ext_own_params.extend(lambda_own_params.iter().cloned());
                        self.structural_lambda_eval_depth
                            .set(self.structural_lambda_eval_depth.get() + 1);
                        let body_caps = self.collect_caps_expr(
                            body,
                            working,
                            &ext_own_params,
                            local_caps,
                            &HashMap::new(),
                            &HashMap::new(),
                        );
                        self.structural_lambda_eval_depth
                            .set(self.structural_lambda_eval_depth.get() - 1);
                        if body_caps.is_empty() {
                            return ClosureCapsResult::DependsOnParam(hot_p.clone());
                        }
                        return ClosureCapsResult::Known(body_caps);
                    }
                }
                // CAPTURED-HOT-PARAMETER CASE (closes LEDGER item 10, the
                // "wrapper closure" trust-model bypass - see
                // `tests/security/cap_escape_closure_wraps_closure.kry` and
                // `docs/capability-soundness.md` invariant 7-captured). A
                // lambda literal that is itself RETURNED from an enclosing
                // function and directly calls one of THAT function's own
                // fn-typed parameters (captured by closure, not one of the
                // lambda's OWN params - `fn wrap_once(inner: fn()->str) ->
                // fn()->str { return || inner() }`) used to fall straight
                // through to the generic `collect_caps_expr` fallback below.
                // `collect_caps_expr` computes "what does running this code
                // require", where a call to a fn-typed OWN parameter is
                // correctly deferred to zero (`hot_params`'s whole point - 
                // `wrap_once` itself must stay capability-free so ordinary
                // HOF wrapping isn't blanket-denied). That deferral is sound
                // for code that runs INLINE as part of the enclosing
                // function's own call - but this body does NOT run inline:
                // it is captured into a fresh closure VALUE that escapes
                // (returned, then invoked independently at a wholly
                // separate call site later). Treating that escaping value's
                // own requirement as the same "zero, deferred" answer
                // silently drops the deferral's other half - nothing ever
                // resolves it against the real argument, because the
                // eventual call site (`wrapped()`) has no syntactic link
                // back to `wrap_once(reader)`'s argument at all. Fix:
                // recognize this shape explicitly and resolve to
                // `DependsOnParam` against the ENCLOSING function's own
                // parameter, exactly like the lambda's-own-param case above
                // - `resolve_closure_caps`'s `FnCall` arm already knows how
                // to follow a `DependsOnParam` result back through
                // `fn_params`/the actual call-site argument (this is what
                // makes `wrap_once(reader)` correctly resolve to `reader`'s
                // real authority once this fires).
                let captured_hot_param = own_params.iter().find(|pname| {
                    !lambda_own_params.contains(pname.as_str())
                        && calls
                            .iter()
                            .any(|(cname, _args, is_method)| !is_method && *cname == pname.as_str())
                });
                if let Some(hot_p) = captured_hot_param {
                    let body_caps = self.collect_caps_expr(
                        body,
                        working,
                        own_params,
                        local_caps,
                        &HashMap::new(),
                        &HashMap::new(),
                    );
                    if body_caps.is_empty() {
                        return ClosureCapsResult::DependsOnParam(hot_p.clone());
                    }
                    // The body needs BOTH the deferred captured-parameter
                    // authority AND some additional statically-known
                    // capability. `ClosureCapsResult` has no variant that
                    // represents "Known(X) unioned with a deferred
                    // DependsOnParam" - rather than silently dropping
                    // either half (which is exactly the class of bug this
                    // fix closes), fail closed: unknown must mean `all`,
                    // never a guess (invariant 22).
                    return ClosureCapsResult::Unknown;
                }
                ClosureCapsResult::Known(self.collect_caps_expr(
                    body,
                    working,
                    own_params,
                    local_caps,
                    &HashMap::new(),
                    &HashMap::new(),
                ))
            }
            Expr::Identifier { name, .. } => {
                if let Some(r) = local_caps.get(name) {
                    return r.clone();
                }
                if own_params.contains(name) {
                    return ClosureCapsResult::DependsOnParam(name.clone());
                }
                // 1.4.1 verifier round 36 (V36-2): inside an actor handler a bare
                // name that is a fn-bearing state field reads the FIELD, not a
                // same-named function or builtin (the type checker and lowering
                // resolve it that way). Its value was written by some earlier
                // dispatch and cannot be traced, so it fails closed like
                // `self.<field>` does. Before this, `let f = apply` then `f(..)`
                // was charged the global `apply`'s (empty) set and ran the
                // field's closure with no capability.
                if self.current_actor_fn_state_fields.contains(name.as_str()) {
                    return ClosureCapsResult::Unknown;
                }
                if self.defined_fns.contains(name) {
                    // If `name` ITSELF has a hot parameter (it forwards a
                    // caller-supplied fn-value into a call, directly or
                    // through a container path -- e.g. `fn invoke(f: fn() ->
                    // str) -> str { return f() }`), a bare reference to
                    // `name` as an unapplied VALUE carries authority that
                    // depends on whatever it is EVENTUALLY called with --
                    // which isn't known here (this is `name` being handed
                    // onward, e.g. `map(tools, invoke)`, not `name` being
                    // called with a concrete argument). Attributing it
                    // `working[name]`'s OWN declared/inferred set (which
                    // only reflects gated BUILTINS `name` calls directly,
                    // never what its hot parameter might carry) silently
                    // drops that dependency -- verified live: passing a
                    // privileged closure through `tools` into `map(tools,
                    // invoke)` leaked the secret with NO capability required
                    // before this check existed. Fall back to the sound
                    // `Unknown` -> `Capability::All` default instead of
                    // asserting a value we cannot actually vouch for. A
                    // named function with NO hot parameters of its own (the
                    // overwhelming majority -- any plain predicate/mapper
                    // passed to `std::iter`) is unaffected: this only
                    // engages for a function that is ITSELF a caller-supplied-
                    // closure invoker being forwarded as a first-class value.
                    if self.hot_params.get(name).is_some_and(|m| !m.is_empty()) {
                        return ClosureCapsResult::Unknown;
                    }
                    return ClosureCapsResult::Known(
                        working.get(name).cloned().unwrap_or_else(CapabilitySet::empty),
                    );
                }
                if let Some(cap) = required_capability_for_builtin(name) {
                    let mut s = CapabilitySet::empty();
                    s.insert(cap);
                    return ClosureCapsResult::Known(s);
                }
                ClosureCapsResult::Unknown
            }
            Expr::FnCall { callee, args, .. } => {
                match callee.as_ref() {
                    Expr::Identifier { name, .. } => {
                        // The callee may be a LOCAL bound to a fn-returning
                        // expression rather than a named function -- a
                        // curried intermediate step (`let step2 =
                        // step1(2)`). `local_caps` already holds the fully
                        // resolved authority for such a local (computed when
                        // its own `let` was processed); check it BEFORE
                        // `fn_return_caps` (which is keyed by function name
                        // and knows nothing about locals), matching the
                        // local-shadows-function convention used elsewhere
                        // in this file.
                        if let Some(r) = local_caps.get(name) {
                            return r.clone();
                        }
                        match fn_return_caps.get(name) {
                            Some(ClosureCapsResult::Known(c)) => ClosureCapsResult::Known(c.clone()),
                            Some(ClosureCapsResult::DependsOnParam(pname)) => {
                                let Some(params) = self.fn_params.get(name) else {
                                    return ClosureCapsResult::Unknown;
                                };
                                let Some(idx) = params.iter().position(|p| &p.name == pname) else {
                                    return ClosureCapsResult::Unknown;
                                };
                                match args.get(idx) {
                                    Some(arg) => self.resolve_closure_caps(
                                        arg, working, fn_return_caps, local_caps, local_container_lits, own_params,
                                    ),
                                    None => ClosureCapsResult::Unknown,
                                }
                            }
                            _ => ClosureCapsResult::Unknown,
                        }
                    }
                    // A CURRIED/chained call (`f(a)(b)`): the callee of THIS
                    // call is itself another call. Peel one layer at a time
                    // by recursing -- sound because `fn_return_closure_caps`
                    // (via `collect_caps_expr`'s `Lambda` arm, which already
                    // unions a lambda's FULL nested body into one flat
                    // requirement regardless of how many closures it is
                    // nested inside) already over-approximates a curried
                    // function's return authority at the FIRST resolution
                    // step, so each further application can safely reuse the
                    // same resolved value rather than needing its own.
                    Expr::FnCall { .. } | Expr::MethodCall { .. } | Expr::StaticMethodCall { .. } => {
                        self.resolve_closure_caps(callee, working, fn_return_caps, local_caps, local_container_lits, own_params)
                    }
                    // Exhaustive over `Expr` - every OTHER shape a call's
                    // callee sub-expression could syntactically be
                    // (`(cond ? f1 : f2)()`, `arr[pick()]()` reached via a
                    // non-Identifier root, a literal used nonsensically as
                    // a callee, ...) has no special resolution here and
                    // falls to the sound default. See the structural-
                    // guarantee note on the outer match below - this list
                    // is deliberately spelled out rather than a wildcard so
                    // a new `Expr` variant fails to compile here until
                    // someone decides it.
                    Expr::IntLiteral { .. }
                    | Expr::FloatLiteral { .. }
                    | Expr::StringLiteral { .. }
                    | Expr::InterpolatedString { .. }
                    | Expr::CharLiteral { .. }
                    | Expr::BoolLiteral { .. }
                    | Expr::NoneLiteral { .. }
                    | Expr::FieldAccess { .. }
                    | Expr::IndexAccess { .. }
                    | Expr::BinaryOp { .. }
                    | Expr::UnaryOp { .. }
                    | Expr::ArrayLiteral { .. }
                    | Expr::TupleLiteral { .. }
                    | Expr::MapLiteral { .. }
                    | Expr::StructLiteral { .. }
                    | Expr::Lambda { .. }
                    | Expr::IfExpr { .. }
                    | Expr::MatchExpr { .. }
                    | Expr::RangeExpr { .. }
                    | Expr::PipeExpr { .. }
                    | Expr::Borrow { .. }
                    | Expr::Deref { .. }
                    | Expr::SharedExpr { .. }
                    | Expr::MoveExpr { .. }
                    | Expr::WeakExpr { .. }
                    | Expr::ComptimeBlock { .. }
                    | Expr::QuantumBlock { .. }
                    | Expr::UnsafeBlock { .. }
                    | Expr::Cast { .. }
                    | Expr::Block { .. }
                    | Expr::Await { .. } => ClosureCapsResult::Unknown,
                }
            }
            // STRUCTURAL GUARANTEE (see docs/capability-soundness.md §3
            // "the structural guarantee"): this outer match is exhaustive
            // over `Expr` with NO wildcard arm, deliberately. Every value-
            // producing expression FORM this checker does not have a
            // precise resolver for is spelled out here explicitly, routed
            // to the fail-closed `Unknown` default (which every caller of
            // this function turns into `Capability::All`). This is
            // load-bearing: if a future `Expr` variant is added to the AST
            // (a new literal kind, a new control-flow form, a new capture
            // form, ...) and it is capable of producing or laundering a
            // function value, this match FAILS TO COMPILE until a human
            // explicitly adds an arm and decides whether it needs a real
            // resolver or is safe to leave on the fail-closed default - 
            // converting "we forgot a shape" from a silent security hole
            // into a build error. Do not collapse this back into `_ => ...`
            // even though the RUNTIME behavior would be identical today;
            // the whole point is the compile-time forcing function for
            // whoever adds the next variant.
            // LEDGER item 20: `object.method` where `method` is a registered
            // TRANSPARENT PASSTHROUGH ACCESSOR (`transparent_accessor_paths`
            // -- the same mechanism `resolve_type_path` already uses for
            // `list.get(i)()` on a container-typed PARAMETER) on `object`'s
            // real, locally-tracked struct type resolves the SAME way a
            // direct field read through the accessor's own self-relative
            // path would. This is what lets `holder.get()()`, a value bound
            // to a local first (`let g = holder.get()  g()`), and a curried
            // chain (`holder.get()(x)`) all resolve to the closure's REAL
            // authority instead of the fail-closed `Unknown` default below
            // -- which every other MethodCall shape (an unresolvable root,
            // no matching registered accessor, an ordinary non-passthrough
            // method) still correctly falls through to.
            Expr::MethodCall { object, method, .. } => {
                match self.transparent_accessor_call_path(object, method, local_container_lits) {
                    Some((root, full_path)) => {
                        let root_expr = Expr::Identifier {
                            name: root.to_string(),
                            span: Span::DUMMY,
                        };
                        self.resolve_container_path_caps(
                            &root_expr,
                            &full_path,
                            working,
                            fn_return_caps,
                            local_caps,
                            local_container_lits,
                            own_params,
                        )
                    }
                    None => ClosureCapsResult::Unknown,
                }
            }
            Expr::IntLiteral { .. }
            | Expr::FloatLiteral { .. }
            | Expr::StringLiteral { .. }
            | Expr::InterpolatedString { .. }
            | Expr::CharLiteral { .. }
            | Expr::BoolLiteral { .. }
            | Expr::NoneLiteral { .. }
            | Expr::FieldAccess { .. }
            | Expr::IndexAccess { .. }
            | Expr::BinaryOp { .. }
            | Expr::UnaryOp { .. }
            | Expr::StaticMethodCall { .. }
            | Expr::ArrayLiteral { .. }
            | Expr::TupleLiteral { .. }
            | Expr::MapLiteral { .. }
            | Expr::StructLiteral { .. }
            | Expr::IfExpr { .. }
            | Expr::MatchExpr { .. }
            | Expr::RangeExpr { .. }
            | Expr::PipeExpr { .. }
            | Expr::Borrow { .. }
            | Expr::Deref { .. }
            | Expr::SharedExpr { .. }
            | Expr::MoveExpr { .. }
            | Expr::WeakExpr { .. }
            | Expr::ComptimeBlock { .. }
            | Expr::QuantumBlock { .. }
            | Expr::UnsafeBlock { .. }
            | Expr::Cast { .. }
            | Expr::Block { .. }
            | Expr::Await { .. } => ClosureCapsResult::Unknown,
        }
    }

    /// Resolve the statically-known authority carried by the value reached
    /// by walking `path` (a field/index access chain - see `PathStep`) into
    /// `expr`. This is the CONTAINER counterpart of `resolve_closure_caps`
    /// (which it delegates to once `path` is exhausted - at that point
    /// `expr` denotes the closure value itself, the pre-existing case).
    ///
    /// - A `StructLiteral` + a leading `Field(name)` step descends into the
    ///   named field's expression (or `Unknown` if the literal doesn't
    ///   explicitly write that field - a defaulted field's value can't be
    ///   read back statically).
    /// - An `ArrayLiteral`/`MapLiteral` + a leading `Index` step is
    ///   INDEX-INSENSITIVE by design (see `PathStep::Index`): it unions the
    ///   result over EVERY element/value in the literal, so any write
    ///   contributes and an empty literal resolves to `Known(empty)` (no
    ///   element can ever be invoked at runtime - it would panic first).
    /// - An `Identifier` resolves through `local_container_lits` (a `let
    ///   reg = Registry { .. }` binding, see `build_local_container_lits`),
    ///   or to `DependsOnParam` if it names one of the CURRENT function's own
    ///   parameters (the container was itself received as a parameter and is
    ///   being read/forwarded - deferred to this function's own call sites,
    ///   mirroring the direct fn-typed-parameter case).
    /// - Anything else (a function call returning a container, a
    ///   conditionally-selected container, a container read out of ANOTHER
    ///   container, ...) is `Unknown` - the same sound, documented fallback
    ///   used for every other unresolvable shape; see LEDGER item 1 for why
    ///   these particular shapes are out of scope (the container must be
    ///   built from a LITERAL, directly or via a local alias, to be traced).
    #[allow(clippy::too_many_arguments)]
    fn resolve_container_path_caps(
        &self,
        expr: &Expr,
        path: &[PathStep],
        working: &HashMap<String, CapabilitySet>,
        fn_return_caps: &HashMap<String, ClosureCapsResult>,
        local_caps: &HashMap<String, ClosureCapsResult>,
        local_container_lits: &HashMap<String, Expr>,
        own_params: &HashSet<String>,
    ) -> ClosureCapsResult {
        // V36-8: a cyclic provenance walk (see `container_path_depth`) fails
        // closed instead of overflowing the stack.
        let depth = self.container_path_depth.get();
        if depth >= 64 {
            return ClosureCapsResult::Unknown;
        }
        self.container_path_depth.set(depth + 1);
        let r = self.resolve_container_path_caps_inner(
            expr,
            path,
            working,
            fn_return_caps,
            local_caps,
            local_container_lits,
            own_params,
        );
        self.container_path_depth.set(depth);
        r
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_container_path_caps_inner(
        &self,
        expr: &Expr,
        path: &[PathStep],
        working: &HashMap<String, CapabilitySet>,
        fn_return_caps: &HashMap<String, ClosureCapsResult>,
        local_caps: &HashMap<String, ClosureCapsResult>,
        local_container_lits: &HashMap<String, Expr>,
        own_params: &HashSet<String>,
    ) -> ClosureCapsResult {
        let Some((head, rest)) = path.split_first() else {
            return self.resolve_closure_caps(expr, working, fn_return_caps, local_caps, local_container_lits, own_params);
        };
        // STRUCTURAL GUARANTEE (see docs/capability-soundness.md §3 "the
        // structural guarantee"): exhaustive over `Expr`, no wildcard arm - 
        // same rationale as `resolve_closure_caps`'s outer match. `head`
        // (a `PathStep`, a 2-variant internal helper type - not itself an
        // AST form a program can add to) is handled as a nested condition
        // WITHIN the three container-literal arms rather than as a second
        // dimension of the outer match, so this stays a genuine per-`Expr`-
        // variant enumeration instead of a much larger, less legible cross
        // product; an unmatched `(head, expr)` COMBINATION (e.g. an `Index`
        // step into a `StructLiteral`, or a `Field` step into an
        // `ArrayLiteral`/`MapLiteral` - not a valid program shape, but not
        // provably unreachable from this function's own signature either)
        // still falls to `Unknown`, explicitly, inside the relevant arm.
        match expr {
            Expr::StructLiteral { fields, .. } => match head {
                PathStep::Field(fname) => match fields.iter().find(|(n, _)| n == fname) {
                    Some((_, fexpr)) => self.resolve_container_path_caps(
                        fexpr, rest, working, fn_return_caps, local_caps, local_container_lits, own_params,
                    ),
                    None => ClosureCapsResult::Unknown,
                },
                PathStep::Index => ClosureCapsResult::Unknown,
            },
            Expr::ArrayLiteral { elements, .. } => match head {
                PathStep::Index => Self::merge_all(elements.iter().map(|el| {
                    self.resolve_container_path_caps(
                        el, rest, working, fn_return_caps, local_caps, local_container_lits, own_params,
                    )
                })),
                PathStep::Field(_) => ClosureCapsResult::Unknown,
            },
            Expr::MapLiteral { entries, .. } => match head {
                PathStep::Index => Self::merge_all(entries.iter().map(|(_, vexpr)| {
                    self.resolve_container_path_caps(
                        vexpr, rest, working, fn_return_caps, local_caps, local_container_lits, own_params,
                    )
                })),
                PathStep::Field(_) => ClosureCapsResult::Unknown,
            },
            Expr::Identifier { name, .. } => {
                if let Some(lit) = local_container_lits.get(name) {
                    // Clone to release the borrow of `local_container_lits`
                    // before recursing back into it.
                    let lit = lit.clone();
                    return self.resolve_container_path_caps(
                        &lit, path, working, fn_return_caps, local_caps, local_container_lits, own_params,
                    );
                }
                if own_params.contains(name) {
                    return ClosureCapsResult::DependsOnParam(name.clone());
                }
                ClosureCapsResult::Unknown
            }
            // Every remaining `Expr` variant reached as a container-path
            // root/intermediate (a function-call return, a conditionally-
            // selected container, a tuple/struct-literal field that isn't a
            // struct-literal-shaped sub-expression, ...) has no precise
            // resolver and falls to the sound `Unknown` default - spelled
            // out explicitly rather than a wildcard, per the structural
            // guarantee above.
            Expr::IntLiteral { .. }
            | Expr::FloatLiteral { .. }
            | Expr::StringLiteral { .. }
            | Expr::InterpolatedString { .. }
            | Expr::CharLiteral { .. }
            | Expr::BoolLiteral { .. }
            | Expr::NoneLiteral { .. }
            | Expr::FieldAccess { .. }
            | Expr::IndexAccess { .. }
            | Expr::BinaryOp { .. }
            | Expr::UnaryOp { .. }
            | Expr::FnCall { .. }
            | Expr::MethodCall { .. }
            | Expr::StaticMethodCall { .. }
            | Expr::TupleLiteral { .. }
            | Expr::Lambda { .. }
            | Expr::IfExpr { .. }
            | Expr::MatchExpr { .. }
            | Expr::RangeExpr { .. }
            | Expr::PipeExpr { .. }
            | Expr::Borrow { .. }
            | Expr::Deref { .. }
            | Expr::SharedExpr { .. }
            | Expr::MoveExpr { .. }
            | Expr::WeakExpr { .. }
            | Expr::ComptimeBlock { .. }
            | Expr::QuantumBlock { .. }
            | Expr::UnsafeBlock { .. }
            | Expr::Cast { .. }
            | Expr::Block { .. }
            | Expr::Await { .. } => ClosureCapsResult::Unknown,
        }
    }

    /// Fold an iterator of per-element/per-value `ClosureCapsResult`s into
    /// one combined result via `merge_closure_caps`, treating an EMPTY
    /// iterator (an empty array/map literal) as `Known(empty)` - no element
    /// exists to carry any authority, and none could ever be invoked at
    /// runtime without panicking first.
    fn merge_all(results: impl Iterator<Item = ClosureCapsResult>) -> ClosureCapsResult {
        results
            .fold(None, |acc, r| {
                Some(match acc {
                    None => r,
                    Some(prev) => Self::merge_closure_caps(prev, r),
                })
            })
            .unwrap_or_else(|| ClosureCapsResult::Known(CapabilitySet::empty()))
    }

    /// Best-effort, FLAT (not lexical-scope-precise: two `let`s of the same
    /// name in disjoint `if`/`else` branches collide in the same map, the
    /// later one winning) collection of every `let name = expr` binding's
    /// resolved closure authority within `block`, processed in textual
    /// order so a local can reference an EARLIER local. Used by
    /// `resolve_closure_caps`'s `Identifier` arm to trace a closure through
    /// a local variable (`let reader = make_secret_reader(path)`).
    fn build_local_closure_caps(
        &self,
        block: &kryos_ast::Block,
        working: &HashMap<String, CapabilitySet>,
        fn_return_caps: &HashMap<String, ClosureCapsResult>,
        own_params: &HashSet<String>,
        local_container_lits: &HashMap<String, Expr>,
    ) -> HashMap<String, ClosureCapsResult> {
        let mut locals = HashMap::new();
        self.build_local_closure_caps_block(block, working, fn_return_caps, own_params, local_container_lits, &mut locals);
        locals
    }

    /// Union a binding's authority into `name`'s entry.
    ///
    /// The map is flat and flow-insensitive, so a name can hold any of the
    /// values bound to it anywhere in the function; a later binding must not
    /// be able to hide behind an earlier one, and an earlier one must not be
    /// replaced by a later one either. `merge_closure_caps` unions two known
    /// sets and falls to `Unknown` (which this file maps to `all`) for any
    /// pair it cannot represent.
    fn record_local_caps(
        locals: &mut HashMap<String, ClosureCapsResult>,
        name: &str,
        r: ClosureCapsResult,
    ) {
        let merged = match locals.remove(name) {
            Some(prev) => Self::merge_closure_caps(prev, r),
            None => r,
        };
        locals.insert(name.to_string(), merged);
    }

    fn build_local_closure_caps_block(
        &self,
        block: &kryos_ast::Block,
        working: &HashMap<String, CapabilitySet>,
        fn_return_caps: &HashMap<String, ClosureCapsResult>,
        own_params: &HashSet<String>,
        local_container_lits: &HashMap<String, Expr>,
        locals: &mut HashMap<String, ClosureCapsResult>,
    ) {
        macro_rules! rec {
            ($e:expr) => {
                self.build_local_closure_caps_expr($e, working, fn_return_caps, own_params, local_container_lits, locals)
            };
        }
        for stmt in &block.stmts {
            match stmt {
                Stmt::Let { name, value: Some(v), pattern, .. } => {
                    if let Some(p) = pattern {
                        self.build_local_closure_caps_pattern(p, working, fn_return_caps, own_params, local_container_lits, locals);
                    }
                    // A nested NAMED function (`fn adder(y) { .. }` declared
                    // inside another function's body) desugars to exactly
                    // this shape -- `let adder = fn(y) { .. }` -- in the
                    // parser (`parse_inner_fn`). Its own body may itself
                    // contain further `let`s (including further nested
                    // functions), which need to be in THIS SAME flat map
                    // BEFORE resolving `v`'s own capability below, so that a
                    // direct call to one of them from within the lambda's
                    // own body (`return adder(10)`) resolves when THIS
                    // lambda's (`make_adder`'s) own requirement is computed,
                    // instead of falling through to the fail-closed `Unknown`
                    // default. Flattening nested scopes into one map is
                    // consistent with this function's existing "best-effort,
                    // not scope-precise" design; the recursion handles
                    // arbitrary nesting depth.
                    // A `let x = { .. }` BLOCK-TAIL-VALUE initializer
                    // (gotcha #3's documented idiom) can itself `let`-bind a
                    // closure and call it as its own tail expression -- same
                    // gap and same fix as the bare-block-statement case
                    // above: recurse into the block's inner statements
                    // before computing `v`'s own capability below, so a
                    // closure defined inside the block is registered in
                    // `locals` before any call to it (inside the same
                    // block) is resolved by the real per-call checker.
                    // A lambda initializer is walked ONCE, below, AFTER its own
                    // name holds the self-recursion placeholder: walking it here
                    // first resolves a call back through the name (`let f = |n|
                    // { .. handlers[0] .. }` with `handlers[0] = f`) before `f`
                    // is known, and the union keeps that `Unknown` (measured:
                    // concurrency_smoke closure_lock_reentrant_no_hang, accepted
                    // on master, rejected by the first cut of the exhaustive walk).
                    if !matches!(v, Expr::Lambda { .. }) {
                        self.build_local_closure_caps_expr(v, working, fn_return_caps, own_params, local_container_lits, locals);
                    }
                    if let Expr::Lambda { params, body, .. } = v {
                        // A self-recursive nested named function (`fn nfact(n)
                        // { return n * nfact(n - 1) }`, desugared to `let
                        // nfact = fn(n) { .. }`) calls ITS OWN name from
                        // inside its own body. Pre-register an optimistic
                        // `Known(empty)` placeholder for `name` BEFORE
                        // recursing into the body, so the self-reference
                        // resolves to something instead of `Unknown` (which
                        // would otherwise require `all` for the extremely
                        // common named-recursion idiom). This is a narrow,
                        // sound-enough approximation consistent with this
                        // function's existing "best-effort, not scope-precise"
                        // design: it can under-count ONLY the capability
                        // carried by the recursive call itself (a purely
                        // internal self-reference, never external caller-
                        // supplied authority), while any OTHER gated builtin
                        // the function calls directly is still counted
                        // normally via the real `r` computed below, which
                        // OVERWRITES this placeholder once known.
                        locals.insert(name.clone(), ClosureCapsResult::Known(CapabilitySet::empty()));
                        for p in params {
                            if let Some(d) = &p.default {
                                self.build_local_closure_caps_expr(d, working, fn_return_caps, own_params, local_container_lits, locals);
                            }
                        }
                        // A lambda whose whole body is one `match`/`if`
                        // parses with that expression as the body (no
                        // block), so walk it as an expression.
                        self.build_local_closure_caps_expr(body, working, fn_return_caps, own_params, local_container_lits, locals);
                    }
                    // A closure/fn-value read OUT of a container via a
                    // field/index chain and bound to a local (`let f =
                    // m["k"]`), as opposed to invoked immediately
                    // (`m["k"]()`, already resolved precisely at the CALL
                    // site by `resolve_direct_invoke_caps`/
                    // `resolve_method_field_invoke_caps`) -- resolve it the
                    // SAME way at BIND time, via `resolve_container_path_caps`,
                    // so a later direct call through the local (`f()`) finds
                    // its real (possibly EMPTY) authority instead of falling
                    // through to the fail-closed `Unknown` default just
                    // because of the extra level of local-variable
                    // indirection. Only engages for a genuine field/index
                    // chain (non-empty path); a bare identifier alias still
                    // goes through the existing `resolve_closure_caps` path
                    // below, unchanged.
                    let r = match Self::decompose_container_path(v) {
                        Some((root, path)) if !path.is_empty() => {
                            let root_expr = Expr::Identifier {
                                name: root.to_string(),
                                span: Span::DUMMY,
                            };
                            self.resolve_container_path_caps(
                                &root_expr,
                                &path,
                                working,
                                fn_return_caps,
                                &*locals,
                                local_container_lits,
                                own_params,
                            )
                        }
                        _ => self.resolve_closure_caps(v, working, fn_return_caps, &*locals, local_container_lits, own_params),
                    };
                    Self::record_local_caps(locals, name, r);
                }
                // A plain reassignment of a name this map already holds.
                //
                // The map is keyed by bare name and written ONLY by `let`, so
                // a reassignment used to be invisible: the entry from the
                // initializer was a snapshot, trusted at every later call
                // site of that name. `let f = <pure>` followed by
                // `f = <privileged>` therefore charged the PURE set at `f()`,
                // which is how a closure holding `fs:read` ran inside a
                // `deny!(fs:read)` block (four shapes of this one root:
                // tests/security/attack_deny_bare_closure_reassign_escape.kry,
                // assault_round2_strip_reassigned_local_deny.kry,
                // attack_reassign_local_defeats_hotparam.kry,
                // attack_round3_trycatch_deny_narrowed_catch.kry).
                //
                // Every binding of a name now UNIONS into its entry, which is
                // the sound reading of a flat flow-insensitive map: a call
                // through the name is charged for any closure the name can
                // hold at that point. Union rather than Unknown deliberately
                // -- charging `all` for any reassigned name over-rejects an
                // ordinary registry of pure closures (measured: 7 of the 259
                // ecosystem programs and two of this gate's own no-cascade
                // controls), while a union keeps a pure-only name pure.
                Stmt::Assign {
                    target: Expr::Identifier { name, .. },
                    value,
                    ..
                } => {
                    // The right-hand side can itself hold statements
                    // (`f = match n { 1 => { g = reader  g } .. }`).
                    rec!(value);
                    let r = self.resolve_closure_caps(
                        value,
                        working,
                        fn_return_caps,
                        &*locals,
                        local_container_lits,
                        own_params,
                    );
                    Self::record_local_caps(locals, name, r);
                }
                // A `deny!` body is where a laundered closure is USED, so a
                // binding made inside one has to be visible: `let mut f =
                // <pure>` outside, `f = reader` INSIDE the block, then `f()`
                // charged the pure set because this builder never walked
                // into the block (tests/security/
                // attack_deny_bare_closure_reassign_escape.kry). The block's
                // own narrowing is enforced elsewhere (check_deny_block);
                // this map only needs to know what the name can hold.
                Stmt::DenyBlock { body, .. } => {
                    self.build_local_closure_caps_block(body, working, fn_return_caps, own_params, local_container_lits, locals);
                }
                Stmt::If {
                    condition,
                    then_block,
                    elif_clauses,
                    else_block,
                    ..
                } => {
                    rec!(condition);
                    self.build_local_closure_caps_block(then_block, working, fn_return_caps, own_params, local_container_lits, locals);
                    for (c, b) in elif_clauses {
                        rec!(c);
                        self.build_local_closure_caps_block(b, working, fn_return_caps, own_params, local_container_lits, locals);
                    }
                    if let Some(b) = else_block {
                        self.build_local_closure_caps_block(b, working, fn_return_caps, own_params, local_container_lits, locals);
                    }
                }
                Stmt::For { pattern, iterable, body, .. } => {
                    self.build_local_closure_caps_pattern(pattern, working, fn_return_caps, own_params, local_container_lits, locals);
                    rec!(iterable);
                    self.build_local_closure_caps_block(body, working, fn_return_caps, own_params, local_container_lits, locals)
                }
                Stmt::While { condition, body, .. } => {
                    rec!(condition);
                    self.build_local_closure_caps_block(body, working, fn_return_caps, own_params, local_container_lits, locals)
                }
                // A select arm body, and the timeout body nothing walked at
                // all, bind names like any other block.
                Stmt::Select { branches, timeout, .. } => {
                    for branch in branches {
                        rec!(&branch.channel);
                        self.build_local_closure_caps_block(&branch.body, working, fn_return_caps, own_params, local_container_lits, locals);
                    }
                    if let Some(t) = timeout {
                        rec!(&t.duration_ms);
                        self.build_local_closure_caps_block(&t.body, working, fn_return_caps, own_params, local_container_lits, locals);
                    }
                }
                Stmt::TryCatch {
                    try_block,
                    catch_block,
                    ..
                } => {
                    self.build_local_closure_caps_block(try_block, working, fn_return_caps, own_params, local_container_lits, locals);
                    self.build_local_closure_caps_block(catch_block, working, fn_return_caps, own_params, local_container_lits, locals);
                }
                // A statement-position `match` (or `if` expression, bare
                // block, `unsafe`/`quantum` block) is an `Expr`, not a
                // `Stmt::If`: `match n { 1 => { f = reader } _ => { f =
                // harmless } }` reassigns a fn-typed local invisibly unless
                // the expression is walked. EVERY statement that carries an
                // expression walks it, and the walk is exhaustive (see
                // `build_local_closure_caps_expr`).
                Stmt::Expr { expr, .. } | Stmt::Spawn { expr, .. } | Stmt::Throw { expr, .. } => {
                    rec!(expr);
                }
                Stmt::Return { value: Some(v), .. } => {
                    rec!(v);
                }
                // A target that is not a bare name (`a[{ f = reader; 0 }] = x`)
                // still carries expressions.
                Stmt::Assign { target, value, .. } => {
                    rec!(target);
                    rec!(value);
                }
                // Statements that bind or carry nothing. Listed rather than
                // wildcarded so a new `Stmt` variant fails to compile here
                // instead of becoming a silent hole.
                Stmt::Let { value: None, pattern, .. } => {
                    if let Some(p) = pattern {
                        self.build_local_closure_caps_pattern(p, working, fn_return_caps, own_params, local_container_lits, locals);
                    }
                }
                Stmt::Return { value: None, .. } | Stmt::Break { .. } | Stmt::Continue { .. } => {}
            }
        }
    }

    /// A pattern can carry an expression only through `Pattern::Literal`.
    fn build_local_closure_caps_pattern(
        &self,
        pat: &kryos_ast::Pattern,
        working: &HashMap<String, CapabilitySet>,
        fn_return_caps: &HashMap<String, ClosureCapsResult>,
        own_params: &HashSet<String>,
        local_container_lits: &HashMap<String, Expr>,
        locals: &mut HashMap<String, ClosureCapsResult>,
    ) {
        use kryos_ast::Pattern;
        match pat {
            Pattern::Literal { expr, .. } => {
                self.build_local_closure_caps_expr(expr, working, fn_return_caps, own_params, local_container_lits, locals);
            }
            Pattern::Tuple { elements: ps, .. } | Pattern::Enum { fields: ps, .. } | Pattern::Or { patterns: ps, .. } => {
                for p in ps {
                    self.build_local_closure_caps_pattern(p, working, fn_return_caps, own_params, local_container_lits, locals);
                }
            }
            Pattern::Struct { fields, .. } => {
                for (_, p) in fields {
                    self.build_local_closure_caps_pattern(p, working, fn_return_caps, own_params, local_container_lits, locals);
                }
            }
            Pattern::Wildcard { .. } | Pattern::Ident { .. } => {}
        }
    }

    /// Structural walk of EVERY expression variant so the bindings made by
    /// any statement nested anywhere inside an expression reach the flat
    /// local map, exactly as the same statements would in a plain block.
    ///
    /// The match has NO wildcard arm. The earlier version listed three
    /// "statement-bearing" parents (`Block`, `MatchExpr`, `IfExpr`) and fell
    /// through `_ => {}` for the rest, so `f = reader` inside `unsafe { }`,
    /// `quantum { }`, a call argument, a binary operand, a `while`
    /// condition, a match scrutinee or a string interpolation was invisible
    /// and `kryos check` passed code that printed the secret. A new `Expr`
    /// variant is now a compile error here, not a silent hole.
    fn build_local_closure_caps_expr(
        &self,
        expr: &Expr,
        working: &HashMap<String, CapabilitySet>,
        fn_return_caps: &HashMap<String, ClosureCapsResult>,
        own_params: &HashSet<String>,
        local_container_lits: &HashMap<String, Expr>,
        locals: &mut HashMap<String, ClosureCapsResult>,
    ) {
        macro_rules! rec {
            ($e:expr) => {
                self.build_local_closure_caps_expr($e, working, fn_return_caps, own_params, local_container_lits, locals)
            };
        }
        macro_rules! blk {
            ($b:expr) => {
                self.build_local_closure_caps_block($b, working, fn_return_caps, own_params, local_container_lits, locals)
            };
        }
        use kryos_ast::StringPart;
        match expr {
            Expr::IntLiteral { .. }
            | Expr::FloatLiteral { .. }
            | Expr::StringLiteral { .. }
            | Expr::CharLiteral { .. }
            | Expr::BoolLiteral { .. }
            | Expr::NoneLiteral { .. }
            | Expr::Identifier { .. } => {}
            Expr::InterpolatedString { parts, .. } => {
                for part in parts {
                    match part {
                        StringPart::Literal(_) => {}
                        StringPart::Expr(e) => rec!(e),
                    }
                }
            }
            Expr::FieldAccess { object, .. } => rec!(object),
            Expr::IndexAccess { object, index, .. } => {
                rec!(object);
                rec!(index);
            }
            Expr::BinaryOp { left, right, .. } | Expr::PipeExpr { left, right, .. } => {
                rec!(left);
                rec!(right);
            }
            Expr::UnaryOp { operand, .. } => rec!(operand),
            Expr::FnCall { callee, args, .. } => {
                rec!(callee);
                for a in args {
                    rec!(a);
                }
            }
            Expr::MethodCall { object, args, .. } => {
                rec!(object);
                for a in args {
                    rec!(a);
                }
            }
            Expr::StaticMethodCall { args, .. } => {
                for a in args {
                    rec!(a);
                }
            }
            Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
                for e in elements {
                    rec!(e);
                }
            }
            Expr::MapLiteral { entries, .. } => {
                for (k, v) in entries {
                    rec!(k);
                    rec!(v);
                }
            }
            Expr::StructLiteral { fields, .. } => {
                for (_, e) in fields {
                    rec!(e);
                }
            }
            // A lambda captures by value (probed: `apply(|| { f = reader })`
            // prints "not a secret"), so a reassignment inside one never
            // reaches the outer name at run time; its body is still walked
            // like any nested function's so a closure `let`-bound inside it
            // is registered before the call that uses it.
            Expr::Lambda { params, body, .. } => {
                for p in params {
                    if let Some(d) = &p.default {
                        rec!(d);
                    }
                }
                rec!(body);
            }
            Expr::IfExpr { condition, then_branch, else_branch, .. } => {
                rec!(condition);
                blk!(then_branch);
                if let Some(b) = else_branch {
                    blk!(b);
                }
            }
            Expr::MatchExpr { subject, arms, .. } => {
                rec!(subject);
                for arm in arms {
                    self.build_local_closure_caps_pattern(&arm.pattern, working, fn_return_caps, own_params, local_container_lits, locals);
                    if let Some(g) = &arm.guard {
                        rec!(g);
                    }
                    rec!(&arm.body);
                }
            }
            Expr::RangeExpr { start, end, .. } => {
                if let Some(e) = start {
                    rec!(e);
                }
                if let Some(e) = end {
                    rec!(e);
                }
            }
            Expr::Borrow { inner, .. }
            | Expr::Deref { inner, .. }
            | Expr::SharedExpr { inner, .. }
            | Expr::MoveExpr { inner, .. }
            | Expr::WeakExpr { inner, .. } => rec!(inner),
            Expr::ComptimeBlock { body, .. } | Expr::QuantumBlock { body, .. } | Expr::UnsafeBlock { body, .. } => blk!(body),
            Expr::Cast { expr: inner, .. } => rec!(inner),
            Expr::Block { block, .. } => blk!(block),
            Expr::Await { value, .. } => rec!(value),
        }
    }

    /// Best-effort, FLAT (same precision level as `build_local_closure_caps`)
    /// collection of every `let name = expr` binding whose initializer is a
    /// struct/array/map LITERAL (or a bare alias of another already-tracked
    /// container local), within `block`, processed in textual order. Feeds
    /// `resolve_container_path_caps`'s `Identifier` arm - lets `let reg =
    /// Registry { reader: r }` / `zero_cap_tool(reg)` trace back to the
    /// literal `reg` was built from. Purely syntactic (no capability
    /// resolution here - that happens lazily, at USE time, in
    /// `resolve_container_path_caps`, once the specific field/index path
    /// being invoked is known), so unlike `build_local_closure_caps` this
    /// needs no `working`/`fn_return_caps`/`own_params` context.
    ///
    /// **MUTATION TRACKING (closes the live bypass a prior session's fix
    /// left open - see LEDGER, "closure into a container via push / map
    /// insert"):** the ORIGINAL version of this function only ever looked at
    /// `Stmt::Let`, so a container built by `let mut tools = []` then
    /// POPULATED afterward (`tools = push(tools, reader)`, `m["k"] = reader`,
    /// `arr[i] = reader`, `r.field = reader`) kept the STALE initial snapshot
    /// forever. That snapshot was usually an EMPTY literal (`[]`/`{}`), and
    /// `resolve_container_path_caps`'s index-insensitive union over zero
    /// elements resolves to `Known(empty)` - not `Unknown`. So a mutated
    /// container didn't just fall through the documented conservative
    /// `Unknown` -> `Capability::All` fallback (which the report's "requires
    /// `Capability::All`" claim assumed); it actively asserted "this
    /// container carries no authority", which is FALSE and worse than doing
    /// nothing. Every subsequent-mutation call site walked a lie instead of
    /// admitting ignorance.
    ///
    /// Fix: `Stmt::Assign` is now walked too. Three shapes are resolved
    /// PRECISELY (the tracked literal is rebuilt with the write applied, so
    /// a later read sees the real authority):
    /// - `X = push(X, v)` (the canonical growable-container idiom, see
    ///   CLAUDE.md's push-aliasing gotcha) appends `v` into the tracked
    ///   array literal for `X`.
    /// - `X = Y` where `Y` is itself a tracked container local re-aliases
    ///   `X` to it (same rule the `Let` arm already applies).
    /// - `X = <fresh struct/array/map literal>` overwrites the tracked
    ///   snapshot (same rule as `Let`).
    /// - A field/index write reaching into an ALREADY-tracked container
    ///   through a field/index PATH (`r.field = v`, `arr[i] = v`,
    ///   `m[k] = v`, and nested combinations like `hs[i].handler = v`) is
    ///   rebuilt via `rebuild_container_write`, splicing `v` in at the
    ///   reached point (index writes are index-INSENSITIVE - appended to
    ///   the union - matching the read side's existing design).
    ///
    /// Every OTHER assignment shape reaching a tracked name - an
    /// unrecognized reassignment (`X = some_function()`, `X = other_arr`
    /// where `other_arr` isn't itself tracked), a compound assignment
    /// (`+=` and friends), or a field/index write whose path can't be
    /// resolved against the literal's actual current shape - INVALIDATES
    /// (removes) that name's tracked entry instead of leaving it stale, so a
    /// later read correctly falls through to `Unknown` -> `Capability::All`
    /// (fail CLOSED) rather than silently keeping a snapshot that is now
    /// known to be wrong. This is the concrete fix for "an unanalyzable
    /// fn-value must FAIL CLOSED, not open."
    fn build_local_container_lits(
        block: &kryos_ast::Block,
        fn_return_container_lits: &HashMap<String, Expr>,
    ) -> HashMap<String, Expr> {
        let mut locals = HashMap::new();
        Self::build_local_container_lits_block(block, &mut locals, fn_return_container_lits);
        locals
    }

    /// Apply a single `Stmt::Assign` to the in-progress container-literal
    /// snapshot map. See `build_local_container_lits`'s doc comment for the
    /// recognized shapes and the fail-closed invalidation rule.
    fn apply_container_assign(locals: &mut HashMap<String, Expr>, target: &Expr, op: kryos_ast::AssignOp, value: &Expr) {
        // Compound assignment (`+=`, ...) never applies to a fn-bearing
        // container in any of the shapes this tracks; if it targets a
        // tracked root, the snapshot is no longer trustworthy.
        if !matches!(op, kryos_ast::AssignOp::Assign) {
            if let Some((root, _)) = Self::decompose_container_path(target) {
                locals.remove(root);
            }
            return;
        }
        match target {
            Expr::Identifier { name, .. } => {
                // `X = push(X, v)` - in-place append (see CLAUDE.md's push
                // aliasing gotcha: `push` grows the shared buffer and
                // returns the handle, so `X = push(X, v)` is the canonical,
                // and by far the most common, idiom for this).
                if let Expr::FnCall { callee, args, .. } = value {
                    if let (Expr::Identifier { name: callee_name, .. }, [src, pushed]) =
                        (callee.as_ref(), args.as_slice())
                    {
                        if callee_name == "push" {
                            if let Expr::Identifier { name: src_name, .. } = src {
                                if src_name == name {
                                    if let Some(Expr::ArrayLiteral { elements, span }) =
                                        locals.get(name).cloned()
                                    {
                                        let mut new_elements = elements;
                                        new_elements.push(pushed.clone());
                                        locals.insert(
                                            name.clone(),
                                            Expr::ArrayLiteral { elements: new_elements, span },
                                        );
                                    } else {
                                        // Not currently tracked as an array
                                        // literal (unknown prior content, or
                                        // never tracked at all) - appending
                                        // one MORE element on top of an
                                        // unknown base would UNDER-report
                                        // whatever authority the unknown
                                        // part carries. Stay untracked.
                                        locals.remove(name);
                                    }
                                    return;
                                }
                            }
                        }
                    }
                }
                // `X = Y` - alias to another tracked container local (same
                // rule as the `Let` arm below).
                if let Expr::Identifier { name: src, .. } = value {
                    match locals.get(src).cloned() {
                        Some(existing) => {
                            locals.insert(name.clone(), existing);
                        }
                        None => {
                            locals.remove(name);
                        }
                    }
                    return;
                }
                // `X = <fresh literal>` - overwrite with the new snapshot.
                match value {
                    Expr::StructLiteral { .. } | Expr::ArrayLiteral { .. } | Expr::MapLiteral { .. } => {
                        locals.insert(name.clone(), value.clone());
                    }
                    _ => {
                        // Anything else we can't characterize (a function
                        // call result, an arithmetic/ternary expression, a
                        // read out of another container, ...) - invalidate
                        // rather than keep a now-stale snapshot.
                        locals.remove(name);
                    }
                }
            }
            Expr::FieldAccess { object, field, .. } => {
                Self::apply_container_path_write(
                    locals,
                    object,
                    &PathStep::Field(field.clone()),
                    None,
                    value,
                );
            }
            Expr::IndexAccess { object, index, .. } => {
                Self::apply_container_path_write(locals, object, &PathStep::Index, Some(index), value);
            }
            _ => {}
        }
    }

    /// Shared plumbing for `r.field = v` / `arr[i] = v` / `m[k] = v`: resolve
    /// `object`'s root identifier and access path, and if that root is
    /// CURRENTLY tracked, rebuild its literal with the write spliced in at
    /// `path + [leaf_step]`. If the root isn't tracked, there is nothing to
    /// invalidate (it already resolves to `Unknown`). If it IS tracked but
    /// the write can't be resolved against its actual shape, the root is
    /// invalidated (fail closed) rather than left stale.
    fn apply_container_path_write(
        locals: &mut HashMap<String, Expr>,
        object: &Expr,
        leaf_step: &PathStep,
        leaf_key: Option<&Expr>,
        value: &Expr,
    ) {
        let Some((root, path)) = Self::decompose_container_path(object) else {
            return;
        };
        let root = root.to_string();
        let Some(current) = locals.get(&root).cloned() else {
            return;
        };
        match Self::rebuild_container_write(&current, &path, leaf_step, leaf_key, value) {
            Some(updated) => {
                locals.insert(root, updated);
            }
            None => {
                locals.remove(&root);
            }
        }
    }

    /// Walk `path` into literal `lit`, then splice `value` in at the point
    /// reached via `leaf_step` (a `Field` write overwrites/inserts the named
    /// field; an `Index` write is index-INSENSITIVE and appends - matching
    /// `resolve_container_path_caps`'s read-side union semantics). Returns
    /// `None` when the path can't be resolved against `lit`'s actual shape
    /// (a container-of-unknown-provenance element, a struct field write
    /// through a type that isn't tracked, ...) - the caller treats `None` as
    /// "invalidate the whole root", never as "leave the old snapshot".
    fn rebuild_container_write(
        lit: &Expr,
        path: &[PathStep],
        leaf_step: &PathStep,
        leaf_key: Option<&Expr>,
        value: &Expr,
    ) -> Option<Expr> {
        let Some((head, rest)) = path.split_first() else {
            // `lit` IS the container the leaf write lands directly on.
            return match (leaf_step, lit) {
                (PathStep::Field(fname), Expr::StructLiteral { name, fields, span }) => {
                    let mut new_fields = fields.clone();
                    match new_fields.iter_mut().find(|(n, _)| n == fname) {
                        Some(slot) => slot.1 = value.clone(),
                        None => new_fields.push((fname.clone(), value.clone())),
                    }
                    Some(Expr::StructLiteral { name: name.clone(), fields: new_fields, span: *span })
                }
                (PathStep::Index, Expr::ArrayLiteral { elements, span }) => {
                    let mut new_elements = elements.clone();
                    new_elements.push(value.clone());
                    Some(Expr::ArrayLiteral { elements: new_elements, span: *span })
                }
                (PathStep::Index, Expr::MapLiteral { entries, span }) => {
                    let mut new_entries = entries.clone();
                    let key = leaf_key.cloned().unwrap_or_else(|| value.clone());
                    new_entries.push((key, value.clone()));
                    Some(Expr::MapLiteral { entries: new_entries, span: *span })
                }
                _ => None,
            };
        };
        match (head, lit) {
            (PathStep::Field(fname), Expr::StructLiteral { name, fields, span }) => {
                let (_, fexpr) = fields.iter().find(|(n, _)| n == fname)?;
                let updated = Self::rebuild_container_write(fexpr, rest, leaf_step, leaf_key, value)?;
                let mut new_fields = fields.clone();
                if let Some(slot) = new_fields.iter_mut().find(|(n, _)| n == fname) {
                    slot.1 = updated;
                }
                Some(Expr::StructLiteral { name: name.clone(), fields: new_fields, span: *span })
            }
            (PathStep::Index, Expr::ArrayLiteral { elements, span }) => {
                // Index-insensitive: the write might land on ANY element, so
                // apply it to every element that can accept it and keep the
                // rest as-is (mirrors the read-side union).
                let mut new_elements = Vec::with_capacity(elements.len());
                let mut any = false;
                for el in elements {
                    match Self::rebuild_container_write(el, rest, leaf_step, leaf_key, value) {
                        Some(updated) => {
                            any = true;
                            new_elements.push(updated);
                        }
                        None => new_elements.push(el.clone()),
                    }
                }
                if !any {
                    return None;
                }
                Some(Expr::ArrayLiteral { elements: new_elements, span: *span })
            }
            (PathStep::Index, Expr::MapLiteral { entries, span }) => {
                let mut new_entries = Vec::with_capacity(entries.len());
                let mut any = false;
                for (k, v) in entries {
                    match Self::rebuild_container_write(v, rest, leaf_step, leaf_key, value) {
                        Some(updated) => {
                            any = true;
                            new_entries.push((k.clone(), updated));
                        }
                        None => new_entries.push((k.clone(), v.clone())),
                    }
                }
                if !any {
                    return None;
                }
                Some(Expr::MapLiteral { entries: new_entries, span: *span })
            }
            _ => None,
        }
    }

    fn build_local_container_lits_block(
        block: &kryos_ast::Block,
        locals: &mut HashMap<String, Expr>,
        fn_return_container_lits: &HashMap<String, Expr>,
    ) {
        macro_rules! rec {
            ($e:expr) => {
                Self::build_local_container_lits_expr($e, locals, fn_return_container_lits)
            };
        }
        macro_rules! blk {
            ($b:expr) => {
                Self::build_local_container_lits_block($b, locals, fn_return_container_lits)
            };
        }
        for stmt in &block.stmts {
            match stmt {
                Stmt::Let {
                    name, value: Some(v), pattern, ..
                } => {
                    if let Some(p) = pattern {
                        Self::build_local_container_lits_pattern(p, locals, fn_return_container_lits);
                    }
                    // Statements nested anywhere inside the initializer (a
                    // block-tail-value `let x = { .. }`, but equally a `match`
                    // or `unsafe { }` inside a literal's element) run BEFORE
                    // the binding exists, so walk them first. This also
                    // replaces the old `Expr::Block` arm below, which recursed
                    // only for a block that WAS the initializer.
                    rec!(v);
                    match v {
                        Expr::StructLiteral { .. } | Expr::ArrayLiteral { .. } | Expr::MapLiteral { .. } => {
                            locals.insert(name.clone(), v.clone());
                        }
                        Expr::Identifier { name: src, .. } => {
                            if let Some(existing) = locals.get(src).cloned() {
                                locals.insert(name.clone(), existing);
                            }
                        }
                        // `let x = f()` where `f` is a bare, ZERO-ARGUMENT call
                        // to a function whose return literal is known (see
                        // `fn_return_container_lits`'s doc) - splice that
                        // template in as if `x` had been bound to the literal
                        // directly, so the ordinary literal-tracing machinery
                        // resolves the REAL capability of what a no-arg factory
                        // function actually built (closes the container-BY-
                        // LOCAL-VARIABLE residual PRECISELY, avoiding the blunt
                        // `all` fallback's cascade onto non-privileged code).
                        Expr::FnCall { callee, args, .. } if args.is_empty() => {
                            if let Expr::Identifier { name: fname, .. } = callee.as_ref() {
                                if let Some(lit) = fn_return_container_lits.get(fname) {
                                    locals.insert(name.clone(), lit.clone());
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Stmt::Let { value: None, pattern, .. } => {
                    if let Some(p) = pattern {
                        Self::build_local_container_lits_pattern(p, locals, fn_return_container_lits);
                    }
                }
                Stmt::Assign { target, op, value, .. } => {
                    // Writes nested in the target or the right-hand side
                    // (`a[{ m["k"] = reader; 0 }] = x`, `y = match .. { m["k"]
                    // = reader .. }`) happen first.
                    rec!(target);
                    rec!(value);
                    Self::apply_container_assign(locals, target, *op, value);
                }
                Stmt::If {
                    condition,
                    then_block,
                    elif_clauses,
                    else_block,
                    ..
                } => {
                    rec!(condition);
                    blk!(then_block);
                    for (c, b) in elif_clauses {
                        rec!(c);
                        blk!(b);
                    }
                    if let Some(b) = else_block {
                        blk!(b);
                    }
                }
                Stmt::For { pattern, iterable, body, .. } => {
                    Self::build_local_container_lits_pattern(pattern, locals, fn_return_container_lits);
                    rec!(iterable);
                    blk!(body)
                }
                Stmt::While { condition, body, .. } => {
                    rec!(condition);
                    blk!(body)
                }
                Stmt::TryCatch {
                    try_block,
                    catch_block,
                    ..
                } => {
                    blk!(try_block);
                    blk!(catch_block);
                }
                // A `deny!` body and a `select` arm or timeout body are blocks
                // like any other: a write made there changes what the
                // container holds. They were skipped by `_ => {}`, so
                // `deny!(..) { m["k"] = reader }`-shaped writes left the
                // snapshot stale. A bare `{ }` scoping block, a statement-
                // position `match`/`if`/`unsafe`/`quantum` and every other
                // expression statement go through the exhaustive expression
                // walk.
                Stmt::DenyBlock { body, .. } => {
                    blk!(body);
                }
                Stmt::Select { branches, timeout, .. } => {
                    for branch in branches {
                        rec!(&branch.channel);
                        blk!(&branch.body);
                    }
                    if let Some(t) = timeout {
                        rec!(&t.duration_ms);
                        blk!(&t.body);
                    }
                }
                Stmt::Expr { expr, .. } | Stmt::Spawn { expr, .. } | Stmt::Throw { expr, .. } => {
                    rec!(expr);
                }
                Stmt::Return { value: Some(v), .. } => {
                    rec!(v);
                }
                // Listed rather than wildcarded so a new `Stmt` variant fails
                // to compile here instead of becoming a silent hole.
                Stmt::Return { value: None, .. } | Stmt::Break { .. } | Stmt::Continue { .. } => {}
            }
        }
    }

    fn build_local_container_lits_pattern(
        pat: &kryos_ast::Pattern,
        locals: &mut HashMap<String, Expr>,
        fn_return_container_lits: &HashMap<String, Expr>,
    ) {
        use kryos_ast::Pattern;
        match pat {
            Pattern::Literal { expr, .. } => Self::build_local_container_lits_expr(expr, locals, fn_return_container_lits),
            Pattern::Tuple { elements: ps, .. } | Pattern::Enum { fields: ps, .. } | Pattern::Or { patterns: ps, .. } => {
                for p in ps {
                    Self::build_local_container_lits_pattern(p, locals, fn_return_container_lits);
                }
            }
            Pattern::Struct { fields, .. } => {
                for (_, p) in fields {
                    Self::build_local_container_lits_pattern(p, locals, fn_return_container_lits);
                }
            }
            Pattern::Wildcard { .. } | Pattern::Ident { .. } => {}
        }
    }

    /// Structural walk of EVERY expression variant, for the same reason and
    /// with the same no-wildcard guarantee as `build_local_closure_caps_expr`:
    /// a write to a tracked container (`m["k"] = reader`, `arr = push(arr,
    /// reader)`, `r.f = reader`) is a binding wherever it sits, and a write
    /// the walk does not see leaves a stale snapshot that a later
    /// `m["k"]()` is charged against.
    fn build_local_container_lits_expr(
        expr: &Expr,
        locals: &mut HashMap<String, Expr>,
        fn_return_container_lits: &HashMap<String, Expr>,
    ) {
        macro_rules! rec {
            ($e:expr) => {
                Self::build_local_container_lits_expr($e, locals, fn_return_container_lits)
            };
        }
        macro_rules! blk {
            ($b:expr) => {
                Self::build_local_container_lits_block($b, locals, fn_return_container_lits)
            };
        }
        use kryos_ast::StringPart;
        match expr {
            Expr::IntLiteral { .. }
            | Expr::FloatLiteral { .. }
            | Expr::StringLiteral { .. }
            | Expr::CharLiteral { .. }
            | Expr::BoolLiteral { .. }
            | Expr::NoneLiteral { .. }
            | Expr::Identifier { .. } => {}
            Expr::InterpolatedString { parts, .. } => {
                for part in parts {
                    match part {
                        StringPart::Literal(_) => {}
                        StringPart::Expr(e) => rec!(e),
                    }
                }
            }
            Expr::FieldAccess { object, .. } => rec!(object),
            Expr::IndexAccess { object, index, .. } => {
                rec!(object);
                rec!(index);
            }
            Expr::BinaryOp { left, right, .. } | Expr::PipeExpr { left, right, .. } => {
                rec!(left);
                rec!(right);
            }
            Expr::UnaryOp { operand, .. } => rec!(operand),
            Expr::FnCall { callee, args, .. } => {
                rec!(callee);
                for a in args {
                    rec!(a);
                }
            }
            Expr::MethodCall { object, args, .. } => {
                rec!(object);
                for a in args {
                    rec!(a);
                }
            }
            Expr::StaticMethodCall { args, .. } => {
                for a in args {
                    rec!(a);
                }
            }
            Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
                for e in elements {
                    rec!(e);
                }
            }
            Expr::MapLiteral { entries, .. } => {
                for (k, v) in entries {
                    rec!(k);
                    rec!(v);
                }
            }
            Expr::StructLiteral { fields, .. } => {
                for (_, e) in fields {
                    rec!(e);
                }
            }
            Expr::Lambda { params, body, .. } => {
                for p in params {
                    if let Some(d) = &p.default {
                        rec!(d);
                    }
                }
                rec!(body);
            }
            Expr::IfExpr { condition, then_branch, else_branch, .. } => {
                rec!(condition);
                blk!(then_branch);
                if let Some(b) = else_branch {
                    blk!(b);
                }
            }
            Expr::MatchExpr { subject, arms, .. } => {
                rec!(subject);
                for arm in arms {
                    Self::build_local_container_lits_pattern(&arm.pattern, locals, fn_return_container_lits);
                    if let Some(g) = &arm.guard {
                        rec!(g);
                    }
                    rec!(&arm.body);
                }
            }
            Expr::RangeExpr { start, end, .. } => {
                if let Some(e) = start {
                    rec!(e);
                }
                if let Some(e) = end {
                    rec!(e);
                }
            }
            Expr::Borrow { inner, .. }
            | Expr::Deref { inner, .. }
            | Expr::SharedExpr { inner, .. }
            | Expr::MoveExpr { inner, .. }
            | Expr::WeakExpr { inner, .. } => rec!(inner),
            Expr::ComptimeBlock { body, .. } | Expr::QuantumBlock { body, .. } | Expr::UnsafeBlock { body, .. } => blk!(body),
            Expr::Cast { expr: inner, .. } => rec!(inner),
            Expr::Block { block, .. } => blk!(block),
            Expr::Await { value, .. } => rec!(value),
        }
    }

    /// See `current_local_container_types`'s doc for the residual this
    /// closes. Best-effort, FLAT (same non-lexical-scope-precise model as
    /// `build_local_container_lits`) map of every `let name = expr`
    /// binding's STATICALLY KNOWN type, when resolvable:
    /// - an explicit type annotation on the `let` itself;
    /// - otherwise (the common case - CLAUDE.md hard rule 6: local `let` may
    ///   infer), the DECLARED RETURN TYPE of a directly-called NAMED
    ///   function (`let registry = build_registry()`), via `fn_ret_ty`;
    /// - an alias of another already-tracked local (`let x = y`).
    ///
    /// Unlike `build_local_container_lits`, a variable's STATIC type never
    /// changes after its `let` (Kryos is statically typed - a later
    /// `Stmt::Assign` can only write a value of the SAME declared/inferred
    /// type), so there is no assignment-invalidation counterpart to
    /// `apply_container_assign` here: once resolved, a local's type entry
    /// stays valid for the rest of the block. Anything else (a method call,
    /// a conditional, an arithmetic expression, a read out of another
    /// container, ...) is simply absent - callers must treat a miss as
    /// "type unknown", never as "not fn-bearing".
    fn build_local_container_types(&self, block: &kryos_ast::Block) -> HashMap<String, TypeExpr> {
        let mut locals = HashMap::new();
        self.build_local_container_types_block(block, &mut locals);
        locals
    }

    fn build_local_container_types_block(
        &self,
        block: &kryos_ast::Block,
        locals: &mut HashMap<String, TypeExpr>,
    ) {
        for stmt in &block.stmts {
            match stmt {
                Stmt::Let {
                    name, ty: Some(t), ..
                } => {
                    locals.insert(name.clone(), t.clone());
                }
                Stmt::Let {
                    name,
                    ty: None,
                    value: Some(v),
                    ..
                } => match v {
                    Expr::FnCall { callee, .. } => {
                        if let Expr::Identifier { name: fname, .. } = callee.as_ref() {
                            if let Some(rt) = self.fn_ret_ty.get(fname) {
                                locals.insert(name.clone(), rt.clone());
                            }
                        }
                    }
                    Expr::Identifier { name: src, .. } => {
                        if let Some(t) = locals.get(src).cloned() {
                            locals.insert(name.clone(), t);
                        }
                    }
                    Expr::Block { block: inner, .. } => {
                        self.build_local_container_types_block(inner, locals);
                    }
                    _ => {}
                },
                Stmt::If {
                    then_block,
                    elif_clauses,
                    else_block,
                    ..
                } => {
                    self.build_local_container_types_block(then_block, locals);
                    for (_, b) in elif_clauses {
                        self.build_local_container_types_block(b, locals);
                    }
                    if let Some(b) = else_block {
                        self.build_local_container_types_block(b, locals);
                    }
                }
                Stmt::For { body, .. } | Stmt::While { body, .. } => {
                    self.build_local_container_types_block(body, locals)
                }
                Stmt::TryCatch {
                    try_block,
                    catch_block,
                    ..
                } => {
                    self.build_local_container_types_block(try_block, locals);
                    self.build_local_container_types_block(catch_block, locals);
                }
                Stmt::Expr {
                    expr: Expr::Block { block: inner, .. },
                    ..
                } => {
                    self.build_local_container_types_block(inner, locals);
                }
                _ => {}
            }
        }
    }

    /// See `current_actor_state_alias_locals`'s doc. Narrow, single-hop,
    /// purely syntactic scan of `handler`'s body for `let name =
    /// self.<path>` bindings, recording the FIRST step of `<path>` (the
    /// actor state field actually being aliased) against `name`. A `let x =
    /// self` (path empty - aliasing the whole receiver, not a specific
    /// field) is not recorded: nothing to name, and it is not the shape
    /// this closes. Recurses into nested blocks the same way its sibling
    /// container-literal tracker does, for the same reason (a binding
    /// inside a bare `{ }`/`if`/`while`/`try` must still be visible to a
    /// later read in an enclosing or sibling scope within the same flat,
    /// best-effort model the rest of this file uses).
    fn build_actor_state_alias_locals(block: &kryos_ast::Block) -> HashMap<String, Option<String>> {
        let mut locals = HashMap::new();
        Self::build_actor_state_alias_locals_block(block, &mut locals);
        locals
    }

    fn build_actor_state_alias_locals_block(
        block: &kryos_ast::Block,
        locals: &mut HashMap<String, Option<String>>,
    ) {
        for stmt in &block.stmts {
            match stmt {
                Stmt::Let {
                    name, value: Some(v), ..
                } => {
                    if let Some((root, path)) = Self::decompose_container_path(v) {
                        if root == "self" && !path.is_empty() {
                            let field = match &path[0] {
                                PathStep::Field(f) => Some(f.clone()),
                                PathStep::Index => None,
                            };
                            locals.insert(name.clone(), field);
                        }
                    }
                    if let Expr::Block { block: inner, .. } = v {
                        Self::build_actor_state_alias_locals_block(inner, locals);
                    }
                }
                Stmt::If {
                    then_block,
                    elif_clauses,
                    else_block,
                    ..
                } => {
                    Self::build_actor_state_alias_locals_block(then_block, locals);
                    for (_, b) in elif_clauses {
                        Self::build_actor_state_alias_locals_block(b, locals);
                    }
                    if let Some(b) = else_block {
                        Self::build_actor_state_alias_locals_block(b, locals);
                    }
                }
                Stmt::For { body, .. } | Stmt::While { body, .. } => {
                    Self::build_actor_state_alias_locals_block(body, locals)
                }
                Stmt::TryCatch {
                    try_block,
                    catch_block,
                    ..
                } => {
                    Self::build_actor_state_alias_locals_block(try_block, locals);
                    Self::build_actor_state_alias_locals_block(catch_block, locals);
                }
                Stmt::Expr {
                    expr: Expr::Block { block: inner, .. },
                    ..
                } => {
                    Self::build_actor_state_alias_locals_block(inner, locals);
                }
                _ => {}
            }
        }
    }

    /// See `fn_return_container_lits`'s doc. Purely structural (no
    /// capability dependency) - computed once, alongside `hot_params`.
    /// Restricted to ZERO-PARAMETER functions specifically to avoid
    /// splicing a literal whose field values reference the FACTORY
    /// function's OWN parameters into a CALLER's `local_container_lits` map
    /// (those names would then be resolved against the CALLER's scope, not
    /// the factory's - wrong; a parameterized factory falls through to the
    /// type-based fail-closed fallback instead, same as any other
    /// unresolvable construction). `None`/absent for anything else (a
    /// function with params, multiple disagreeing return literals, a
    /// non-literal return, a return built through further indirection,
    /// ...) - callers must treat a miss as "unknown", never as "empty".
    fn compute_fn_return_container_lits(decls: &[Decl]) -> HashMap<String, Expr> {
        let mut fns: Vec<(String, bool, &kryos_ast::Block, &[Param])> = Vec::new();
        Self::collect_functions(decls, &mut fns);
        Self::collect_actor_handler_bodies(decls, &mut fns);
        let mut result = HashMap::new();
        for (name, _annotated, body, params) in &fns {
            if !params.is_empty() {
                continue;
            }
            // Deliberately NO splicing here (empty map): single-hop only,
            // to keep this computation non-self-referential/bounded - see
            // this function's own doc.
            let local_lits = Self::build_local_container_lits(body, &HashMap::new());
            let mut return_exprs: Vec<&Expr> = Vec::new();
            Self::collect_return_exprs(body, &mut return_exprs);
            if return_exprs.is_empty() {
                continue;
            }
            let mut agreed: Option<Expr> = None;
            let mut ok = true;
            for r in &return_exprs {
                let resolved = match r {
                    Expr::StructLiteral { .. } | Expr::ArrayLiteral { .. } | Expr::MapLiteral { .. } => {
                        Some((*r).clone())
                    }
                    Expr::Identifier { name: local_name, .. } => local_lits.get(local_name).cloned(),
                    _ => None,
                };
                let Some(resolved) = resolved else {
                    ok = false;
                    break;
                };
                match &agreed {
                    None => agreed = Some(resolved),
                    Some(existing) if *existing == resolved => {}
                    Some(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                if let Some(lit) = agreed {
                    // The return literal's own field/element values may
                    // still reference `body`'s OWN plain (non-container)
                    // locals (`let r = make_secret_reader(path); return
                    // Registry { reader: r }`) -- those names mean nothing
                    // once spliced into a CALLER's `local_container_lits`,
                    // so a bare `Identifier` reference is inlined with a
                    // clone of ITS OWN bound expression here (a small,
                    // bounded-depth local substitution - NOT full constant
                    // propagation), so a downstream resolver sees the real
                    // expression (e.g. `make_secret_reader(path)`, a
                    // NAME-KEYED call resolvable via `fn_return_closure_caps`
                    // regardless of scope) instead of an unresolvable bare
                    // name. Without this, only a field value that is
                    // ITSELF a literal or a bare named-function reference
                    // resolves precisely; anything routed through an
                    // intermediate local falls back to the coarser `all`
                    // charge at the call site - sound, but a needless
                    // false-rejection on otherwise-benign code of that
                    // narrower shape (measured live, see LEDGER item 1).
                    let flat_lets = Self::collect_flat_let_bindings(body);
                    let substituted = Self::substitute_container_lit_identifiers(&lit, &flat_lets, 0);
                    result.insert(name.clone(), substituted);
                }
            }
        }
        result
    }

    /// Flat (last-`let`-wins, same non-lexical-scope-precise model used
    /// throughout this file), UNFILTERED map of every `let name = expr`
    /// binding's RAW initializer expression within `block` - unlike
    /// `build_local_container_lits`, this keeps EVERY binding regardless of
    /// shape (a call, a literal, an arithmetic expression, ...), since it
    /// feeds `substitute_container_lit_identifiers`'s local-inlining, not
    /// container-path resolution.
    fn collect_flat_let_bindings(block: &kryos_ast::Block) -> HashMap<String, Expr> {
        let mut out = HashMap::new();
        Self::collect_flat_let_bindings_block(block, &mut out);
        out
    }

    fn collect_flat_let_bindings_block(block: &kryos_ast::Block, out: &mut HashMap<String, Expr>) {
        for stmt in &block.stmts {
            match stmt {
                Stmt::Let {
                    name, value: Some(v), ..
                } => {
                    out.insert(name.clone(), v.clone());
                    if let Expr::Block { block: inner, .. } = v {
                        Self::collect_flat_let_bindings_block(inner, out);
                    }
                }
                Stmt::If {
                    then_block,
                    elif_clauses,
                    else_block,
                    ..
                } => {
                    Self::collect_flat_let_bindings_block(then_block, out);
                    for (_, b) in elif_clauses {
                        Self::collect_flat_let_bindings_block(b, out);
                    }
                    if let Some(b) = else_block {
                        Self::collect_flat_let_bindings_block(b, out);
                    }
                }
                Stmt::For { body, .. } | Stmt::While { body, .. } => {
                    Self::collect_flat_let_bindings_block(body, out)
                }
                Stmt::TryCatch {
                    try_block,
                    catch_block,
                    ..
                } => {
                    Self::collect_flat_let_bindings_block(try_block, out);
                    Self::collect_flat_let_bindings_block(catch_block, out);
                }
                Stmt::Expr {
                    expr: Expr::Block { block: inner, .. },
                    ..
                } => {
                    Self::collect_flat_let_bindings_block(inner, out);
                }
                _ => {}
            }
        }
    }

    /// Recursively inline a bare `Identifier` reference to one of
    /// `bindings`' own names with a clone of its bound expression, within a
    /// struct/array/map LITERAL's field/element values (never at the top
    /// level - a top-level `Identifier` is handled by the caller). Bounded
    /// depth (4 hops) guards against a pathological alias chain; ordinary
    /// code never chains this deep. See
    /// `compute_fn_return_container_lits`'s call site for why this exists.
    fn substitute_container_lit_identifiers(
        expr: &Expr,
        bindings: &HashMap<String, Expr>,
        depth: u32,
    ) -> Expr {
        if depth > 4 {
            return expr.clone();
        }
        match expr {
            Expr::StructLiteral { name, fields, span } => Expr::StructLiteral {
                name: name.clone(),
                fields: fields
                    .iter()
                    .map(|(n, v)| {
                        (
                            n.clone(),
                            Self::substitute_container_lit_identifiers(v, bindings, depth + 1),
                        )
                    })
                    .collect(),
                span: *span,
            },
            Expr::ArrayLiteral { elements, span } => Expr::ArrayLiteral {
                elements: elements
                    .iter()
                    .map(|e| Self::substitute_container_lit_identifiers(e, bindings, depth + 1))
                    .collect(),
                span: *span,
            },
            Expr::MapLiteral { entries, span } => Expr::MapLiteral {
                entries: entries
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            Self::substitute_container_lit_identifiers(v, bindings, depth + 1),
                        )
                    })
                    .collect(),
                span: *span,
            },
            Expr::Identifier { name, .. } => match bindings.get(name) {
                Some(bound) => Self::substitute_container_lit_identifiers(bound, bindings, depth + 1),
                None => expr.clone(),
            },
            _ => expr.clone(),
        }
    }

    /// Compute, for every function whose DECLARED return type is
    /// `fn(...) -> ...`, the statically-resolved authority of the closure it
    /// returns (see `ClosureCapsResult`). A monotone fixed point (mutual
    /// recursion between closure-returning functions is possible: `a` calls
    /// `b` in return position, `b` calls `a`).
    fn compute_fn_return_closure_caps(
        &self,
        decls: &[Decl],
        working: &HashMap<String, CapabilitySet>,
    ) -> HashMap<String, ClosureCapsResult> {
        let mut fns: Vec<(String, bool, &kryos_ast::Block, &[Param])> = Vec::new();
        Self::collect_functions(decls, &mut fns);
        Self::collect_actor_handler_bodies(decls, &mut fns);
        let mut result: HashMap<String, ClosureCapsResult> = HashMap::new();

        // `fns` names an impl method by its bare name, so the `mk` of `impl Mk
        // for A` and the `mk` of `impl Mk for B` are two bodies of ONE entry.
        // Each used to overwrite the other: two bodies that return different
        // closures made `changed` true in every round and `kryos check` never
        // returned (finish-line rows trait-default-body-d3f2beae/n04 and
        // n04_ctl: one impl returns a privileged named function, the other a
        // pure one). The entry of a shared name is the JOIN of its bodies,
        // written once per round; a name with one body is written as before.
        let mut bodies_of: HashMap<&str, usize> = HashMap::new();
        for (name, ..) in &fns {
            *bodies_of.entry(name.as_str()).or_insert(0) += 1;
        }
        // The rows are monotone over a finite lattice, so this settles by itself;
        // the bound is a backstop sized past a chain of callees declared in
        // reverse order. Hitting it means no fixed point exists for what is left
        // to settle, so every entry is answered `Unknown` (the fail-closed
        // answer a missing entry gets too) instead of the check hanging.
        let round_limit = 2 * fns.len() + 64;
        let mut rounds = 0usize;

        loop {
            let mut changed = false;
            let mut joined: HashMap<&str, ClosureCapsResult> = HashMap::new();
            for (name, _annotated, body, params) in &fns {
                if !matches!(self.fn_ret_ty.get(name), Some(TypeExpr::Function { .. })) {
                    continue;
                }
                let own_params: HashSet<String> = params
                    .iter()
                    .filter(|p| Self::is_fn_typed(&p.ty))
                    .map(|p| p.name.clone())
                    .collect();
                let local_container_lits =
                    Self::build_local_container_lits(body, &self.fn_return_container_lits);
                let local_caps = self.build_local_closure_caps(body, working, &result, &own_params, &local_container_lits);
                let mut return_exprs: Vec<&Expr> = Vec::new();
                Self::collect_return_exprs(body, &mut return_exprs);
                if return_exprs.is_empty() {
                    continue;
                }
                let mut combined: Option<ClosureCapsResult> = None;
                for e in &return_exprs {
                    let r = self.resolve_closure_caps(e, working, &result, &local_caps, &local_container_lits, &own_params);
                    combined = Some(match combined {
                        None => r,
                        Some(prev) => Self::merge_closure_caps(prev, r),
                    });
                }
                if let Some(r) = combined {
                    if bodies_of[name.as_str()] > 1 {
                        let j = match joined.remove(name.as_str()) {
                            Some(prev) => Self::merge_closure_caps(prev, r),
                            None => r,
                        };
                        joined.insert(name.as_str(), j);
                    } else if result.get(name) != Some(&r) {
                        result.insert(name.clone(), r);
                        changed = true;
                    }
                }
            }
            for (name, r) in joined {
                if result.get(name) != Some(&r) {
                    result.insert(name.to_string(), r);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
            rounds += 1;
            if rounds >= round_limit {
                for r in result.values_mut() {
                    *r = ClosureCapsResult::Unknown;
                }
                break;
            }
        }

        result
    }

    /// The EXTRA capability requirement a specific CALL SITE incurs because
    /// the callee has hot (invoked) fn-typed or container-typed parameters:
    /// for each hot parameter index and each of its recorded PATHS (see
    /// `hot_params` / `PathStep`), resolve the ACTUAL argument expression
    /// passed at this call, walk it down that path, and require whatever
    /// authority the reached value carries. This is what attributes
    /// `zero_cap_tool(reader)`'s real `fs:read` requirement (path: empty - 
    /// the direct fn-typed-parameter case) and `zero_cap_tool(reg)`'s (path:
    /// `[Field("reader")]` - the container residual, LEDGER item 1) to the
    /// CALL, not to `zero_cap_tool`'s own (legitimately empty, like any HOF)
    /// declaration.
    #[allow(clippy::too_many_arguments)]
    /// Whether the callee's own `params` start with a receiver slot. A struct
    /// method always declares `self` first; an actor handler may declare it
    /// or not (bare-field style). C04(1): the explicit-`self` handler was
    /// treated as receiver-less, so every hot index was off by one and the
    /// hot argument's charge was dropped.
    fn has_receiver_slot(&self, callee: &str) -> bool {
        if !self.actor_handler_names.contains(callee) {
            return true;
        }
        self.fn_params
            .get(callee)
            .and_then(|ps| ps.first())
            .is_some_and(|p| p.name == "self")
    }

    #[allow(clippy::too_many_arguments)]
    fn accumulate_hot_extra_caps(
        &self,
        callee_name: &str,
        args: &[Expr],
        is_method_or_static: bool,
        extra: &mut CapabilitySet,
        working: &HashMap<String, CapabilitySet>,
        local_caps: &HashMap<String, ClosureCapsResult>,
        local_container_lits: &HashMap<String, Expr>,
        own_params: &HashSet<String>,
    ) {
        let Some(hot_idxs) = self.hot_params.get(callee_name) else {
            return;
        };
        // See `actor_handler_names`: an actor handler has no receiver slot
        // in its own `params`, even though the call syntax is method-shaped.
        let has_self_offset = is_method_or_static && self.has_receiver_slot(callee_name);
        for (&i, paths) in hot_idxs {
            let arg_idx = if has_self_offset {
                match i.checked_sub(1) {
                    Some(v) => v,
                    None => continue, // hot index 0 is `self` for a method - never a caller-supplied arg
                }
            } else {
                i
            };
            let Some(arg) = args.get(arg_idx) else {
                continue;
            };
            for path in paths {
                match self.resolve_container_path_caps(
                    arg,
                    path,
                    working,
                    &self.fn_return_closure_caps,
                    local_caps,
                    local_container_lits,
                    own_params,
                ) {
                    ClosureCapsResult::Known(c) => *extra = extra.union(&c),
                    // `pname` names a parameter, but WHOSE parameter -- the
                    // CURRENT (enclosing) function's own, or the specific
                    // fn-value ARGUMENT's own (a transparent-forwarding
                    // inline lambda, `|f| f()`, see `resolve_closure_caps`'s
                    // `Lambda` arm)? `own_params` is the enclosing function's
                    // own fn-typed parameter set, so a name found there IS
                    // that deferred case: this call forwards one of the
                    // CURRENT function's own parameters, so `hot_params` has
                    // already (or will) mark IT hot too -- charging it here
                    // as well would double-count and, worse, would force a
                    // pure forwarding function (the `std::iter` HOF shape) to
                    // require `all`.
                    //
                    // BUT that deferral is only SOUND when the call site that
                    // will eventually supply `pname`'s real value is checked
                    // against the SAME scope this invocation is actually
                    // running under. It is NOT sound when THIS function has
                    // narrowed its own scope with a `deny!` block between
                    // receiving `pname` and invoking it here: the outer call
                    // site is checked against this function's wider ENTRY
                    // scope, not the narrower one in effect at this precise
                    // call -- confirmed live, no decoy or generic needed: `fn
                    // outer(reader: fn()->str) -> str { deny!(fs:read) {
                    // return zero_cap_tool(reader) } }`, called from an
                    // `@capabilities(fs:read)` caller, compiled clean and
                    // printed the secret from inside the denied scope.
                    // `current_fn_entry_scope_depth` (see its field doc)
                    // detects exactly this: if the live scope stack is
                    // DEEPER than it was at this function's own entry, a
                    // deny! (or future narrowing construct) is active right
                    // now, so provenance can't be checked from here and the
                    // full set must be required instead -- same fallback as
                    // every other unresolvable case in this file.
                    ClosureCapsResult::DependsOnParam(pname) if own_params.contains(&pname) => {
                        *extra = extra.union(&self.deferred_own_param_caps(&pname));
                    }
                    // Otherwise `pname` belongs to the ARGUMENT LAMBDA's own
                    // scope -- it is not supplied by any future caller, it is
                    // supplied RIGHT HERE, by whichever OTHER argument in
                    // THIS SAME call the callee's body actually binds it from
                    // at the invocation site. A prior version of this code
                    // (`find_companion_container_arg`, removed) tried to
                    // infer that "whichever other argument" STRUCTURALLY --
                    // by matching the callback parameter's DECLARED element
                    // type against another parameter's declared container
                    // type, first match wins, with no reference to what the
                    // callee's body actually does with either value. That is
                    // exactly the shape-based-inference class of bug this
                    // file has failed on four times running (see
                    // docs/10-capabilities.md and the ledger entry for this
                    // fix): an attacker passes a REAL container carrying the
                    // secret closure as one argument and an EMPTY DECOY
                    // container of the SAME DECLARED SHAPE as another: the
                    // decoy wins the first-match search (contributing no
                    // capabilities), and the real container -- which the
                    // callee's body may very well pass to the callback at
                    // runtime -- is never charged. Confirmed live: a generic
                    // `apply_to_second<T>(decoy: [T], real: [T], f: fn(T) ->
                    // str)` that invokes `f(real[0])` leaked a `fs:read`
                    // closure through the `decoy` companion match with the
                    // required capability computed as empty.
                    //
                    // The ONLY relief this file now implements for this case
                    // is `hot_param_companions` -- genuine, per-declaration
                    // DATA-FLOW tracing (not shape guessing): it looks at
                    // `callee_name`'s OWN, FIXED body to see which OTHER
                    // parameter it actually passes into the SAME argument
                    // SLOT of ITS internal invocation of this hot callback
                    // (`map`'s body literally writes `f(arr[i])`, proving the
                    // callback is invoked with `arr`'s element regardless of
                    // any other parameter's declared shape). Because this
                    // fact is a property of the callee's own source and
                    // cannot be influenced by which argument a CALLER
                    // supplies at any position, a decoy at the call site
                    // cannot change the answer -- unlike the removed
                    // heuristic, which matched on the CALL SITE's declared
                    // argument types. `arg` here must be the lambda literal
                    // ITSELF (`path` empty) for this to apply; a lambda
                    // reached through a container path falls through to the
                    // sound `all` fallback below, as does any position
                    // `hot_param_companions` could not resolve to a single
                    // agreeing companion.
                    ClosureCapsResult::DependsOnParam(pname) => {
                        let companion = if path.is_empty() {
                            if let Expr::Lambda { params: lambda_params, .. } = arg {
                                lambda_params
                                    .iter()
                                    .position(|lp| lp.name == pname)
                                    .and_then(|lambda_idx| {
                                        self.hot_param_companions
                                            .get(callee_name)
                                            .and_then(|m| m.get(&i))
                                            .and_then(|v| v.get(lambda_idx))
                                            .and_then(|c| c.as_ref())
                                    })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        match companion {
                            Some((comp_idx, comp_path)) => {
                                let comp_arg_idx = if has_self_offset {
                                    comp_idx.checked_sub(1)
                                } else {
                                    Some(*comp_idx)
                                };
                                match comp_arg_idx.and_then(|k| args.get(k)) {
                                    Some(comp_arg) => match self.resolve_container_path_caps(
                                        comp_arg,
                                        comp_path,
                                        working,
                                        &self.fn_return_closure_caps,
                                        local_caps,
                                        local_container_lits,
                                        own_params,
                                    ) {
                                        ClosureCapsResult::Known(c) => *extra = extra.union(&c),
                                        // The proven companion is ITSELF the
                                        // enclosing function's own parameter
                                        // -- deferred exactly like the
                                        // `own_params` arm above, not charged
                                        // here UNLESS this call is already
                                        // inside a `deny!` narrower than this
                                        // function's own entry scope, in
                                        // which case the same unsoundness
                                        // applies (see
                                        // `current_fn_entry_scope_depth`'s
                                        // doc) and the deferral must not
                                        // happen.
                                        ClosureCapsResult::DependsOnParam(cp)
                                            if own_params.contains(&cp) =>
                                        {
                                            *extra = extra.union(&self.deferred_own_param_caps(&cp));
                                        }
                                        ClosureCapsResult::DependsOnParam(_)
                                        | ClosureCapsResult::Unknown => {
                                            self.insert_unresolved_all(extra)
                                        }
                                    },
                                    None => self.insert_unresolved_all(extra),
                                }
                            }
                            // Genuinely unresolvable provenance -- no
                            // approximation, no shape guess: the caller must
                            // hold everything the invoked value could
                            // possibly carry.
                            None => self.insert_unresolved_all(extra),
                        }
                    }
                    // Genuinely unresolvable provenance: the sound
                    // conservative stance (matching the raw-memory escape's
                    // documented policy) is to require the caller to hold
                    // everything.
                    ClosureCapsResult::Unknown => self.insert_unresolved_all(extra),
                }
            }
        }
    }

    /// **FAIL-CLOSED default for a DIRECT INVOCATION of a first-class
    /// fn-value.** Every enforcement path up to this fix (`hot_params` /
    /// `accumulate_hot_extra_caps`) only ever attributed authority to a CALL
    /// SITE that names a known FUNCTION/METHOD (so its callee could be looked
    /// up in `hot_params` by name) - a call whose callee is a bare local
    /// variable, an unnamed parameter, or a field/index chain into one (`r()`,
    /// `arr[0]()`, `m["k"][0]()`) was never resolved AT ALL: `hot_params.get`
    /// on a non-function name is always `None`, so the whole mechanism
    /// silently contributed nothing, no matter what the invoked value
    /// actually carried. This was true even with NO indirection whatsoever - 
    /// verified live: a closure built and called in the SAME function, with
    /// no parameter/argument passing step in between, was uncatchable by any
    /// of the three prior enumeration rounds because none of them checked the
    /// callee itself, only arguments flowing INTO an already-known-hot
    /// function.
    ///
    /// This closes that gap structurally rather than by naming another shape:
    /// resolve what `callee` denotes via the SAME closure/container resolvers
    /// already used for argument attribution, and require it exactly like a
    /// named function's own declaration would be. The three outcomes:
    /// - `Known(c)`: the value's exact capability set - require it.
    /// - `DependsOnParam(_)`: `callee` is (or resolves to) one of the CURRENT
    ///   function's own fn-typed parameters - its real value is supplied by
    ///   THIS function's caller, so `hot_params`/Seed A/B already defer the
    ///   charge to that caller; nothing to require here (charging it here too
    ///   would double-count AND would force every ordinary user-written HOF - 
    ///   `fn apply(f: fn()->str) -> str { f() }` - to require `all`) --
    ///   UNLESS this direct invocation is already inside a `deny!` block
    ///   narrower than this function's own entry scope (see
    ///   `current_fn_entry_scope_depth`'s doc), in which case the deferral is
    ///   unsound (the outer call site is checked against the wider entry
    ///   scope, not this narrower one) and `all` is required instead.
    ///   Confirmed live, no container/generic/decoy needed: `fn outer(r:
    ///   fn()->str) -> str { deny!(fs:read) { return r() } }` called from an
    ///   `@capabilities(fs:read)` caller compiled clean and printed the
    ///   secret from inside the denied scope, pre-fix.
    /// - `Unknown`: genuinely unresolvable provenance - the same conservative
    ///   stance used everywhere else in this file: require `Capability::All`.
    ///   Unknown must mean deny, not "this call needs nothing" - see
    ///   `docs/capability-roadmap.md` for why enumerating shapes here instead
    ///   (three rounds of it) does not converge.
    ///
    /// The correct resolution for a `ClosureCapsResult::DependsOnParam` whose
    /// name is confirmed to be one of the CURRENT function's own parameters:
    /// empty (safely deferred to this function's own call sites) UNLESS the
    /// live scope is currently narrower than this function's own entry scope
    /// (a `deny!` is active between entry and this point), in which case the
    /// deferral is unsound and the full set must be required here instead.
    /// See `current_fn_entry_scope_depth`'s field doc for the full
    /// rationale and the live repro that found this.
    /// LEDGER item 41 EXPERIMENT SWITCH -- `KRYOS_NO_HOTPARAM_ALL=1`.
    ///
    /// The four `extra.insert(Capability::All)` sites below are the shape-based
    /// resolver's fail-closed fallback for a closure/fn-value ARGUMENT whose
    /// provenance it cannot resolve. They are also, measurably, the source of
    /// item 41's over-rejection: `tests/capability_matrix_gate.sh` shows a PURE
    /// closure read out of a struct/array/map/tuple and passed to a free fn or
    /// impl method is charged `all`, while the ROW system independently computes
    /// the correct answer (`fn main = {}`) for the same program.
    ///
    /// `kryos-types` depends on `kryos-capabilities`, never the reverse, so this
    /// resolver CANNOT consult `CapRow` to know rows already got it right.
    ///
    /// `tools/loop/STAGE2-PLAN.md` prescribes the decisive experiment: "retire the
    /// shape-matcher only once every `tests/security/attack_*.kry` repro is
    /// rejected by the row check alone, proven by disabling the old path and
    /// re-running `tools/loop/escape_status.sh`". This flag exists to RUN that
    /// experiment reproducibly rather than by deleting code and guessing.
    ///
    /// Default is OFF: fail-closed remains the shipped behaviour until the
    /// experiment justifies otherwise.
    ///
    /// The switch only exists in a compiler built with the
    /// `item41-experiment` feature (`cargo build --release --features
    /// kryos-capabilities/item41-experiment`). It used to be read by every
    /// release build, so whoever set one environment variable on a build
    /// machine re-opened the two escapes it guards (escape_status.sh rows
    /// 41a/41b) with nothing visible in the source, kryos.toml or the CLI.
    fn hotparam_all_disabled(&self) -> bool {
        cfg!(feature = "item41-experiment") && std::env::var("KRYOS_NO_HOTPARAM_ALL").is_ok()
    }

    /// Fail-closed fallback for unresolvable fn-value provenance in argument
    /// position, honoring the item-41 experiment switch.
    fn insert_unresolved_all(&self, extra: &mut CapabilitySet) {
        if !self.hotparam_all_disabled() {
            extra.insert(Capability::All)
        }
    }

    fn deferred_own_param_caps(&self, pname: &str) -> CapabilitySet {
        // A lambda's OWN bound parameter, re-encountered while re-checking
        // that SAME lambda's own body -- already fully handled at the
        // enclosing call site (see `transparent_lambda_params`'s doc).
        // Exempt regardless of scope narrowing; this is not the caller-level
        // parameter the scope check exists to protect.
        if self.transparent_lambda_params.contains(pname) {
            return CapabilitySet::empty();
        }
        // A STRUCTURAL classification of a fresh lambda literal's own body
        // (see `structural_lambda_eval_depth`'s doc) -- scope-independent by
        // definition, so the ambient scope must never influence it.
        if self.structural_lambda_eval_depth.get() > 0 {
            return CapabilitySet::empty();
        }
        if self.scope_stack.len() > self.current_fn_entry_scope_depth {
            // LEDGER ASSAULT-F2: a callback parameter used only as the callee of
            // a direct call is deferred even under a narrowing. The narrowing is
            // enforced where the argument is in view, at every call site
            // (`check_deny_callback_args`), and a name that reaches a call as a
            // function value is refused (`check_builtin_value_ref`). Every other
            // use of a parameter under a `deny!` keeps the immediate `all`.
            if self.current_deny_callback_params.contains(pname) {
                return CapabilitySet::empty();
            }
            let mut c = CapabilitySet::empty();
            c.insert(Capability::All);
            c
        } else {
            CapabilitySet::empty()
        }
    }

    /// LEDGER item 20: when `object` decomposes to a container path
    /// (`decompose_container_path`) rooted at a LOCALLY-TRACKED struct
    /// literal, and `method` is a registered TRANSPARENT PASSTHROUGH
    /// ACCESSOR (`transparent_accessor_paths` -- the exact mechanism
    /// `resolve_type_path` already uses to let `list.get(i)()` on a
    /// container-typed PARAMETER resolve like a direct field read) on that
    /// literal's real struct type, return the FULL field/index chain from
    /// the root through `object`'s own path and then through the accessor's
    /// own self-relative path -- i.e. exactly the path a direct field read
    /// standing in for the accessor call would use. `None` for anything
    /// this can't positively confirm (an unresolvable/non-literal root, a
    /// struct type with no matching registered accessor, an ordinary
    /// non-passthrough method) -- the caller falls back to the pre-existing
    /// `resolve_closure_caps` handling unchanged, so this only ever ADDS
    /// resolving power, never removes it.
    fn transparent_accessor_call_path<'e>(
        &self,
        object: &'e Expr,
        method: &str,
        local_container_lits: &HashMap<String, Expr>,
    ) -> Option<(&'e str, Vec<PathStep>)> {
        let (root, path) = Self::decompose_container_path(object)?;
        let struct_name = Self::struct_name_at_path(root, &path, local_container_lits)?;
        let accessor_path = self
            .transparent_accessor_paths
            .get(&(struct_name, method.to_string()))?;
        let mut full_path = path;
        full_path.extend(accessor_path.iter().cloned());
        Some((root, full_path))
    }

    /// Walk `path` from the literal bound to `root` in `local_container_lits`
    /// and return the STRUCT TYPE NAME of the value reached, when it is a
    /// `StructLiteral`. Deliberately narrower than `resolve_container_path_caps`'s
    /// own traversal (no `ArrayLiteral`/`MapLiteral` `Index` descent): a
    /// passthrough accessor method is invoked on ONE concrete struct
    /// instance, never on an array/map element position directly, so there
    /// is no "index-insensitive union" question to answer here -- an
    /// `Index` step simply fails closed to `None` (falls back to the
    /// existing behavior, not a new hole).
    fn struct_name_at_path(
        root: &str,
        path: &[PathStep],
        local_container_lits: &HashMap<String, Expr>,
    ) -> Option<String> {
        Self::struct_name_at_path_expr(local_container_lits.get(root)?, path)
    }

    fn struct_name_at_path_expr(expr: &Expr, path: &[PathStep]) -> Option<String> {
        match path.split_first() {
            None => match expr {
                Expr::StructLiteral { name, .. } => Some(name.clone()),
                _ => None,
            },
            Some((PathStep::Field(fname), rest)) => match expr {
                Expr::StructLiteral { fields, .. } => {
                    let (_, fexpr) = fields.iter().find(|(n, _)| n == fname)?;
                    Self::struct_name_at_path_expr(fexpr, rest)
                }
                _ => None,
            },
            Some((PathStep::Index, _)) => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_direct_invoke_caps(
        &self,
        callee: &Expr,
        working: &HashMap<String, CapabilitySet>,
        local_caps: &HashMap<String, ClosureCapsResult>,
        local_container_lits: &HashMap<String, Expr>,
        own_params: &HashSet<String>,
    ) -> CapabilitySet {
        let Some((root, path)) = Self::decompose_container_path(callee) else {
            // A call/method-call/other compound expression used directly as
            // ITS OWN callee (`mk()()`, `pick_reader(cond)()`, ...) -- resolve
            // through the general closure-value resolver, which already
            // understands a call to a known `fn_return_closure_caps` entry,
            // a registered transparent-accessor method call (LEDGER item 20
            // -- `resolve_closure_caps`'s own `Expr::MethodCall` arm), and
            // falls back to `Unknown` for anything else it cannot prove.
            return match self.resolve_closure_caps(
                callee,
                working,
                &self.fn_return_closure_caps,
                local_caps,
                local_container_lits,
                own_params,
            ) {
                ClosureCapsResult::Known(c) => c,
                ClosureCapsResult::DependsOnParam(pname) => self.deferred_own_param_caps(&pname),
                ClosureCapsResult::Unknown => {
                    let mut c = CapabilitySet::empty();
                    c.insert(Capability::All);
                    c
                }
            };
        };
        let result = if path.is_empty() {
            self.resolve_closure_caps(callee, working, &self.fn_return_closure_caps, local_caps, local_container_lits, own_params)
        } else {
            let root_expr = Expr::Identifier {
                name: root.to_string(),
                span: Span::DUMMY,
            };
            self.resolve_container_path_caps(
                &root_expr,
                &path,
                working,
                &self.fn_return_closure_caps,
                local_caps,
                local_container_lits,
                own_params,
            )
        };
        match result {
            ClosureCapsResult::Known(c) => c,
            ClosureCapsResult::DependsOnParam(pname) => self.deferred_own_param_caps(&pname),
            ClosureCapsResult::Unknown => {
                let mut c = CapabilitySet::empty();
                c.insert(Capability::All);
                c
            }
        }
    }

    /// The sibling of `resolve_direct_invoke_caps` for the `obj.method(...)`
    /// SYNTACTIC shape when `method` is actually a function-typed STRUCT
    /// FIELD being read and invoked (`reg.reader()`), not a genuine
    /// method/trait dispatch. Engages in either of two ways, both requiring
    /// `method` to be POSITIVELY confirmed as a real fn-typed field/element
    /// -- never a blanket guess, so an ordinary method call
    /// (`p.distance(other)`) is never misclassified as an unresolvable
    /// field read (which would otherwise force every method call in the
    /// language to require `all`):
    /// 1. `object`'s root is a locally-tracked struct/array/map LITERAL
    ///    (`local_container_lits`) that explicitly writes the field - the
    ///    precise, pre-existing case, which traces the actual value.
    /// 2. `object`'s root has a STATICALLY KNOWN TYPE (`local_container_types`
    ///    -- see its doc; closes the container-BY-LOCAL-VARIABLE residual,
    ///    LEDGER item 1's ASSAULT round 3 finding: `let registry =
    ///    build_registry()` has no literal to trace, since the literal lives
    ///    inside `build_registry`'s own body) whose shape, walked via
    ///    `resolve_type_path`, resolves `method` to a genuine `fn(...)->...`
    ///    field/element. Unlike case 1, the actual runtime value can't be
    ///    traced from here, so this fails closed to `all` rather than
    ///    resolving a precise set - the same sound "Unknown must mean all"
    ///    default used everywhere else in this file, just reached through a
    ///    type-positive confirmation instead of an unresolvable-root guess.
    ///
    /// **Tried and REVERTED, recorded here so it is not re-attempted the
    /// same way:** an earlier version of this fix, when `object`'s root was
    /// NOT a locally-tracked struct literal, fell back to consulting
    /// `local_caps` (the general closure-provenance map, keyed by EVERY
    /// `let`-bound local regardless of whether its value is a
    /// container/closure at all) and charged `all` whenever the root
    /// resolved to `Unknown` there. This is UNSOUND-BY-OVER-REJECTION:
    /// `build_local_closure_caps_block` inserts an `Unknown` entry for
    /// ANY `let name = f(..)` binding where `f` is a plain (non-fn-
    /// returning) user function with no tracked return-closure entry - 
    /// i.e. the overwhelming majority of ordinary local bindings in real
    /// code, completely unrelated to fn-bearing containers. Wiring that
    /// into every `MethodCall`'s fallback broke conformance/generics/actor
    /// examples broadly (measured live: conf_generics, conf_errors_
    /// concurrency, examples/actors.kry, and 2 type-soundness + 2 inferred-
    /// soundness probes all false-positived under this change - see
    /// `tools/loop/LEDGER.md`). Case 2 above does NOT repeat this mistake:
    /// it never fires on an unresolvable root alone, only when the root's
    /// type POSITIVELY confirms `method` is a real fn-typed field/element - 
    /// the same positive-confirmation discipline case 1 already uses, and
    /// the same `resolve_type_path` mechanism `hot_params`' Seed B already
    /// uses (and has been measured safe) for a container-typed PARAMETER.
    /// Reverted in favor of the narrow, precisely- scoped
    /// `current_actor_state_alias_locals` mechanism below, which only
    /// tracks LOCALS BOUND DIRECTLY TO A `self.<path>` EXPRESSION inside an
    /// actor handler - see `resolve_actor_self_field_invoke_caps` and
    /// `check_actor`'s `build_actor_state_alias_locals` for where that
    /// residual (`let x = self.b; x.f()`) is actually closed.
    #[allow(clippy::too_many_arguments)]
    fn resolve_method_field_invoke_caps(
        &self,
        object: &Expr,
        method: &str,
        working: &HashMap<String, CapabilitySet>,
        local_caps: &HashMap<String, ClosureCapsResult>,
        local_container_lits: &HashMap<String, Expr>,
        local_container_types: &HashMap<String, TypeExpr>,
        own_params: &HashSet<String>,
    ) -> CapabilitySet {
        let Some((root, path)) = Self::decompose_container_path(object) else {
            return CapabilitySet::empty();
        };
        if let Some(lit) = local_container_lits.get(root) {
            if !Self::literal_field_exists(lit, &path, method) {
                return CapabilitySet::empty();
            }
            let mut full_path = path;
            full_path.push(PathStep::Field(method.to_string()));
            let root_expr = Expr::Identifier {
                name: root.to_string(),
                span: Span::DUMMY,
            };
            let result = self.resolve_container_path_caps(
                &root_expr,
                &full_path,
                working,
                &self.fn_return_closure_caps,
                local_caps,
                local_container_lits,
                own_params,
            );
            return match result {
                ClosureCapsResult::Known(c) => c,
                ClosureCapsResult::DependsOnParam(pname) => self.deferred_own_param_caps(&pname),
                ClosureCapsResult::Unknown => {
                    let mut c = CapabilitySet::empty();
                    c.insert(Capability::All);
                    c
                }
            };
        }
        // Case 2: no literal tracked for `root` (built from a factory
        // function's return, not a literal in this function's own body) - 
        // but if its STATIC TYPE positively confirms `method` names a real
        // fn-typed field/element reachable via `path`, this is still a
        // genuine container-closure invocation whose actual content we just
        // can't trace from here. Fail closed to `all` rather than silently
        // charging nothing.
        if let Some(ty) = local_container_types.get(root) {
            let mut full_path = path.clone();
            full_path.push(PathStep::Field(method.to_string()));
            if matches!(self.resolve_type_path(ty, &full_path), Some(TypeExpr::Function { .. })) {
                let mut c = CapabilitySet::empty();
                c.insert(Capability::All);
                return c;
            }
        }
        CapabilitySet::empty()
    }

    /// **FAIL-CLOSED default for a call rooted at `self` inside an actor
    /// handler, at ANY access depth, when the access crosses one of the
    /// actor's own FN-BEARING state fields** (closes LEDGER item 18 AND its
    /// nested-container residual - see `docs/capability-soundness.md`
    /// invariant 4-actor). See `current_actor_fn_state_fields`'s doc for the
    /// full rationale: a state field's value can be written by ANY handler
    /// at ANY prior dispatch, so there is no sound way to trace which
    /// closure a given self-rooted call site actually holds - 
    /// `resolve_method_field_invoke_caps`'s precise struct-literal tracking
    /// never covers `self` (it is not a locally-tracked container literal),
    /// so without this, the call would be attributed EMPTY authority
    /// instead of the conservative `all` every other genuinely-unresolvable
    /// fn-value invocation in this file requires.
    ///
    /// PREVIOUSLY (the live bypass this closes): this only engaged for a
    /// BARE `self` receiver (`self.reader()`), checking whether `method`
    /// itself named a fn-bearing state field. A ONE-level indirection
    /// (`self.b.f()`, where `b: Box` and `Box.f: fn() -> str`) defeated it
    /// entirely: `current_actor_fn_state_fields` DOES already classify `b`
    /// as fn-bearing (it is computed via the transitive
    /// `is_fn_bearing_type_inner`, not a direct-type check), but the old
    /// code only ever tested `method` ("f") against that set, never the
    /// actual state-field name being stepped through ("b"). `self.b.f()`
    /// reached neither `resolve_method_field_invoke_caps` (which requires a
    /// LOCALLY-tracked struct literal for its root, and `self` is never
    /// one) nor this function (bare-`self` guard), so `extra` stayed empty
    /// and the call was charged NOTHING.
    ///
    /// FIX: decompose the full receiver chain (`decompose_container_path`)
    /// rather than requiring a bare `self` object. If the chain's root is
    /// `self`, the state field actually being touched is the FIRST step of
    /// the path (`self.b.f()` touches `b`; `self.b.c.f()` still touches
    /// `b` - we cannot trace past the actor-state boundary, only detect
    /// that the access crosses it), or `method` itself when the path is
    /// empty (the original `self.f()` case). An `Index` first step
    /// (`self.arr[i].f()`) cannot even be named, so it fails closed
    /// unconditionally rather than falling through as "not a state
    /// access" - this is deliberate: `self` is never eligible for the
    /// ordinary "not positively confirmed => not a field call, charge
    /// nothing" stance any other receiver gets (see
    /// `resolve_method_field_invoke_caps`), because actor state is the one
    /// place in the language where a value's identity is NOT determined by
    /// its own local `let`/literal syntax.
    fn resolve_actor_self_field_invoke_caps(&self, object: &Expr, method: &str) -> CapabilitySet {
        let Some((root, path)) = Self::decompose_container_path(object) else {
            return CapabilitySet::empty();
        };
        let all = || {
            let mut c = CapabilitySet::empty();
            c.insert(Capability::All);
            c
        };
        if root == "self" {
            let touched_field: &str = match path.first() {
                Some(PathStep::Field(f)) => f.as_str(),
                Some(PathStep::Index) => return all(),
                None => method,
            };
            if self.current_actor_fn_state_fields.contains(touched_field) {
                // LEDGER ASSAULT-F1: a plain fn-typed field that only ever holds
                // message arguments (each bounded by the ceiling at its send
                // site, `check_stored_fn_param_args`) is invoked with at most the
                // actor's own ceiling. Charged against the scope in force, so a
                // `deny!` around the call that overlaps the ceiling still fails.
                if path.is_empty() && self.current_actor_delegated_fields.contains(touched_field) {
                    return self.current_actor_ceiling.clone();
                }
                return all();
            }
            return CapabilitySet::empty();
        }
        // Not rooted at `self` directly -- check whether `root` is a LOCAL
        // that `current_actor_state_alias_locals` recorded as a one-hop
        // alias of a `self.<field>` binding (`let x = self.b; x.f()`, or
        // deeper: `x.c.f()` still touches the SAME aliased field `b`,
        // regardless of `path`/`method` past the root, exactly like the
        // direct-`self` case above only ever looks at the FIRST step).
        if let Some(alias) = self.current_actor_state_alias_locals.get(root) {
            return match alias {
                None => all(), // aliased via an unnameable (Index) step -- fail closed unconditionally
                Some(field) if self.current_actor_fn_state_fields.contains(field.as_str()) => all(),
                Some(_) => CapabilitySet::empty(),
            };
        }
        CapabilitySet::empty()
    }

    /// Whether `lit` (a container literal reachable via `local_container_lits`)
    /// explicitly writes a field named `field` at the position `path` walks
    /// to. Used ONLY to confirm the `obj.method(...)` shape is really a field
    /// read before treating it as one - a `false` result means "not a field
    /// access we can positively identify", so the caller falls back to
    /// ordinary method-call handling rather than a false-positive `Unknown`.
    fn literal_field_exists(expr: &Expr, path: &[PathStep], field: &str) -> bool {
        match path.split_first() {
            None => matches!(
                expr,
                Expr::StructLiteral { fields, .. } if fields.iter().any(|(n, _)| n == field)
            ),
            Some((PathStep::Field(fname), rest)) => match expr {
                Expr::StructLiteral { fields, .. } => fields
                    .iter()
                    .any(|(n, e)| n == fname && Self::literal_field_exists(e, rest, field)),
                _ => false,
            },
            Some((PathStep::Index, rest)) => match expr {
                Expr::ArrayLiteral { elements, .. } => elements
                    .iter()
                    .any(|e| Self::literal_field_exists(e, rest, field)),
                Expr::MapLiteral { entries, .. } => entries
                    .iter()
                    .any(|(_, v)| Self::literal_field_exists(v, rest, field)),
                _ => false,
            },
        }
    }

    /// Require `caps` against the CURRENT scope, exactly like
    /// `enforce_callee_name`'s propagation check, for a capability that was
    /// resolved from a DIRECT fn-value invocation rather than a named
    /// function's own declaration. Pushed as its own diagnostic (not folded
    /// into `enforce_callee_name`) because there is no callee NAME to name in
    /// the message - the note instead explains that this is a closure/fn-value
    /// call, not a function declaration mismatch.
    fn require_direct_invoke_caps(&mut self, required: &CapabilitySet, call_span: Span) {
        if required.is_empty() {
            return;
        }
        if let Some(caller_caps) = self.current_caps() {
            if !required.is_subset_of(caller_caps) {
                let excess = required.excess_over(caller_caps);
                let excess_names: Vec<String> = excess.iter().map(|c| c.to_string()).collect();
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "call through a function value requires capabilities [{}] not granted to caller",
                        excess_names.join(", ")
                    ))
                    .with_caps(Vec::new(), excess_names.clone())
                    .with_label(
                        call_span,
                        "invokes a closure/fn-value directly whose authority could not be \
                         proven a subset of this scope",
                    )
                    .with_note(
                        "this call invokes a first-class function value (a local, a parameter, \
                         or a container element) directly; its provenance could not be resolved \
                         to a proven-safe capability set, so the caller must hold everything it \
                         could possibly carry -- see docs/capability-roadmap.md for the sound \
                         long-term fix (capability-typed fn values)",
                    )
                    .with_code(kryos_errors::codes::E0507),
                );
            }
        }
    }

    /// True only in the maximally-explicit [`CapabilityMode::Strict`], where an
    /// unannotated function is treated as declaring the empty set.
    fn strict_mode(&self) -> bool {
        matches!(self.mode, CapabilityMode::Strict)
    }

    /// Get the current (innermost) capability scope, if any.
    fn current_scope(&self) -> Option<&CapabilityScope> {
        self.scope_stack.last()
    }

    /// Get just the current capability set, if any scope exists.
    fn current_caps(&self) -> Option<&CapabilitySet> {
        self.scope_stack.last().map(|s| &s.capabilities)
    }

    /// Check whether ANY enclosing scope is annotated.
    /// This handles lambdas and blocks inside annotated functions.
    fn has_annotated_scope(&self) -> bool {
        self.scope_stack.iter().any(|s| s.annotated)
    }

    /// Build a map from function names to their declared capability sets.
    /// Only includes functions with explicit `@capabilities(...)` annotations.
    fn build_fn_capability_map(&mut self, declarations: &[Decl]) {
        self.build_fn_capability_map_in(declarations, &[]);
    }

    /// `build_fn_capability_map` for the declarations of one block. `qowners`
    /// are the declared types whose `(owner, method)` entry each annotated
    /// method of the block feeds besides the bare-name entry (ASSAULT-F6): the
    /// impl target for an impl block, every implementor for a trait block, none
    /// at the top level.
    fn build_fn_capability_map_in(&mut self, declarations: &[Decl], qowners: &[String]) {
        for decl in declarations {
            match decl {
                Decl::Function {
                    name,
                    annotations,
                    body,
                    ..
                } if Self::has_capabilities_annotation(annotations) => {
                    let mut caps = CapabilitySet::from_annotations(annotations);
                    // ASSAULT-F3: a body that is one `deny!` block exercises only what
                    // the narrowing leaves. `main` keeps its declaration: a top-level
                    // initializer is checked against it (see `Decl::Const`).
                    if name != "main" {
                        caps = Self::charged_ceiling(caps, body.as_ref());
                    }
                    // ASSAULT-F6: the same set, filed under each owner's own key.
                    for owner in qowners {
                        let key = Self::qkey(owner, name);
                        let merged = match self.fn_capabilities.get(&key) {
                            Some(existing) => existing.union(&caps),
                            None => caps.clone(),
                        };
                        self.fn_capabilities.insert(key, merged);
                    }
                    // UNION on a name collision, not overwrite: impl methods
                    // are keyed by bare name here, so two structs each with an
                    // annotated `write` must contribute BOTH sets. Overwriting
                    // let the last-declared one win, which (with the inference
                    // filter below) both false-rejected the other method's body
                    // and let a caller under-declare (an escape).
                    let merged = match self.fn_capabilities.get(name) {
                        Some(existing) => existing.union(&caps),
                        None => caps,
                    };
                    self.fn_capabilities.insert(name.clone(), merged);
                }
                Decl::Impl {
                    target,
                    generics,
                    methods,
                    ..
                } => {
                    let q = self.impl_method_ctx(target, generics).qowners;
                    self.build_fn_capability_map_in(methods, &q);
                }
                Decl::Trait {
                    name,
                    generics,
                    methods,
                    ..
                } => {
                    let q = self.trait_method_ctx(name, generics).qowners;
                    self.build_fn_capability_map_in(methods, &q);
                }
                // An actor's message handlers are message-passing entry points:
                // invoking a handler from outside (`w.dump(..)`) exercises the
                // actor's declared authority. Record each handler name under the
                // actor's declared caps (its ceiling) so the call site is gated
                // like a call to an annotated function. Without this, handler
                // names never entered `fn_capabilities` (neither this map nor the
                // inferred pass recursed into actors), so `enforce_callee_name`
                // found nothing and an unannotated caller reached a gated builtin
                // inside a capability-annotated actor's handler for free -- a
                // capability escape past deny-by-default. An unannotated actor
                // contributes the empty set here (a no-op); its handler bodies are
                // still checked against the empty scope in `check_actor`.
                Decl::Actor {
                    annotations,
                    handlers,
                    ..
                } => {
                    let caps = CapabilitySet::from_annotations(annotations);
                    for handler in handlers {
                        // ASSAULT-F3: see `charged_ceiling`.
                        let charged = Self::charged_ceiling(caps.clone(), Some(&handler.body));
                        let merged = match self.fn_capabilities.get(&handler.name) {
                            Some(existing) => existing.union(&charged),
                            None => charged,
                        };
                        self.fn_capabilities.insert(handler.name.clone(), merged);
                    }
                }
                _ => {}
            }
        }
    }

    /// Check if annotations contain a `@capabilities(...)` annotation.
    fn has_capabilities_annotation(annotations: &[Annotation]) -> bool {
        annotations.iter().any(|a| a.name == "capabilities")
    }

    /// The capability contributed by an expression used as a first-class VALUE:
    /// a bare identifier naming a gated builtin (`file_write` passed as a
    /// `fn(...)` argument) delegates that builtin's authority. Used by interior
    /// inference so the requirement propagates to the boundary; the enforcement
    /// counterpart is `check_builtin_value_ref`.
    fn builtin_value_caps(expr: &Expr) -> CapabilitySet {
        let mut set = CapabilitySet::empty();
        if let Expr::Identifier { name, .. } = expr {
            if let Some(cap) = required_capability_for_builtin(name) {
                set.insert(cap);
            }
        }
        set
    }

    /// Gather every function (top-level and impl/trait method) that has a body,
    /// as `(name, annotated, body, params)` tuples, for interior capability
    /// inference. Carries THIS DECLARATION's own param list directly (rather
    /// than making the caller look it up later via `self.fn_params.get(name)`)
    /// because `fn_params` is keyed by BARE NAME and several stdlib modules
    /// declare same-named functions (`std::iter::find`, `std::re::find`,
    /// `std::string::find` all collide on "find") - looking a name back up
    /// after the fact can silently return a DIFFERENT declaration's params
    /// than the one actually being processed, which (since this file's
    /// fail-closed default now requires `all` for any parameter it fails to
    /// recognize as the current function's own) turns a pre-existing,
    /// previously-harmless bare-name collision into a false-positive
    /// rejection. Returning the params inline sidesteps the collision for
    /// every OWN-PARAMS computation; a genuine cross-function name lookup
    /// (resolving a DIFFERENT, forwarded-to function by name) still goes
    /// through `fn_params` and keeps the same pre-existing collision
    /// tolerance documented on that field.
    fn collect_functions<'a>(
        decls: &'a [Decl],
        out: &mut Vec<(String, bool, &'a kryos_ast::Block, &'a [Param])>,
    ) {
        for d in decls {
            match d {
                Decl::Function {
                    name,
                    annotations,
                    body: Some(b),
                    params,
                    ..
                } => out.push((
                    name.clone(),
                    Self::has_capabilities_annotation(annotations),
                    b,
                    params.as_slice(),
                )),
                Decl::Impl { methods, .. } | Decl::Trait { methods, .. } => {
                    Self::collect_functions(methods, out)
                }
                _ => {}
            }
        }
    }

    /// Compute each UNANNOTATED function's inferred capability set: the fixpoint
    /// union of the capabilities its body requires directly (gated builtins /
    /// stdlib paths) and the sets of the functions it calls. Terminating: the
    /// lattice is the finite powerset of the capability enum and each step only
    /// adds capabilities (monotone union), so the result is the least set that
    /// covers all direct uses - an *over*-approximation, never an under one.
    ///
    /// Soundness note: an unresolved single-segment call (not a gated builtin,
    /// not a known function) contributes nothing. That is sound under Kryos's
    /// whole-program compilation because every user/stdlib function body is
    /// merged into this module (so real callees resolve), constructors and
    /// closure-variable calls carry no authority, and the only way to reach a
    /// raw native `extern` is through an `extern` block, which already requires
    /// the `ffi` capability.
    fn compute_inferred_capabilities(
        &self,
        declarations: &[Decl],
    ) -> HashMap<String, CapabilitySet> {
        let mut fns: Vec<FnEntry> = Vec::new();
        self.collect_functions_ex(declarations, &MethodCtx::default(), &mut fns);

        // Seed the working map with annotated functions' declared ceilings.
        let mut working: HashMap<String, CapabilitySet> = self.fn_capabilities.clone();

        loop {
            let mut changed = false;
            for f in &fns {
                let name = &f.name;
                let body = f.body;
                let params = f.params;
                // Skip only THIS function if it is annotated (its declaration is
                // the ceiling, never widened by its own body). Do NOT skip an
                // UNANNOTATED method just because a DIFFERENT method sharing its
                // bare name is annotated -- that suppressed the unannotated
                // method's inferred caps (a same-named annotated method hid an
                // unannotated one's fs:write), which both false-rejected the
                // unannotated body and let a caller under-declare. Its inferred
                // caps are UNIONED into the shared name entry.
                if f.annotated {
                    continue;
                }
                let own_params: HashSet<String> = params
                    .iter()
                    .filter(|p| self.is_fn_bearing_type(&p.ty))
                    .map(|p| p.name.clone())
                    .collect();
                let local_container_lits =
                    Self::build_local_container_lits(body, &self.fn_return_container_lits);
                let local_container_types = self.build_local_container_types(body);
                let local_caps = self.build_local_closure_caps(
                    body,
                    &working,
                    &self.fn_return_closure_caps,
                    &own_params,
                    &local_container_lits,
                );
                let collected = self.collect_caps_block(
                    body,
                    &working,
                    &own_params,
                    &local_caps,
                    &local_container_lits,
                    &local_container_types,
                );
                let cur = working
                    .get(name)
                    .cloned()
                    .unwrap_or_else(CapabilitySet::empty);
                let merged = cur.union(&collected);
                // union only grows, so a length change means a new capability.
                if merged.len() != cur.len() {
                    working.insert(name.clone(), merged);
                    changed = true;
                }
                // ASSAULT-F6: the same set, filed under each owner's own key,
                // so a call on a receiver of a proven type is charged this
                // method alone and not every method sharing its name.
                for owner in &f.ctx.qowners {
                    let key = Self::qkey(owner, name);
                    let curq = working
                        .get(&key)
                        .cloned()
                        .unwrap_or_else(CapabilitySet::empty);
                    let mergedq = curq.union(&collected);
                    if mergedq.len() != curq.len() {
                        working.insert(key, mergedq);
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }

        // Return the full unioned map. A name shared by an annotated and an
        // unannotated method now carries BOTH (over-approximation) so neither
        // the ceiling nor the propagation loses a capability.
        working
    }

    /// Read-only union of the capabilities required by every call in a block.
    ///
    /// `own_params` is the fn-typed parameter NAME set of the function this
    /// block belongs to (so an `Identifier` reference to one of them resolves
    /// to `ClosureCapsResult::DependsOnParam`, deferred rather than charged
    /// here); `local_caps` is that function's `let`-binding closure-authority
    /// map (see `build_local_closure_caps`). Both feed hot-call resolution
    /// (see the `Expr::FnCall` arm of `collect_caps_expr`).
    #[allow(clippy::too_many_arguments)]
    fn collect_caps_block(
        &self,
        block: &kryos_ast::Block,
        working: &HashMap<String, CapabilitySet>,
        own_params: &HashSet<String>,
        local_caps: &HashMap<String, ClosureCapsResult>,
        local_container_lits: &HashMap<String, Expr>,
        local_container_types: &HashMap<String, TypeExpr>,
    ) -> CapabilitySet {
        let mut acc = CapabilitySet::empty();
        for stmt in &block.stmts {
            acc = acc.union(&self.collect_caps_stmt(
                stmt,
                working,
                own_params,
                local_caps,
                local_container_lits,
                local_container_types,
            ));
        }
        acc
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_caps_stmt(
        &self,
        stmt: &Stmt,
        working: &HashMap<String, CapabilitySet>,
        own_params: &HashSet<String>,
        local_caps: &HashMap<String, ClosureCapsResult>,
        local_container_lits: &HashMap<String, Expr>,
        local_container_types: &HashMap<String, TypeExpr>,
    ) -> CapabilitySet {
        let mut acc = CapabilitySet::empty();
        let e = |ex: &Expr, a: &mut CapabilitySet| {
            *a = a.union(&self.collect_caps_expr(
                ex,
                working,
                own_params,
                local_caps,
                local_container_lits,
                local_container_types,
            ))
        };
        let b = |bl: &kryos_ast::Block, a: &mut CapabilitySet| {
            *a = a.union(&self.collect_caps_block(
                bl,
                working,
                own_params,
                local_caps,
                local_container_lits,
                local_container_types,
            ))
        };
        match stmt {
            Stmt::Let { value, .. } => {
                if let Some(expr) = value {
                    e(expr, &mut acc);
                }
            }
            Stmt::Assign { value, target, .. } => {
                e(target, &mut acc);
                e(value, &mut acc);
            }
            Stmt::Return { value, .. } => {
                if let Some(expr) = value {
                    e(expr, &mut acc);
                }
            }
            Stmt::If {
                condition,
                then_block,
                elif_clauses,
                else_block,
                ..
            } => {
                e(condition, &mut acc);
                b(then_block, &mut acc);
                for (cond, block) in elif_clauses {
                    e(cond, &mut acc);
                    b(block, &mut acc);
                }
                if let Some(block) = else_block {
                    b(block, &mut acc);
                }
            }
            Stmt::For { iterable, body, .. } => {
                e(iterable, &mut acc);
                b(body, &mut acc);
            }
            Stmt::While {
                condition, body, ..
            } => {
                e(condition, &mut acc);
                b(body, &mut acc);
            }
            Stmt::Expr { expr, .. } => e(expr, &mut acc),
            Stmt::Spawn { expr, .. } => e(expr, &mut acc),
            Stmt::TryCatch {
                try_block,
                catch_block,
                ..
            } => {
                b(try_block, &mut acc);
                b(catch_block, &mut acc);
            }
            Stmt::Throw { expr, .. } => e(expr, &mut acc),
            Stmt::Select { branches, timeout, .. } => {
                for branch in branches {
                    e(&branch.channel, &mut acc);
                    b(&branch.body, &mut acc);
                }
                if let Some(t) = timeout {
                    e(&t.duration_ms, &mut acc);
                    b(&t.body, &mut acc);
                }
            }
            Stmt::DenyBlock { body, .. } => b(body, &mut acc),
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
        }
        acc
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_caps_expr(
        &self,
        expr: &Expr,
        working: &HashMap<String, CapabilitySet>,
        own_params: &HashSet<String>,
        local_caps: &HashMap<String, ClosureCapsResult>,
        local_container_lits: &HashMap<String, Expr>,
        local_container_types: &HashMap<String, TypeExpr>,
    ) -> CapabilitySet {
        let mut acc = CapabilitySet::empty();
        let e = |ex: &Expr, a: &mut CapabilitySet| {
            *a = a.union(&self.collect_caps_expr(
                ex,
                working,
                own_params,
                local_caps,
                local_container_lits,
                local_container_types,
            ))
        };
        let b = |bl: &kryos_ast::Block, a: &mut CapabilitySet| {
            *a = a.union(&self.collect_caps_block(
                bl,
                working,
                own_params,
                local_caps,
                local_container_lits,
                local_container_types,
            ))
        };
        match expr {
            Expr::FnCall { callee, args, span: _ } => {
                // The capability contribution of THIS call.
                let segments = self.resolve_path(callee);
                // A single-segment USER function that shadows a builtin/path
                // name resolves to the user function, so its call carries no
                // builtin authority (its real requirement comes from working).
                let shadows_user_fn =
                    segments.len() == 1 && self.defined_fns.contains(&segments[0]);
                if !shadows_user_fn {
                    if let Some(cap) = required_capability_for_path(&segments) {
                        acc.insert(cap);
                    }
                }
                if segments.len() == 1 {
                    // A user function that SHADOWS a builtin's name resolves to
                    // the user function, so do not attribute the builtin's
                    // capability by name (its real requirement comes from
                    // `working.get` below).
                    if !self.defined_fns.contains(&segments[0]) {
                        if let Some(cap) = required_capability_for_builtin(&segments[0]) {
                            acc.insert(cap);
                        }
                    }
                    // Extern calls contribute their FFI capability to inference
                    // so helpers calling raw externs propagate the requirement
                    // to the boundary (same rule as enforce_callee_name).
                    if let Some(cap) =
                        self.required_capability_for_extern_call(&segments[0], Some(args))
                    {
                        acc.insert(cap);
                    }
                    if self.user_native_needs_ffi(&segments[0]) {
                        acc.insert(Capability::Ffi);
                    }
                    if let Some(caps) = working.get(&segments[0]) {
                        acc = acc.union(caps);
                    }
                    // CLOSURE-LAUNDERING FIX: if this call's callee has hot
                    // (invoked) fn-typed parameters, the SPECIFIC argument
                    // supplied at THIS call site carries its own authority
                    // that this function's inferred set must also cover - 
                    // otherwise a helper that forwards a resolvable
                    // privileged closure into a hot call would silently
                    // under-report its own requirement. See
                    // `accumulate_hot_extra_caps`.
                    self.accumulate_hot_extra_caps(
                        &segments[0],
                        args,
                        false,
                        &mut acc,
                        working,
                        local_caps,
                        local_container_lits,
                        own_params,
                    );
                }
                // FAIL-CLOSED DEFAULT: everything above only attributes
                // authority when the callee is a KNOWN function/builtin/
                // extern NAME. A callee that is instead a first-class
                // fn-value with no such name (a bare local, a container
                // element, a field/index chain into one -- INCLUDING a
                // callee shape `resolve_path` cannot even see, like
                // `arr[0]()`, since it only understands Identifier/
                // FieldAccess) was never resolved AT ALL by the
                // `hot_params`/name-keyed machinery above. See
                // `resolve_direct_invoke_caps`. Gated on `segments.len() <=
                // 1`: a MULTI-segment path (`segments.len() > 1`) only ever
                // arises from a qualified stdlib call (`std.net.connect()`),
                // already fully handled by the qualified-path check above --
                // an ordinary `obj.field(...)` chain is parsed as
                // `MethodCall`, not a multi-segment `FieldAccess` callee (see
                // `resolve_method_field_invoke_caps` for that shape).
                // A LOCAL fn value (an fn-bearing parameter, or a `let` bound
                // to a closure whose authority is known) shadows every global
                // of the same name in call position -- codegen runs the local
                // (verified: a parameter named like a free fn or like `max`
                // is what `p()` calls). A bare name that is also a free fn /
                // actor / variant / builtin / extern name therefore must NOT
                // count as "named": the name sets below would otherwise skip
                // the fail-closed resolution of a closure the caller was
                // handed (B1b -- any same-named global, including a
                // method-only decoy before the B1 fix, turned
                // `deny!(fs:read) { reader() }` from E0507 into accepted).
                // `Unknown` entries are NOT counted: `local_caps` has one for
                // every `let x = f(..)`, and this walk is order-independent,
                // so `let max = max(a, b)` would read as a local call and
                // demand `all`. The enforcement walk (`check_callee_
                // capabilities`) is flow-sensitive and has no such gap.
                let callee_is_local = segments.len() == 1
                    && (own_params.contains(&segments[0])
                        || matches!(
                            local_caps.get(&segments[0]),
                            Some(ClosureCapsResult::Known(_) | ClosureCapsResult::DependsOnParam(_))
                        ));
                let callee_is_named = segments.len() == 1
                    && !callee_is_local
                    && (self.defined_fns.contains(&segments[0])
                        || self.actor_names.contains(&segments[0])
                        || self.enum_variant_names.contains(&segments[0])
                        || is_known_builtin_name(&segments[0])
                        || self.is_extern_fn(&segments[0]));
                if !callee_is_named && segments.len() <= 1 {
                    acc = acc.union(&self.resolve_direct_invoke_caps(
                        callee,
                        working,
                        local_caps,
                        local_container_lits,
                        own_params,
                    ));
                }
                e(callee, &mut acc);
                for arg in args {
                    e(arg, &mut acc);
                }
            }
            Expr::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                // The method's own (declared or inferred) requirement. A call
                // on a receiver of a proven declared type reads that type's
                // own entry (ASSAULT-F6); every other call reads the union
                // over every method of the name.
                if let Some(caps) = working.get(&self.method_caps_key(expr, method)) {
                    acc = acc.union(caps);
                }
                self.accumulate_hot_extra_caps(
                    method,
                    args,
                    true,
                    &mut acc,
                    working,
                    local_caps,
                    local_container_lits,
                    own_params,
                );
                // FAIL-CLOSED: `obj.method(...)` may really be a
                // function-typed struct FIELD being invoked -- see
                // `resolve_method_field_invoke_caps`.
                acc = acc.union(&self.resolve_method_field_invoke_caps(
                    object,
                    method,
                    working,
                    local_caps,
                    local_container_lits,
                    local_container_types,
                    own_params,
                ));
                e(object, &mut acc);
                for arg in args {
                    e(arg, &mut acc);
                }
            }
            Expr::StaticMethodCall { method, args, .. } => {
                if let Some(caps) = working.get(method) {
                    acc = acc.union(caps);
                }
                self.accumulate_hot_extra_caps(
                    method,
                    args,
                    true,
                    &mut acc,
                    working,
                    local_caps,
                    local_container_lits,
                    own_params,
                );
                for arg in args {
                    e(arg, &mut acc);
                }
            }
            Expr::FieldAccess { object, .. } => e(object, &mut acc),
            Expr::IndexAccess { object, index, .. } => {
                e(object, &mut acc);
                e(index, &mut acc);
            }
            Expr::BinaryOp { left, right, .. } => {
                e(left, &mut acc);
                e(right, &mut acc);
            }
            Expr::UnaryOp { operand, .. } => e(operand, &mut acc),
            Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
                for elem in elements {
                    e(elem, &mut acc);
                }
            }
            Expr::MapLiteral { entries, .. } => {
                for (k, v) in entries {
                    e(k, &mut acc);
                    e(v, &mut acc);
                }
            }
            Expr::StructLiteral { fields, .. } => {
                for (_, ex) in fields {
                    e(ex, &mut acc);
                }
            }
            Expr::Lambda { body, .. } => e(body, &mut acc),
            Expr::IfExpr {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                e(condition, &mut acc);
                b(then_branch, &mut acc);
                if let Some(block) = else_branch {
                    b(block, &mut acc);
                }
            }
            Expr::MatchExpr { subject, arms, .. } => {
                e(subject, &mut acc);
                for arm in arms {
                    e(&arm.body, &mut acc);
                    if let Some(guard) = &arm.guard {
                        e(guard, &mut acc);
                    }
                }
            }
            Expr::PipeExpr { left, right, .. } => {
                e(left, &mut acc);
                e(right, &mut acc);
            }
            Expr::Borrow { inner, .. }
            | Expr::Deref { inner, .. }
            | Expr::SharedExpr { inner, .. }
            | Expr::MoveExpr { inner, .. }
            | Expr::WeakExpr { inner, .. } => e(inner, &mut acc),
            Expr::ComptimeBlock { body, .. }
            | Expr::QuantumBlock { body, .. }
            | Expr::UnsafeBlock { body, .. } => b(body, &mut acc),
            Expr::Cast { expr, .. } => e(expr, &mut acc),
            Expr::Block { block, .. } => b(block, &mut acc),
            Expr::Await { value, .. } => e(value, &mut acc),
            Expr::RangeExpr { start, end, .. } => {
                if let Some(s) = start {
                    e(s, &mut acc);
                }
                if let Some(en) = end {
                    e(en, &mut acc);
                }
            }
            Expr::InterpolatedString { parts, .. } => {
                for part in parts {
                    if let kryos_ast::StringPart::Expr(ex) = part {
                        e(ex, &mut acc);
                    }
                }
            }
            // A gated builtin used as a VALUE (bound to a `let`, returned,
            // stored in an array/struct, piped, ...) delegates its authority.
            // This single arm covers every non-call value position. (A user
            // FUNCTION used as a value is enforced at the reference site by
            // `check_builtin_value_ref`, which rejects it against the boundary's
            // grants rather than silently propagating -- see the capability
            // escape fix; propagating here would over-approximate any local
            // variable that shares a name with a stdlib function.)
            // Skip when the name is a USER-defined function shadowing a builtin
            // (it resolves to the user fn, no builtin authority). This arm also
            // receives the recursed callee of a FnCall, so without this a call
            // to a user `file_write`/`http_get` spuriously inherited the
            // builtin's capability.
            Expr::Identifier { name, .. } => {
                if !self.defined_fns.contains(name) {
                    acc = acc.union(&Self::builtin_value_caps(expr));
                }
            }
            Expr::IntLiteral { .. }
            | Expr::FloatLiteral { .. }
            | Expr::StringLiteral { .. }
            | Expr::CharLiteral { .. }
            | Expr::BoolLiteral { .. }
            | Expr::NoneLiteral { .. } => {}
        }
        acc
    }

    fn check_module(&mut self, module: &Module) {
        // Pass 0: record every extern-declared function name so call sites
        // can require the corresponding capability (see extern_fns).
        self.collect_extern_fns(&module.declarations);
        self.collect_defined_fns(&module.declarations);
        // ASSAULT-F6: which types answer which method names, and which method
        // calls have a receiver of a proven declared type. Structural (no
        // capability dependency), so every later pass sees the complete table.
        self.collect_method_owners(&module.declarations);
        self.resolve_method_receivers(&module.declarations);
        self.collect_fn_signatures(&module.declarations);
        self.collect_struct_field_types(&module.declarations);
        self.transparent_accessor_paths = Self::collect_transparent_accessor_paths(&module.declarations);
        // Purely structural (no capability dependency), like `hot_params` --
        // see `fn_return_container_lits`'s doc.
        self.fn_return_container_lits = Self::compute_fn_return_container_lits(&module.declarations);

        // Pass 1: seed the propagation map with every ANNOTATED function's
        // declared set (its ceiling).
        self.build_fn_capability_map(&module.declarations);

        // Pass 1a: STRUCTURAL closure-laundering analysis. Computed in EVERY
        // mode (including Strict and Permissive) - the escape this closes
        // (`tests/security/cap_escape_closure_launder.kry`) defeats
        // `--strict-capabilities` exactly as much as the default inferred
        // mode, because both route enforcement through `enforce_callee_name`
        // / `check_expr`, which this feeds regardless of mode.
        //
        // `hot_params` is purely structural (which fn-typed parameter
        // POSITIONS are invoked, directly or via forwarding - no capability
        // values involved), so it has no dependency on the inferred map.
        // `fn_return_closure_caps` (which functions return closures, and
        // what those closures require) DOES need a capability map to resolve
        // named-function references and lambda bodies in return position, so
        // it is seeded from a baseline inferred pass; the REAL inferred pass
        // below is then re-run hot-aware so an interior helper that forwards
        // a resolvable privileged closure into a hot call reflects that in
        // its own ceiling (not just at direct enforcement sites).
        self.hot_params = self.compute_hot_params(&module.declarations);
        self.hot_param_companions = self.compute_hot_param_companions(&module.declarations);
        // ASSAULT-F2 / ASSAULT-F1: structural tables over the whole module, built
        // before any call site is checked.
        self.deny_callback_params = self.compute_deny_callback_params(&module.declarations);
        let (delegated, stored) = Self::compute_actor_delegated_fields(&module.declarations);
        self.actor_delegated_fn_fields = delegated;
        self.stored_fn_params = stored;
        let baseline = self.compute_inferred_capabilities(&module.declarations);
        self.fn_return_closure_caps =
            self.compute_fn_return_closure_caps(&module.declarations, &baseline);

        // Pass 1b (Inferred mode only): compute each UNANNOTATED function's
        // capability set as the fixpoint union of what it and its callees
        // require, and merge those into the propagation map. This is what lets
        // interior helpers stay annotation-free while their requirements still
        // reach the boundary. Annotated functions are left at their declared
        // ceiling (a function that under-declares is caught when its own body
        // is checked, not by widening it here).
        if matches!(self.mode, CapabilityMode::Inferred) {
            // Hot-aware re-run: now that hot_params/fn_return_closure_caps
            // are populated, this pass's `collect_caps_expr` also attributes
            // hot-call-site authority to the calling function's own set.
            let inferred = self.compute_inferred_capabilities(&module.declarations);
            for (name, caps) in inferred {
                // UNION (not or_insert): a name shared by an annotated and an
                // unannotated method must carry both the declared and the
                // inferred caps, so a caller sees the full requirement and the
                // unannotated body sees a ceiling that covers it.
                let merged = match self.fn_capabilities.get(&name) {
                    Some(existing) => existing.union(&caps),
                    None => caps,
                };
                self.fn_capabilities.insert(name, merged);
            }
        }

        // Pass 1c (G4 round 5): a `to_string` method runs implicitly.
        self.check_implicit_to_string(&module.declarations);

        // Pass 2: walk the AST and enforce capability rules.
        for decl in &module.declarations {
            self.check_decl(decl);
        }

        // Pass 3 (G4 round 38): module-level initializers under `kryos test`.
        self.check_test_global_inits(&module.declarations);
    }

    /// G4 round 38: under `kryos test`, `main`'s prologue does not run, so a
    /// module-level `let` is initialized the first time a test (or anything it
    /// calls) reads it - its initializer runs on the test's authority. A
    /// `@test` reaching such a global must therefore declare what the
    /// initializer needs: an unannotated test read a `process`-initialized
    /// global (`let p = helper()` with `helper` calling `env_get`).
    ///
    /// Reachability is by name over the test's body, its callees and the
    /// initializers it reaches (an over-approximation: a local or a method
    /// sharing the global's / a function's name counts too).
    fn check_test_global_inits(&mut self, declarations: &[Decl]) {
        // What each global's own initializer requires (its callees included).
        let mut init_caps: HashMap<String, CapabilitySet> = HashMap::new();
        let mut init_refs: HashMap<String, HashSet<String>> = HashMap::new();
        for d in declarations {
            if let Decl::Const { name, value, .. } = d {
                let blk = kryos_ast::Block {
                    stmts: vec![Stmt::Expr { expr: (**value).clone(), span: value.span() }],
                    span: value.span(),
                };
                let caps = self.collect_caps_block(
                    &blk,
                    &self.fn_capabilities,
                    &HashSet::new(),
                    &HashMap::new(),
                    &HashMap::new(),
                    &HashMap::new(),
                );
                init_caps.insert(name.clone(), caps);
                init_refs.insert(name.clone(), Self::referenced_names(&format!("{value:?}")));
            }
        }
        if init_caps.values().all(|c| c.is_empty()) {
            return;
        }
        // Names each function body references (calls, fn values, globals).
        let mut fn_refs: HashMap<String, HashSet<String>> = HashMap::new();
        fn collect_fns(decls: &[Decl], out: &mut Vec<(String, String)>) {
            for d in decls {
                match d {
                    Decl::Function { name, body: Some(b), .. } => out.push((name.clone(), format!("{b:?}"))),
                    Decl::Impl { methods, .. } | Decl::Trait { methods, .. } => collect_fns(methods, out),
                    Decl::Actor { handlers, .. } => {
                        for h in handlers {
                            out.push((h.name.clone(), format!("{:?}", h.body)));
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut bodies: Vec<(String, String)> = Vec::new();
        collect_fns(declarations, &mut bodies);
        for (name, text) in &bodies {
            fn_refs.entry(name.clone()).or_default().extend(Self::referenced_names(text));
        }
        for d in declarations {
            let Decl::Function { name, annotations, span, body: Some(_), .. } = d else { continue };
            if !annotations.iter().any(|a| a.name == "test") {
                continue;
            }
            let annotated = Self::has_capabilities_annotation(annotations);
            if matches!(self.mode, CapabilityMode::Permissive) && !annotated {
                continue;
            }
            let declared = CapabilitySet::from_annotations(annotations);
            // Walk functions and globals reachable from the test.
            let mut seen: HashSet<String> = HashSet::new();
            let mut stack: Vec<String> = vec![name.clone()];
            let mut needed = CapabilitySet::empty();
            let mut culprit: Option<String> = None;
            while let Some(n) = stack.pop() {
                if !seen.insert(n.clone()) {
                    continue;
                }
                let refs = if let Some(c) = init_caps.get(&n) {
                    if !c.is_subset_of(&declared) && culprit.is_none() {
                        culprit = Some(n.clone());
                    }
                    needed = needed.union(c);
                    init_refs.get(&n)
                } else {
                    fn_refs.get(&n)
                };
                if let Some(refs) = refs {
                    stack.extend(refs.iter().filter(|r| !seen.contains(*r)).cloned());
                }
            }
            if let Some(g) = culprit {
                let excess = needed.excess_over(&declared);
                let names: Vec<String> = excess.iter().map(|c| c.to_string()).collect();
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "test `{name}` reads module-level `{g}`, whose initializer requires capabilities [{}] not granted to the test",
                        names.join(", ")
                    ))
                    .with_caps(Vec::new(), names.clone())
                    .with_label(*span, "test declared here")
                    .with_note(
                        "under `kryos test` a module-level `let` is initialized at its first read, on the reading test's authority: add the capabilities to the test's `@capabilities(...)`"
                            .to_string(),
                    )
                    .with_code(kryos_errors::codes::E0507),
                );
            }
        }
    }

    /// The identifier and method names a Debug-printed AST fragment mentions.
    fn referenced_names(text: &str) -> HashSet<String> {
        let mut out = HashSet::new();
        for marker in ["Identifier { name: \"", "method: \""] {
            let mut rest = text;
            while let Some(i) = rest.find(marker) {
                rest = &rest[i + marker.len()..];
                if let Some(end) = rest.find('"') {
                    out.insert(rest[..end].to_string());
                    rest = &rest[end..];
                }
            }
        }
        out
    }

    /// G4 round 5: string interpolation (`"{s}"`), `println(s)`, `print`,
    /// `assert_eq` and the formatting of a value nested in an array, map,
    /// tuple or enum call a type's `to_string` method with no call site this
    /// pass can see (and through a generic `"{v}"`, no type either), so its
    /// capabilities were never charged to anyone: a `to_string` that wrote a
    /// file ran from a `main` with no capability, even under
    /// `--strict-capabilities`. A `to_string` method must therefore need no
    /// capability at all.
    fn check_implicit_to_string(&mut self, declarations: &[Decl]) {
        for decl in declarations {
            let (methods, owners) = match decl {
                Decl::Impl { target, generics, methods, .. } => {
                    (methods, self.impl_method_ctx(target, generics).qowners)
                }
                Decl::Trait { name, generics, methods, .. } => {
                    (methods, self.trait_method_ctx(name, generics).qowners)
                }
                _ => continue,
            };
            for m in methods {
                let Decl::Function { name, annotations, span, .. } = m else { continue };
                if name != "to_string" {
                    continue;
                }
                let mut caps = CapabilitySet::from_annotations(annotations);
                if owners.is_empty() {
                    if let Some(c) = self.fn_capabilities.get(name.as_str()) {
                        caps = caps.union(c);
                    }
                }
                for owner in &owners {
                    if let Some(c) = self.fn_capabilities.get(&Self::qkey(owner, name)) {
                        caps = caps.union(c);
                    }
                }
                if caps.is_empty() {
                    continue;
                }
                let names: Vec<String> = caps.iter().map(|c| c.to_string()).collect();
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "a `to_string` method may not use capabilities (this one needs [{}])",
                        names.join(", ")
                    ))
                    .with_label(*span, "`to_string` needs a capability")
                    .with_note(
                        "string interpolation, `println`, `print` and `assert_eq` call `to_string` implicitly, \
                         where no caller's capabilities are checked; do the effect in a separately named method"
                            .to_string(),
                    )
                    .with_code(kryos_errors::codes::E0507),
                );
            }
        }
    }

    /// Add every identifier a pattern binds.
    fn pattern_names(p: &kryos_ast::Pattern, out: &mut std::collections::HashSet<String>) {
        use kryos_ast::Pattern;
        match p {
            Pattern::Ident { name, .. } => {
                out.insert(name.clone());
            }
            Pattern::Tuple { elements, .. } => {
                for e in elements {
                    Self::pattern_names(e, out);
                }
            }
            Pattern::Or { patterns, .. } => {
                for e in patterns {
                    Self::pattern_names(e, out);
                }
            }
            Pattern::Struct { fields, .. } => {
                for (_, fp) in fields {
                    Self::pattern_names(fp, out);
                }
            }
            Pattern::Enum { fields, .. } => {
                for fp in fields {
                    Self::pattern_names(fp, out);
                }
            }
            _ => {}
        }
    }

    fn check_decl(&mut self, decl: &Decl) {
        match decl {
            Decl::Function {
                name,
                annotations,
                params,
                body,
                span,
                ..
            } => {
                // Track this function's IN-SCOPE local bindings so a value-
                // position identifier that is a local (not a function
                // reference) is not attributed a same-named function's
                // capabilities. Seed with the PARAMS only; each `let`/`for`/
                // `catch` binding is added as the walk reaches it (see
                // check_stmt / check_block), so a binding is in scope only AFTER
                // its initializer. Building the whole-body set up front made it
                // ORDER-INDEPENDENT, which let `let leaker = leaker` (and the
                // laundering variant `let x = leaker; let leaker = x`) shadow an
                // annotated function's name: the value-authority gate saw the
                // RHS function reference as "just a local" and let its
                // capabilities escape to an unannotated caller.
                let locals: std::collections::HashSet<String> =
                    params.iter().map(|p| p.name.clone()).collect();
                self.current_locals = locals;
                // Closure-laundering fix: track THIS function's own
                // fn-typed/container-typed parameter names (so a reference
                // to one resolves to `DependsOnParam`, deferred to ITS OWN
                // call sites) and its `let`-bound locals' resolved closure
                // authority / container-literal bindings (so `let reader =
                // make_secret_reader(path)` and `let reg = Registry {
                // reader: r }` both trace back to their real requirement).
                // See `accumulate_hot_extra_caps` / `resolve_closure_caps` /
                // `resolve_container_path_caps`.
                let own_params: std::collections::HashSet<String> = params
                    .iter()
                    .filter(|p| self.is_fn_bearing_type(&p.ty))
                    .map(|p| p.name.clone())
                    .collect();
                self.current_local_container_lits = match body {
                    Some(b) => Self::build_local_container_lits(b, &self.fn_return_container_lits),
                    None => HashMap::new(),
                };
                self.current_local_container_types = match body {
                    Some(b) => self.build_local_container_types(b),
                    None => HashMap::new(),
                };
                self.current_local_closure_caps = match body {
                    Some(b) => self.build_local_closure_caps(
                        b,
                        &self.fn_capabilities,
                        &self.fn_return_closure_caps,
                        &own_params,
                        &self.current_local_container_lits,
                    ),
                    None => HashMap::new(),
                };
                self.current_fn_typed_params = own_params;
                // ASSAULT-F2: the callback parameters of this declaration that
                // `deferred_own_param_caps` may defer under a `deny!`.
                self.current_deny_callback_params = match body {
                    Some(b) => self
                        .deny_callbacks_of(params, b)
                        .into_iter()
                        .map(|(_, n, _)| n)
                        .collect(),
                    None => HashSet::new(),
                };
                self.check_function(name, annotations, body.as_ref(), *span);
                self.current_deny_callback_params.clear();
                self.current_locals.clear();
                self.current_fn_typed_params.clear();
                self.current_local_closure_caps.clear();
                self.current_local_container_lits.clear();
                self.current_local_container_types.clear();
            }
            Decl::Actor {
                name,
                state_fields,
                annotations,
                handlers,
                ..
            } => {
                self.check_actor(name, annotations, state_fields, handlers);
            }
            Decl::Extern { items, span, .. } => {
                self.check_extern(items, *span);
            }
            Decl::Impl { methods, .. } => {
                for method in methods {
                    self.check_decl(method);
                }
            }
            Decl::Trait { methods, .. } => {
                for method in methods {
                    self.check_decl(method);
                }
            }
            Decl::Import { path, .. } => {
                // Check that imports of capability-gated modules are allowed.
                if let Some(required_cap) = required_capability_for_path(&path.segments) {
                    if let Some(caps) = self.current_caps() {
                        if !caps.has(required_cap) {
                            self.diagnostics.push(
                                Diagnostic::error(format!(
                                    "import of `{}` requires `{required_cap}` capability",
                                    path.segments.join("::")
                                ))
                                .with_caps(Vec::new(), vec![required_cap.to_string()])
                                .with_label(path.span, format!("requires `{required_cap}`"))
                                .with_code(kryos_errors::codes::E0501),
                            );
                        }
                    }
                }
            }
            Decl::Const { value, span, .. } if self.file_ceilings.contains_key(&span.file_id) => {
                // A capped dependency's initializer answers to the ceiling,
                // not to the root program's `main` (check_dependency_ceilings).
                let ceiling = self.file_ceilings[&span.file_id].clone();
                self.scope_stack.push(CapabilityScope {
                    capabilities: ceiling,
                    annotated: true,
                });
                self.check_expr(value);
                self.scope_stack.pop();
            }
            Decl::Const { value, .. } => {
                // A top-level `let`/`let mut` initializer (Decl::Const) runs
                // at program startup and can call gated builtins
                // (file_write, env_get, http_get, ...). It was never checked
                // - a full capability bypass in every mode (backlog #24).
                // A const has no annotation site of its own, but it is part
                // of the program whose authority ceiling is `main`'s
                // declaration. Check the initializer against `main`'s
                // capabilities: a const that needs authority `main` never
                // declared (the leak case: net:http-only main with a
                // file_write const) is rejected, while legitimate startup
                // initializers covered by main's annotation pass. Permissive
                // leaves it unchecked, matching unannotated functions.
                let annotated = !matches!(self.mode, CapabilityMode::Permissive);
                self.scope_stack.push(CapabilityScope {
                    capabilities: self
                        .fn_capabilities
                        .get("main")
                        .cloned()
                        .unwrap_or_else(CapabilitySet::empty),
                    annotated,
                });
                self.check_expr(value);
                self.scope_stack.pop();
            }
            // Struct, Enum, TypeAlias - no capability concerns.
            _ => {}
        }
    }

    fn check_function(
        &mut self,
        name: &str,
        annotations: &[Annotation],
        body: Option<&kryos_ast::Block>,
        span: Span,
    ) {
        let caps = CapabilitySet::from_annotations(annotations);
        let annotated = Self::has_capabilities_annotation(annotations);
        let _budget = Budget::from_annotations(annotations);
        let _sandbox = Sandbox::from_annotations(annotations);

        // Validate unknown capability names in annotations.
        self.validate_capability_annotations(annotations);

        // Attenuation check: this function's capabilities must not exceed
        // the enclosing scope's capabilities.
        if let Some(parent) = self.current_scope() {
            if !caps.is_subset_of(&parent.capabilities) {
                let excess = caps.excess_over(&parent.capabilities);
                let excess_names: Vec<String> = excess.iter().map(|c| c.to_string()).collect();
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "function `{name}` exceeds parent capabilities: [{}]",
                        excess_names.join(", ")
                    ))
                    .with_label(span, "declared here")
                    .with_note(
                        "child scope cannot add capabilities not granted by parent".to_string(),
                    )
                    .with_code(kryos_errors::codes::E0503),
                );
            }
        }

        // Choose the effective capability set this function's body is checked
        // against, and whether the per-call guards fire (`annotated`):
        //
        // - Permissive: unchanged - only explicitly annotated functions enforce.
        // - Strict: every function enforces against its declaration (empty if
        //   unannotated), so every gated builtin call must be declared.
        // - Inferred: `main` and annotated functions are BOUNDARIES - they
        //   enforce against their DECLARATION (empty `main` => deny-by-default,
        //   annotation => ceiling). Every other (interior) function enforces
        //   against its INFERRED set, so helpers need no annotation yet their
        //   requirements still propagate up to the boundary.
        let (effective_caps, effective_annotated) = match self.mode {
            CapabilityMode::Permissive => (caps, annotated),
            CapabilityMode::Strict => (caps, true),
            CapabilityMode::Inferred => {
                // G4 round 37: a `@test` function is an entry point like `main` (the test
                // runner calls it), so it is a boundary too: an unannotated test reading the
                // environment passed `kryos test` with no declaration.
                if annotated || name == "main" || annotations.iter().any(|a| a.name == "test") {
                    (caps, true)
                } else {
                    let inferred = self
                        .fn_capabilities
                        .get(name)
                        .cloned()
                        .unwrap_or_else(CapabilitySet::empty);
                    (inferred, true)
                }
            }
        };
        let scope = CapabilityScope {
            capabilities: effective_caps,
            annotated: effective_annotated,
        };
        self.scope_stack.push(scope);
        let saved_entry_depth = self.current_fn_entry_scope_depth;
        self.current_fn_entry_scope_depth = self.scope_stack.len();
        if let Some(block) = body {
            self.check_block(block);
        }
        self.current_fn_entry_scope_depth = saved_entry_depth;
        self.scope_stack.pop();
    }

    fn check_actor(
        &mut self,
        name: &str,
        annotations: &[Annotation],
        state_fields: &[StructField],
        handlers: &[kryos_ast::MessageHandler],
    ) {
        let caps = CapabilitySet::from_annotations(annotations);
        let annotated = Self::has_capabilities_annotation(annotations);

        self.validate_capability_annotations(annotations);

        // Attenuation: actor capabilities must not exceed parent scope.
        if let Some(parent) = self.current_scope() {
            if !caps.is_subset_of(&parent.capabilities) {
                let excess = caps.excess_over(&parent.capabilities);
                let excess_names: Vec<String> = excess.iter().map(|c| c.to_string()).collect();
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "actor `{name}` exceeds parent capabilities: [{}]",
                        excess_names.join(", ")
                    ))
                    .with_label(
                        annotations.first().map(|a| a.span).unwrap_or(Span::DUMMY),
                        "declared here",
                    )
                    .with_note("spawned actor capabilities must be a subset of the spawner's")
                    .with_code(kryos_errors::codes::E0503),
                );
            }
        }

        // Check each handler under the actor's capability scope. Both Strict
        // and Inferred enforce against the actor's declaration (empty if
        // unannotated): actors are message-passing boundaries, so their
        // authority must be declared, not inferred from handler bodies.
        // ASSAULT-F1: the ceiling every handler of this actor runs under, and the
        // state fields whose stored closures are bounded by it.
        let saved_ceiling = std::mem::replace(&mut self.current_actor_ceiling, caps.clone());
        let saved_delegated = std::mem::replace(
            &mut self.current_actor_delegated_fields,
            self.actor_delegated_fn_fields
                .get(name)
                .cloned()
                .unwrap_or_default(),
        );
        let scope = CapabilityScope {
            capabilities: caps,
            annotated: annotated || !matches!(self.mode, CapabilityMode::Permissive),
        };
        self.scope_stack.push(scope);
        let saved_entry_depth = self.current_fn_entry_scope_depth;
        self.current_fn_entry_scope_depth = self.scope_stack.len();
        // See `current_actor_fn_state_fields`'s doc: any fn-typed state field
        // is opaque authority across handler dispatches -- no `let`/`assign`
        // write-site tracking crosses a message-handler boundary, so a
        // `self.<field>()` call is fail-closed to `all` for every field named
        // here, regardless of which handler wrote it or what it actually
        // holds at runtime.
        let saved_actor_fn_fields = std::mem::take(&mut self.current_actor_fn_state_fields);
        self.current_actor_fn_state_fields = state_fields
            .iter()
            .filter(|f| self.is_fn_bearing_type_inner(&f.ty, 0))
            .map(|f| f.name.clone())
            .collect();
        for handler in handlers {
            let own_params: std::collections::HashSet<String> = handler
                .params
                .iter()
                .filter(|p| self.is_fn_bearing_type(&p.ty))
                .map(|p| p.name.clone())
                .collect();
            self.current_local_container_lits =
                Self::build_local_container_lits(&handler.body, &self.fn_return_container_lits);
            self.current_local_container_types = self.build_local_container_types(&handler.body);
            self.current_actor_state_alias_locals = Self::build_actor_state_alias_locals(&handler.body);
            self.current_local_closure_caps = self.build_local_closure_caps(
                &handler.body,
                &self.fn_capabilities,
                &self.fn_return_closure_caps,
                &own_params,
                &self.current_local_container_lits,
            );
            self.current_fn_typed_params = own_params;
            // ASSAULT-F2: see `check_decl`.
            self.current_deny_callback_params = self
                .deny_callbacks_of(&handler.params, &handler.body)
                .into_iter()
                .map(|(_, n, _)| n)
                .collect();
            self.check_block(&handler.body);
            self.current_deny_callback_params.clear();
            self.current_fn_typed_params.clear();
            self.current_local_closure_caps.clear();
            self.current_local_container_lits.clear();
            self.current_local_container_types.clear();
            self.current_actor_state_alias_locals.clear();
        }
        self.current_actor_fn_state_fields = saved_actor_fn_fields;
        self.current_actor_delegated_fields = saved_delegated;
        self.current_actor_ceiling = saved_ceiling;
        self.current_fn_entry_scope_depth = saved_entry_depth;
        self.scope_stack.pop();
    }

    fn check_extern(&mut self, items: &[Decl], span: Span) {
        // Extern blocks require the Ffi capability.
        if let Some(caps) = self.current_caps() {
            if !caps.has(Capability::Ffi) {
                self.diagnostics.push(
                    Diagnostic::error("extern block requires `ffi` capability")
                        .with_caps(Vec::new(), vec!["ffi".to_string()])
                        .with_label(span, "extern block here")
                        .with_code(kryos_errors::codes::E0506),
                );
            }
        } else {
            // Top-level extern - check against module-level (no scope = no caps).
            // Extern at top level is only valid if there's an enclosing scope with ffi.
            // At module level we allow it (it's a declaration, not an invocation).
            // The actual *use* of extern functions inside capability-scoped code
            // will be caught when those functions are called.
        }

        for item in items {
            self.check_decl(item);
        }
    }

    fn check_block(&mut self, block: &kryos_ast::Block) {
        // Lexical scope for `current_locals`: bindings introduced inside this
        // block go out of scope at its end, so a sibling/later block does not
        // wrongly see them as locals (which would re-open the self-shadow gate
        // bypass). Snapshot on entry, restore on exit.
        let saved_locals = self.current_locals.clone();
        for stmt in &block.stmts {
            self.check_stmt(stmt);
        }
        self.current_locals = saved_locals;
    }

    /// Check a `deny!(caps) { body }` block. Narrows the active capability set by
    /// removing the denied capabilities, then checks the body under that narrowed,
    /// annotated scope so the existing per-call guards (E0505 builtin / E0502
    /// missing / E0507 propagation) fire on any use of a denied capability.
    fn check_deny_block(&mut self, denied: &[String], body: &kryos_ast::Block, span: Span) {
        let denied_caps: Vec<Capability> =
            denied.iter().filter_map(|s| Capability::from_str(s)).collect();
        // A deny that names no recognized capability (typo) would silently narrow
        // nothing - warn rather than no-op.
        if denied_caps.is_empty() {
            self.diagnostics.push(
                Diagnostic::warning(format!(
                    "deny!({}) names no recognized capability; the block has no effect",
                    denied.join(", ")
                ))
                .with_label(span, "deny block here")
                .with_code(kryos_errors::codes::W0500),
            );
        }
        let base = self
            .current_caps()
            .cloned()
            .unwrap_or_else(CapabilitySet::empty);
        let narrowed = base.without(&denied_caps);
        self.scope_stack.push(CapabilityScope {
            capabilities: narrowed,
            annotated: true,
        });
        self.check_block(body);
        self.scope_stack.pop();
    }

    fn check_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Let {
                value,
                name,
                pattern,
                ..
            } => {
                if let Some(expr) = value {
                    self.check_expr(expr);
                }
                // The binding comes INTO SCOPE only now, AFTER its initializer
                // is checked -- so `let leaker = leaker` checks the RHS while
                // `leaker` still resolves to the (annotated) function, and the
                // value-authority gate fires. Uses on later statements see it as
                // a local (as intended for a local named like a stdlib fn).
                self.current_locals.insert(name.clone());
                if let Some(p) = pattern {
                    Self::pattern_names(p, &mut self.current_locals);
                }
            }
            Stmt::Assign { value, target, .. } => {
                self.check_expr(target);
                self.check_expr(value);
            }
            Stmt::Return { value, .. } => {
                if let Some(expr) = value {
                    self.check_expr(expr);
                }
            }
            Stmt::If {
                condition,
                then_block,
                elif_clauses,
                else_block,
                ..
            } => {
                self.check_expr(condition);
                self.check_block(then_block);
                for (cond, block) in elif_clauses {
                    self.check_expr(cond);
                    self.check_block(block);
                }
                if let Some(block) = else_block {
                    self.check_block(block);
                }
            }
            Stmt::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                self.check_expr(iterable);
                // The loop pattern binds locals scoped to the body.
                let saved = self.current_locals.clone();
                Self::pattern_names(pattern, &mut self.current_locals);
                self.check_block(body);
                self.current_locals = saved;
            }
            Stmt::While {
                condition,
                body,
                invariants,
                ..
            } => {
                // `@invariant(e)` (v1.6 P2) never runs: `e` is checked as
                // code that holds no capability, like a `@capabilities()`
                // contract ghost, whatever the enclosing function may do.
                if !invariants.is_empty() {
                    self.scope_stack.push(CapabilityScope {
                        capabilities: CapabilitySet::empty(),
                        annotated: true,
                    });
                    for inv in invariants {
                        self.check_expr(inv);
                    }
                    self.scope_stack.pop();
                }
                self.check_expr(condition);
                self.check_block(body);
            }
            Stmt::Expr { expr, .. } => {
                self.check_expr(expr);
            }
            Stmt::Spawn { expr, span } => {
                self.check_spawn_expr(expr, *span);
            }
            Stmt::TryCatch {
                try_block,
                catch_name,
                catch_block,
                ..
            } => {
                self.check_block(try_block);
                // The catch variable is scoped to the catch block.
                let saved = self.current_locals.clone();
                self.current_locals.insert(catch_name.clone());
                self.check_block(catch_block);
                self.current_locals = saved;
            }
            Stmt::Throw { expr, .. } => {
                self.check_expr(expr);
            }
            Stmt::Select { branches, timeout, .. } => {
                for branch in branches {
                    self.check_expr(&branch.channel);
                    self.check_block(&branch.body);
                }
                if let Some(t) = timeout {
                    self.check_expr(&t.duration_ms);
                    self.check_block(&t.body);
                }
            }
            Stmt::DenyBlock { denied, body, span } => {
                self.check_deny_block(denied, body, *span);
            }
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
        }
    }

    fn check_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::FnCall { callee, args, span } => {
                // Check if the callee is a path to a capability-gated stdlib module.
                self.check_callee_capabilities(callee, args, *span);

                // Check for prohibited self-heal escalation calls.
                self.check_escalation(callee, *span);

                // Recurse into arguments (the Identifier arm flags any gated
                // builtin used as a value). Do NOT recurse into a bare-name
                // callee: its capability is already enforced by
                // check_callee_capabilities, and recursing would double-report.
                if !matches!(callee.as_ref(), Expr::Identifier { .. }) {
                    self.check_expr(callee);
                }
                for arg in args {
                    self.check_expr(arg);
                }
            }
            Expr::MethodCall {
                object,
                method,
                args,
                span,
            } => {
                // Check for prohibited self-heal escalation method calls.
                if is_escalation_action(method) {
                    self.diagnostics.push(
                        Diagnostic::error(format!(
                            "prohibited capability escalation: `{method}` cannot be called"
                        ))
                        .with_label(*span, "escalation attempt")
                        .with_note(
                            "capabilities are immutable at compile time; \
                             self-heal actions cannot escalate privileges",
                        )
                        .with_code(kryos_errors::codes::E0504),
                    );
                }

                // Propagate the method's capability requirement to the caller
                // (the previously-missing call-site check for method dispatch).
                let mut extra = self.compute_hot_extra_caps(method, args, true);
                // FAIL-CLOSED: `obj.method(...)` is sometimes really a
                // function-typed struct FIELD read and invoked (`reg.reader()`),
                // not a genuine method dispatch -- see
                // `resolve_method_field_invoke_caps`. Only engages when
                // `method` is positively confirmed to be such a field.
                extra = extra.union(&self.resolve_method_field_invoke_caps(
                    object,
                    method,
                    &self.fn_capabilities,
                    &self.current_local_closure_caps,
                    &self.current_local_container_lits,
                    &self.current_local_container_types,
                    &self.current_fn_typed_params,
                ));
                // FAIL-CLOSED: `self.<field>()` invoking one of the current
                // actor's own FN-TYPED state fields - see
                // `resolve_actor_self_field_invoke_caps`'s doc (LEDGER item
                // 18). No-op outside an actor handler body (the tracked set
                // is empty there).
                extra = extra.union(&self.resolve_actor_self_field_invoke_caps(object, method));
                // ASSAULT-F6: a receiver of a proven declared type is charged
                // that type's own method, not every method of the name.
                let caps_key = self.method_caps_key(expr, method);
                self.enforce_callee_name_keyed(method, *span, false, &extra, args, &caps_key);
                self.check_deny_callback_args(method, args, CallForm::Method, *span);
                self.check_stored_fn_param_args(method, args, CallForm::Method, *span);

                self.check_expr(object);
                for arg in args {
                    self.check_expr(arg);
                }
            }
            Expr::StaticMethodCall {
                type_name,
                method,
                args,
                span,
                ..
            } => {
                // Same call-site propagation for `Type::method()` static
                // dispatch. The parser turns ANY `Ident::name(args)` into a
                // StaticMethodCall, and the checker/MIR lower an unknown
                // `type_name` to a bare call to `name` - so
                // `NotAType::file_write(..)` actually invokes the builtin.
                // If `method` is a gated builtin name, gate it (backlog #38):
                // pass is_builtin_name so the E0505 builtin gate fires, just
                // as it does for the ordinary `file_write(..)` call shape.
                // A DECLARED struct/enum receiver is the exception (B1): MIR
                // lowers `Db::exec(..)` to `Db__exec`, the type's own static
                // method, so it is gated by that method's caps and not by the
                // builtin of the same name.
                let is_gated_builtin = required_capability_for_builtin(method).is_some()
                    && !self.declared_type_names.contains(type_name);
                let extra = self.compute_hot_extra_caps(method, args, true);
                self.enforce_callee_name(method, *span, is_gated_builtin, &extra, args);
                self.check_deny_callback_args(method, args, CallForm::Static, *span);
                self.check_stored_fn_param_args(method, args, CallForm::Static, *span);
                for arg in args {
                    self.check_expr(arg);
                }
            }
            Expr::FieldAccess { object, .. } => {
                self.check_expr(object);
            }
            Expr::IndexAccess { object, index, .. } => {
                self.check_expr(object);
                self.check_expr(index);
            }
            Expr::BinaryOp { left, right, .. } => {
                self.check_expr(left);
                self.check_expr(right);
            }
            Expr::UnaryOp { operand, .. } => {
                self.check_expr(operand);
            }
            Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
                for elem in elements {
                    self.check_expr(elem);
                }
            }
            Expr::MapLiteral { entries, .. } => {
                for (k, v) in entries {
                    self.check_expr(k);
                    self.check_expr(v);
                }
            }
            Expr::StructLiteral { fields, .. } => {
                for (_, expr) in fields {
                    self.check_expr(expr);
                }
            }
            Expr::Lambda { params, body, .. } => {
                // Lambdas inherit the enclosing scope's capabilities.
                //
                // Fold this lambda's OWN parameter names into the
                // fn-typed-parameter set for the duration of checking its
                // body, mirroring a NAMED function's own params
                // (`current_fn_typed_params`). Without this, a
                // TRANSPARENT-FORWARDING inline lambda (`|f| f()`) invoking
                // its own bound parameter is flagged as a bad direct
                // invocation by the fail-closed default even though the
                // ENCLOSING call site (`map(tools, |f| f())`) already
                // resolves and enforces its real authority correctly via
                // `accumulate_hot_extra_caps` (see `resolve_closure_caps`'s
                // `Lambda` arm) -- this would
                // otherwise be a spurious SECOND, wrong diagnostic for
                // exactly the call the outer machinery already accounts for.
                let saved = self.current_fn_typed_params.clone();
                let saved_transparent = self.transparent_lambda_params.clone();
                // The lambda's parameters are also LOCALS of its body: they
                // shadow any global of the same name in call position, so a
                // `|max| max()` must not count as a call to the builtin (B1b).
                let saved_locals = self.current_locals.clone();
                self.current_locals
                    .extend(params.iter().map(|p| p.name.clone()));
                self.current_fn_typed_params
                    .extend(params.iter().map(|p| p.name.clone()));
                self.transparent_lambda_params
                    .extend(params.iter().map(|p| p.name.clone()));
                self.check_expr(body);
                self.current_fn_typed_params = saved;
                self.transparent_lambda_params = saved_transparent;
                self.current_locals = saved_locals;
            }
            Expr::IfExpr {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                self.check_expr(condition);
                self.check_block(then_branch);
                if let Some(block) = else_branch {
                    self.check_block(block);
                }
            }
            Expr::MatchExpr { subject, arms, .. } => {
                self.check_expr(subject);
                for arm in arms {
                    self.check_expr(&arm.body);
                    if let Some(guard) = &arm.guard {
                        self.check_expr(guard);
                    }
                }
            }
            Expr::PipeExpr { left, right, span } => {
                // `a |> f` INVOKES `f` with `a`. This arm used to recurse into
                // both sides and nothing else, which never treated `right` as a
                // CALLEE -- so the pipe spelling of a call was not gated at all
                // while the identical `f(a)` was fully gated (LEDGER item 36:
                // it defeated `deny!()` under both enforcement modes). Route it
                // through the same call gate as `Expr::FnCall`, with `left` as
                // the single argument, so hot-param attribution and the
                // fail-closed direct-invoke path both see it.
                // Only the BARE form `a |> f` needs this: there, `right` IS the
                // function value being invoked and nothing else gated it. The
                // partial-application forms (`a |> f(b)`, `a |> obj.m(b)`,
                // `a |> T::m(b)`) are a different shape -- the real callee is
                // the inner `f`/`m`, which the recursion below already gates by
                // name. Treating those as a direct fn-value invocation made
                // `5 |> padd(10)` demand `all` and falsely rejected
                // conf_functions.kry, so they are deliberately excluded here.
                if !matches!(
                    right.as_ref(),
                    Expr::FnCall { .. } | Expr::MethodCall { .. } | Expr::StaticMethodCall { .. }
                ) {
                    self.check_callee_capabilities(
                        right,
                        std::slice::from_ref(left.as_ref()),
                        *span,
                    );
                    self.check_escalation(right, *span);
                }
                self.check_expr(left);
                // Same reason as the FnCall arm: a bare-name callee is already
                // enforced above, and recursing would double-report it.
                if !matches!(right.as_ref(), Expr::Identifier { .. }) {
                    self.check_expr(right);
                }
            }
            Expr::Borrow { inner, .. }
            | Expr::Deref { inner, .. }
            | Expr::SharedExpr { inner, .. }
            | Expr::MoveExpr { inner, .. }
            | Expr::WeakExpr { inner, .. } => {
                self.check_expr(inner);
            }
            Expr::ComptimeBlock { body, .. }
            | Expr::QuantumBlock { body, .. }
            | Expr::UnsafeBlock { body, .. } => {
                self.check_block(body);
            }
            Expr::Cast { expr, ty, span } => {
                // G4-V1: a cast to a raw pointer type is the only way user code
                // gets a raw pointer (no stdlib function or builtin returns one),
                // and `unsafe { *p }` / `unsafe { *p = v }` then read and write
                // any address. The cast is the authority: `ffi` in user code.
                if type_expr_has_pointer(ty) {
                    // A manifest lists it like any gated call, gate or not:
                    // a review tool never hides a raw-memory entry point.
                    let mut gated = CapabilitySet::empty();
                    gated.insert(Capability::Ffi);
                    self.sink_sites.push(SinkSite {
                        callee: "as *T".to_string(),
                        kind: SinkKind::Gated(gated),
                        arg: None,
                        arg_span: Some(expr.span()),
                        span: *span,
                    });
                }
                if crate::model::raw_memory_gated()
                    && type_expr_has_pointer(ty)
                    && (self.strict_mode() || self.has_annotated_scope())
                {
                    if let Some(caps) = self.current_caps() {
                        if !caps.satisfies_required(&Capability::Ffi) {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "raw pointer cast `as *T` requires `ffi` capability: it turns any value into a readable and writable address".to_string(),
                                )
                                .with_caps(Vec::new(), vec!["ffi".to_string()])
                                .with_label(*span, "requires `ffi`")
                                .with_note("add `@capabilities(ffi)` to the enclosing function or actor")
                                .with_code(kryos_errors::codes::E0505),
                            );
                        }
                    }
                }
                self.check_expr(expr);
            }
            Expr::Block { block, .. } => {
                self.check_block(block);
            }
            Expr::Await { value, .. } => {
                self.check_expr(value);
            }
            Expr::RangeExpr { start, end, .. } => {
                if let Some(s) = start {
                    self.check_expr(s);
                }
                if let Some(e) = end {
                    self.check_expr(e);
                }
            }
            Expr::InterpolatedString { parts, .. } => {
                for part in parts {
                    if let kryos_ast::StringPart::Expr(e) = part {
                        self.check_expr(e);
                    }
                }
            }
            // A bare identifier that names a gated builtin, evaluated as a
            // VALUE (let/assign/return/array/struct/pipe/arg - anywhere that is
            // not the direct callee of a call), delegates that builtin's
            // authority and must be declared. The FnCall arm deliberately does
            // not recurse into a bare-name callee, so this never double-fires.
            Expr::Identifier { name, span } => {
                // A function (or extern) taken as a value delegates its
                // authority wherever it is later invoked: record it here, for
                // `file_capability_report`, under its own callee label.
                if !self.current_locals.contains(name)
                    && (self.defined_fns.contains(name) || self.is_extern_fn(name))
                {
                    self.record_sink_site(name, *span, false, &[], name);
                    if let Some(site) = self.sink_sites.last_mut() {
                        site.callee = format!("{name} (as value)");
                    }
                }
                self.check_builtin_value_ref(expr, *span);
            }
            // Literals - no capability concerns.
            Expr::IntLiteral { .. }
            | Expr::FloatLiteral { .. }
            | Expr::StringLiteral { .. }
            | Expr::CharLiteral { .. }
            | Expr::BoolLiteral { .. }
            | Expr::NoneLiteral { .. } => {}
        }
    }

    /// Check a function call's callee to see if it references a capability-gated path.
    ///
    /// We resolve simple dotted paths like `std.net.TcpStream.connect(...)` by
    /// walking field access chains. This also catches direct calls to
    /// identifiers that match stdlib path patterns, bare builtin function
    /// calls (like `file_write`), and cross-function capability propagation.
    fn check_callee_capabilities(&mut self, callee: &Expr, args: &[Expr], call_span: Span) {
        let segments = self.resolve_path(callee);

        // 1. Check qualified stdlib paths (e.g. std.io.write_file).
        if let Some(required_cap) = required_capability_for_path(&segments) {
            let mut gated = CapabilitySet::empty();
            gated.insert(required_cap);
            self.sink_sites.push(SinkSite {
                callee: segments.join("::"),
                kind: SinkKind::Gated(gated),
                arg: literal_first_arg(args),
                arg_span: args_span(args),
                span: call_span,
            });
            if let Some(caps) = self.current_caps() {
                if !caps.satisfies_required(&required_cap) {
                    self.diagnostics.push(
                        Diagnostic::error(format!(
                            "call to `{}` requires `{required_cap}` capability",
                            segments.join("::")
                        ))
                        .with_caps(Vec::new(), vec![required_cap.to_string()])
                        .with_label(call_span, format!("requires `{required_cap}`"))
                        .with_note(format!(
                            "add `@capabilities({required_cap})` to the enclosing function or actor"
                        ))
                        .with_code(kryos_errors::codes::E0502),
                    );
                }
            }
        }

        // 2+3. Bare builtin requirement + cross-function propagation, keyed on
        //      the single-segment callee name. Shared with method / static
        //      dispatch (see `enforce_callee_name`).
        let mut callee_is_named = false;
        if segments.len() == 1 {
            // CLOSURE-LAUNDERING FIX: attribute the authority of whatever
            // closure/fn-value is ACTUALLY passed at this call site into any
            // hot (invoked) fn-typed parameter position - see
            // `compute_hot_extra_caps`.
            let extra = self.compute_hot_extra_caps(&segments[0], args, false);
            self.enforce_callee_name(&segments[0], call_span, true, &extra, args);
            self.check_deny_callback_args(&segments[0], args, CallForm::Bare, call_span);
            // A local (fn-typed parameter, `let`, `for`, `match`, `catch`
            // binding) shadows every global of the same name in call
            // position, so it is never "named" (B1b; see the same rule in
            // `collect_caps_expr`).
            callee_is_named = !self.current_locals.contains(&segments[0])
                && (self.defined_fns.contains(&segments[0])
                    || self.actor_names.contains(&segments[0])
                    || self.enum_variant_names.contains(&segments[0])
                    || is_known_builtin_name(&segments[0])
                    || self.is_extern_fn(&segments[0]));
        }

        // FAIL-CLOSED DEFAULT: everything above only enforces a call whose
        // callee resolves to a KNOWN function/builtin/extern NAME (so it can
        // be looked up in `hot_params`/`fn_capabilities` by name). A callee
        // that is instead a first-class fn-value with no such name -- a bare
        // local (`r()`), a container element (`arr[0]()`, `m["k"][0]()`), or
        // any field/index chain into one -- was never checked at all,
        // regardless of what it carries. Resolve it directly and require
        // whatever it actually needs; an unresolvable provenance requires
        // `all` rather than silently requiring nothing. See
        // `resolve_direct_invoke_caps`.
        //
        // THE MULTI-SEGMENT GUARD (LEDGER items 32 and 38). This used to be
        // gated on `segments.len() <= 1`, whose comment asserted that "a
        // multi-segment path is always a qualified stdlib call, already fully
        // handled above". That is false for a FIELD CHAIN INTO A LOCAL VALUE:
        // `pair.1()` and `x.0()` resolve to `["pair","1"]` / `["x","0"]`, so
        // the whole fail-closed path was skipped and the call went ungated
        // under BOTH enforcement modes (measured, with the exact trace, in
        // tools/loop/ESCAPE-ROUTING.md).
        //
        // The correct discriminator is not the segment COUNT but the ROOT: a
        // chain rooted at a local/param is a first-class value being invoked
        // and must be resolved; a chain rooted at a module name is a qualified
        // path and is handled above. Anything else keeps the old behaviour, so
        // this widens enforcement by exactly the value-chain case.
        let roots_at_local = Self::decompose_container_path(callee)
            .is_some_and(|(root, path)| !path.is_empty() && self.current_locals.contains(root));
        if !callee_is_named
            && (segments.len() <= 1 || roots_at_local)
            && (self.strict_mode() || self.has_annotated_scope())
        {
            let extra = self.resolve_direct_invoke_caps(
                callee,
                &self.fn_capabilities,
                &self.current_local_closure_caps,
                &self.current_local_container_lits,
                &self.current_fn_typed_params,
            );
            self.require_direct_invoke_caps(&extra, call_span);
        }
    }

    /// Convenience wrapper over `accumulate_hot_extra_caps` for the
    /// ENFORCEMENT walk: uses the checker's live `fn_capabilities` (the
    /// final, fully-merged map) and the CURRENT function's own tracked
    /// fn-typed parameters / local closure-authority map.
    fn compute_hot_extra_caps(
        &self,
        callee_name: &str,
        args: &[Expr],
        is_method_or_static: bool,
    ) -> CapabilitySet {
        let mut extra = CapabilitySet::empty();
        self.accumulate_hot_extra_caps(
            callee_name,
            args,
            is_method_or_static,
            &mut extra,
            &self.fn_capabilities,
            &self.current_local_closure_caps,
            &self.current_local_container_lits,
            &self.current_fn_typed_params,
        );
        extra
    }

    /// Enforce the capability requirements of a call to `name` - a bare
    /// function name (`FnCall`) or a method name (`MethodCall` /
    /// `StaticMethodCall`). Two checks, both gated on the caller being an
    /// enforcing scope (strict mode, or any annotated/inferred scope):
    ///
    /// - **E0505** if `name` is a capability-gated builtin the caller does not
    ///   hold; and
    /// - **E0507** if `name` is a known function/method (annotated ceiling or
    ///   inferred set) whose capabilities exceed the caller's.
    ///
    /// Routing method dispatch through here is what closes the soundness hole
    /// where `obj.method()` / `Type::method()` could exercise authority the
    /// caller never declared (the call-site propagation was previously only
    /// wired for free-function `FnCall`s).
    ///
    /// `is_builtin_name`: whether `name` may denote a gated runtime builtin.
    /// True for free-function calls (`file_write(...)`), FALSE for method /
    /// static dispatch -- a method is never a runtime builtin, so a method
    /// merely NAMED like one (e.g. `doc.write_file()`) must NOT be force-gated
    /// by the builtin table; it is gated only by its own propagated caps.
    /// Record a call to `name` for [`file_capability_report`]: the capability
    /// the builtin / extern gates below demand, or, when they demand none, the
    /// `fn_capabilities` key the callee is charged under (resolved once the
    /// fixpoint is final, and reported only for a trusted declaration).
    fn record_sink_site(
        &mut self,
        name: &str,
        call_span: Span,
        is_builtin_name: bool,
        call_args: &[Expr],
        caps_key: &str,
    ) {
        let mut gated = CapabilitySet::empty();
        if is_builtin_name && !self.defined_fns.contains(name) {
            if let Some(cap) = required_capability_for_builtin(name) {
                gated.insert(cap);
            }
        }
        if let Some(cap) = self.required_capability_for_extern_call(name, Some(call_args)) {
            gated.insert(cap);
        }
        if self.user_native_needs_ffi(name) {
            gated.insert(Capability::Ffi);
        }
        let kind = if gated.is_empty() {
            SinkKind::Callee(caps_key.to_string())
        } else {
            SinkKind::Gated(gated)
        };
        self.sink_sites.push(SinkSite {
            callee: name.to_string(),
            kind,
            arg: literal_first_arg(call_args),
            arg_span: args_span(call_args),
            span: call_span,
        });
    }

    fn enforce_callee_name(
        &mut self,
        name: &str,
        call_span: Span,
        is_builtin_name: bool,
        extra: &CapabilitySet,
        call_args: &[Expr],
    ) {
        self.enforce_callee_name_keyed(name, call_span, is_builtin_name, extra, call_args, name);
    }

    /// `enforce_callee_name`, charging the callee's capability set read from
    /// `fn_capabilities[caps_key]`. `caps_key` is `name` for every call except a
    /// method call on a receiver of a proven declared type (ASSAULT-F6), which
    /// passes the qualified `(owner, method)` key; everything else about the
    /// call (the builtin and extern gates, the hot-argument `extra`
    /// authority, the diagnostic) is unchanged.
    fn enforce_callee_name_keyed(
        &mut self,
        name: &str,
        call_span: Span,
        is_builtin_name: bool,
        extra: &CapabilitySet,
        call_args: &[Expr],
        caps_key: &str,
    ) {
        self.record_sink_site(name, call_span, is_builtin_name, call_args, caps_key);
        if !(self.strict_mode() || self.has_annotated_scope()) {
            return;
        }

        // A user function that SHADOWS a builtin's name resolves to the user
        // function (gated only by its own propagated caps below), so it must not
        // be force-gated by the builtin table.
        if is_builtin_name && !self.defined_fns.contains(name) {
            if let Some(required_cap) = required_capability_for_builtin(name) {
                if let Some(caps) = self.current_caps() {
                    if !caps.satisfies_required(&required_cap) {
                        self.diagnostics.push(
                            Diagnostic::error(format!(
                                "builtin `{name}` requires `{required_cap}` capability"
                            ))
                            .with_caps(Vec::new(), vec![required_cap.to_string()])
                            .with_label(call_span, format!("requires `{required_cap}`"))
                            .with_note(format!(
                                "add `@capabilities({required_cap})` to the enclosing function or actor"
                            ))
                            .with_code(kryos_errors::codes::E0505),
                        );
                    }
                }
            }
        }

        // Calls to extern-declared functions are the raw FFI surface - gate
        // them like the builtin they wrap (`kryos_*`) or on `ffi` (anything
        // else). Declaring an extern is free; CALLING it demands authority.
        if let Some(required_cap) =
            self.required_capability_for_extern_call(name, Some(call_args))
        {
            if let Some(caps) = self.current_caps() {
                if !caps.satisfies_required(&required_cap) {
                    self.diagnostics.push(
                        Diagnostic::error(format!(
                            "extern function `{name}` requires `{required_cap}` capability"
                        ))
                        .with_caps(Vec::new(), vec![required_cap.to_string()])
                        .with_label(call_span, format!("requires `{required_cap}`"))
                        .with_note(format!(
                            "add `@capabilities({required_cap})` to the enclosing function or actor"
                        ))
                        .with_code(kryos_errors::codes::E0506),
                    );
                }
            }
        }
        if self.user_native_needs_ffi(name) {
            if let Some(caps) = self.current_caps() {
                if !caps.satisfies_required(&Capability::Ffi) {
                    self.diagnostics.push(
                        Diagnostic::error(format!(
                            "extern function `{name}` requires `ffi` capability"
                        ))
                        .with_caps(Vec::new(), vec!["ffi".to_string()])
                        .with_label(call_span, "requires `ffi`")
                        .with_note(
                            "a runtime native declared in your own `extern` block takes its \
                             path / buffer arguments as raw addresses, so calling it needs `ffi` \
                             as well as its own capability; call the builtin or stdlib wrapper \
                             instead",
                        )
                        .with_code(kryos_errors::codes::E0506),
                    );
                }
            }
        }

        // Union in the call-site-specific authority carried by any hot
        // fn-typed argument (see `compute_hot_extra_caps`) - this is what
        // makes `zero_cap_tool(reader)` require `fs:read` at THIS call,
        // even though `zero_cap_tool` itself has (correctly, like any HOF)
        // no capability of its own in `fn_capabilities`.
        let base_callee_caps = self
            .fn_capabilities
            .get(caps_key)
            .cloned()
            .unwrap_or_else(CapabilitySet::empty);
        let callee_caps = base_callee_caps.union(extra);
        if !callee_caps.is_empty() {
            if let Some(caller_caps) = self.current_caps() {
                if !callee_caps.is_subset_of(caller_caps) {
                    let excess = callee_caps.excess_over(caller_caps);
                    let excess_names: Vec<String> =
                        excess.iter().map(|c| c.to_string()).collect();
                    let via_closure = !extra.is_empty();
                    let note = if via_closure {
                        format!(
                            "call to `{name}` requires [{}] not granted to caller -- some of \
                             this authority is carried by a closure/fn-value ARGUMENT passed at \
                             this call site, not by `{name}`'s own declaration",
                            callee_caps
                                .iter()
                                .map(|c| c.to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    } else {
                        format!(
                            "function `{name}` has @capabilities({}) but caller lacks [{}]",
                            callee_caps
                                .iter()
                                .map(|c| c.to_string())
                                .collect::<Vec<_>>()
                                .join(", "),
                            excess_names.join(", ")
                        )
                    };
                    self.diagnostics.push(
                        Diagnostic::error(format!(
                            "call to `{name}` requires capabilities [{}] not granted to caller",
                            excess_names.join(", ")
                        ))
                        .with_caps(Vec::new(), excess_names.clone())
                        .with_label(call_span, "callee requires more capabilities")
                        .with_note(note)
                        .with_code(kryos_errors::codes::E0507),
                    );
                }
            }
        }
    }

    /// A gated builtin used as a first-class VALUE (passed as a `fn(...)`
    /// argument, or bound to a variable) hands out its authority just as much
    /// as calling it. Require the capability at the reference site so
    /// `apply(file_write, ...)` cannot smuggle `fs:write` past the boundary.
    fn check_builtin_value_ref(&mut self, expr: &Expr, span: Span) {
        if let Expr::Identifier { name, .. } = expr {
            if !(self.strict_mode() || self.has_annotated_scope()) {
                return;
            }
            // An extern fn handed out as a value carries its authority too.
            if let Some(required_cap) = self.required_capability_for_extern(name) {
                if let Some(caps) = self.current_caps() {
                    if !caps.satisfies_required(&required_cap) {
                        self.diagnostics.push(
                            Diagnostic::error(format!(
                                "extern function `{name}` used as a value requires `{required_cap}` capability"
                            ))
                            .with_caps(Vec::new(), vec![required_cap.to_string()])
                            .with_label(span, format!("requires `{required_cap}`"))
                            .with_code(kryos_errors::codes::E0506),
                        );
                    }
                }
            }
            if self.user_native_needs_ffi(name) {
                if let Some(caps) = self.current_caps() {
                    if !caps.satisfies_required(&Capability::Ffi) {
                        self.diagnostics.push(
                            Diagnostic::error(format!(
                                "extern function `{name}` used as a value requires `ffi` capability"
                            ))
                            .with_label(span, "requires `ffi`")
                            .with_code(kryos_errors::codes::E0506),
                        );
                    }
                }
            }
            if !self.defined_fns.contains(name) {
              if let Some(required_cap) = required_capability_for_builtin(name) {
                if let Some(caps) = self.current_caps() {
                    if !caps.satisfies_required(&required_cap) {
                        self.diagnostics.push(
                            Diagnostic::error(format!(
                                "builtin `{name}` used as a value requires `{required_cap}` capability"
                            ))
                            .with_caps(Vec::new(), vec![required_cap.to_string()])
                            .with_label(span, format!("requires `{required_cap}`"))
                            .with_note(format!(
                                "passing `{name}` as a function value delegates its authority; \
                                 add `@capabilities({required_cap})` to the enclosing function"
                            ))
                            .with_code(kryos_errors::codes::E0505),
                        );
                    }
                }
              }
            }
            // A USER FUNCTION (or method) with capabilities used as a first-class
            // value hands out ITS authority too. `fn h(p) { file_read(p) }` then
            // `let f = h; f(x)` / `apply(h, x)` / `Reader { f: h }` / `[h]` reached
            // a gated op through a local holding the function, which the call-site
            // gate never sees -- a capability ESCAPE. Require the function's full
            // set at the reference site, against the enclosing boundary's grants.
            // Skip names bound as LOCALS: a local variable that merely shares a
            // name with a function is not a reference to that function.
            if self.current_locals.contains(name) {
                return;
            }
            // LEDGER ASSAULT-F2: a free function that invokes a callback parameter
            // inside a `deny!` is checked at its direct call sites only. Handed
            // out as a value it would be called where no argument is in view.
            if self
                .deny_callback_params
                .get(name)
                .is_some_and(|ds| ds.iter().any(|d| d.kind == DeclKind::Free))
            {
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "function `{name}` invokes a callback parameter inside a `deny!` block and cannot be used as a value"
                    ))
                    .with_label(span, "used as a function value")
                    .with_note(format!(
                        "`{name}` is checked at its direct call sites, where the callback \
                         passed to it is in view; call it directly instead of handing it out"
                    ))
                    .with_code(kryos_errors::codes::E0507),
                );
            }
            if let Some(fn_caps) = self.fn_capabilities.get(name).cloned() {
                if let Some(caps) = self.current_caps() {
                    if !fn_caps.is_subset_of(caps) {
                        let excess = fn_caps.excess_over(caps);
                        let excess_names: Vec<String> =
                            excess.iter().map(|c| c.to_string()).collect();
                        self.diagnostics.push(
                            Diagnostic::error(format!(
                                "function `{name}` used as a value requires capabilities [{}] not granted here",
                                excess_names.join(", ")
                            ))
                            .with_caps(Vec::new(), excess_names.clone())
                            .with_label(span, "delegates its authority")
                            .with_note(format!(
                                "referencing `{name}` as a value hands out its authority; \
                                 add `@capabilities({})` to the enclosing function",
                                excess_names.join(", ")
                            ))
                            .with_code(kryos_errors::codes::E0507),
                        );
                    }
                }
            }
        }
    }

    /// Check if a callee expression is a prohibited escalation action.
    fn check_escalation(&mut self, callee: &Expr, span: Span) {
        let segments = self.resolve_path(callee);
        if let Some(last) = segments.last() {
            if is_escalation_action(last) {
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "prohibited capability escalation: `{last}` cannot be called"
                    ))
                    .with_label(span, "escalation attempt")
                    .with_note(
                        "capabilities are immutable at compile time; \
                         self-heal actions cannot escalate privileges",
                    )
                    .with_code(kryos_errors::codes::E0504),
                );
            }
        }
    }

    /// Check a spawn expression against current capabilities.
    ///
    /// When spawning, the spawned entity's capabilities must not exceed
    /// the current scope's capabilities.
    fn check_spawn_expr(&mut self, expr: &Expr, span: Span) {
        // The spawn itself is checked - any function/actor being spawned
        // will have its capabilities checked via attenuation rules.
        // Here we flag the spawn site if there's no enclosing capability scope.
        self.check_expr(expr);

        // Additional: if spawning a struct literal (actor), check annotations would
        // apply at the actor declaration site (already handled by check_actor).
        // This is here for completeness - spawn-site checks are structural.
        let _ = span;
    }

    /// Resolve a callee expression into path segments.
    ///
    /// `std.net.connect(...)` → `["std", "net", "connect"]`
    fn resolve_path(&self, expr: &Expr) -> Vec<String> {
        match expr {
            Expr::Identifier { name, .. } => vec![name.clone()],
            Expr::FieldAccess { object, field, .. } => {
                let mut segments = self.resolve_path(object);
                segments.push(field.clone());
                segments
            }
            _ => Vec::new(),
        }
    }

    /// Validate that `@capabilities(...)` annotations only contain recognized names.
    fn validate_capability_annotations(&mut self, annotations: &[Annotation]) {
        for ann in annotations {
            if ann.name == "capabilities" {
                for arg in &ann.args {
                    if Capability::from_str(arg).is_none() {
                        self.diagnostics.push(
                            Diagnostic::warning(format!(
                                "unknown capability `{arg}` in @capabilities annotation"
                            ))
                            .with_label(ann.span, format!("`{arg}` is not recognized"))
                            .with_note(
                                "known capabilities: net, io, ffi, compute, crypto, \
                                 process, env, term, db, time, all"
                                    .to_string(),
                            )
                            .with_code("W-CAP-UNKNOWN"),
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kryos_ast::{Block, MessageHandler};
    use kryos_errors::Span;

    fn span() -> Span {
        Span::DUMMY
    }

    fn ann(name: &str, args: Vec<&str>) -> Annotation {
        Annotation {
            name: name.to_string(),
            args: args.into_iter().map(|s| s.to_string()).collect(),
            span: span(),
            expr: None,
        }
    }

    fn empty_block() -> Block {
        Block {
            stmts: Vec::new(),
            span: span(),
        }
    }

    fn stdlib_call(module: &str, func: &str) -> Expr {
        Expr::FnCall {
            callee: Box::new(Expr::FieldAccess {
                object: Box::new(Expr::FieldAccess {
                    object: Box::new(Expr::Identifier {
                        name: "std".into(),
                        span: span(),
                    }),
                    field: module.into(),
                    span: span(),
                }),
                field: func.into(),
                span: span(),
            }),
            args: vec![],
            span: span(),
        }
    }

    fn fn_decl(name: &str, caps: Vec<&str>, body_stmts: Vec<Stmt>) -> Decl {
        Decl::Function {
            name: name.to_string(),
            generics: vec![],
            params: vec![],
            ret_ty: None,
            body: Some(Block {
                stmts: body_stmts,
                span: span(),
            }),
            public: false,
            is_async: false,
            annotations: if caps.is_empty() {
                vec![]
            } else {
                vec![ann("capabilities", caps)]
            },
            doc_comments: vec![],
            span: span(),
        }
    }

    #[test]
    fn deny_block_narrows_net_inside_net_fn() {
        // @capabilities(net) fn guarded() { deny!(net) { http_get() } }
        // deny removes net inside the block -> http_get (needs net:http) errors E0505.
        let deny = Stmt::DenyBlock {
            denied: vec!["net".to_string()],
            body: Block {
                stmts: vec![Stmt::Expr {
                    expr: builtin_call("http_get"),
                    span: span(),
                }],
                span: span(),
            },
            span: span(),
        };
        let module = Module {
            name: "test".into(),
            declarations: vec![fn_decl("guarded", vec!["net"], vec![deny])],
            span: span(),
        };
        let diags = check_capabilities(&module, false);
        assert!(
            diags.iter().any(|d| d.code.as_deref() == Some("E0505")),
            "expected E0505 for http_get inside deny!(net), got: {diags:?}"
        );
    }

    #[test]
    fn deny_block_allows_non_denied_cap() {
        // @capabilities(net, io) fn { deny!(net) { file_write() } }
        // file_write needs fs:write (covered by io); deny!(net) keeps io -> no error.
        let deny = Stmt::DenyBlock {
            denied: vec!["net".to_string()],
            body: Block {
                stmts: vec![Stmt::Expr {
                    expr: builtin_call("file_write"),
                    span: span(),
                }],
                span: span(),
            },
            span: span(),
        };
        let module = Module {
            name: "test".into(),
            declarations: vec![fn_decl("guarded", vec!["net", "io"], vec![deny])],
            span: span(),
        };
        let diags = check_capabilities(&module, false);
        let errors: Vec<_> = diags.iter().filter(|d| d.is_error()).collect();
        assert!(
            errors.is_empty(),
            "deny!(net) must not break a file_write covered by io, got: {diags:?}"
        );
    }

    #[test]
    fn no_capabilities_no_stdlib_no_errors() {
        let module = Module {
            name: "test".into(),
            declarations: vec![fn_decl("main", vec![], vec![])],
            span: span(),
        };
        let diags = check_capabilities(&module, false);
        assert!(diags.is_empty());
    }

    #[test]
    fn using_net_with_capability_is_ok() {
        let call = stdlib_call("net", "connect");
        let module = Module {
            name: "test".into(),
            declarations: vec![fn_decl(
                "do_net",
                vec!["net"],
                vec![Stmt::Expr {
                    expr: call,
                    span: span(),
                }],
            )],
            span: span(),
        };
        let diags = check_capabilities(&module, false);
        assert!(diags.is_empty(), "expected no errors, got: {diags:?}");
    }

    #[test]
    fn using_net_without_capability_is_error() {
        let call = stdlib_call("net", "connect");
        let module = Module {
            name: "test".into(),
            declarations: vec![fn_decl(
                "do_net",
                vec![],
                vec![Stmt::Expr {
                    expr: call,
                    span: span(),
                }],
            )],
            span: span(),
        };
        let diags = check_capabilities(&module, false);
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("requires `net` capability"));
        assert_eq!(diags[0].code.as_deref(), Some("E0502"));
    }

    #[test]
    fn attenuation_child_exceeds_parent() {
        // The AST doesn't nest functions as Decls inside function bodies,
        // so we test attenuation via an actor whose handler scope is limited.
        let actor = Decl::Actor {
            name: "MyActor".into(),
            state_fields: vec![],
            handlers: vec![MessageHandler {
                name: "handle".into(),
                params: vec![],
                ret_ty: None,
                body: empty_block(),
                span: span(),
            }],
            annotations: vec![ann("capabilities", vec!["net"])],
            doc_comments: vec![],
            span: span(),
        };

        // Inner function declared inside actor scope - we test this by
        // building a module with just the outer function, and pushing a
        // manual scope to demonstrate. Instead, let's use the public API properly:
        // Module-level functions don't have a parent scope, so attenuation
        // doesn't apply there. We test attenuation through actors and nested decls.
        let module = Module {
            name: "test".into(),
            declarations: vec![actor],
            span: span(),
        };
        // This should pass - the actor has `net` and the handler uses nothing.
        let diags = check_capabilities(&module, false);
        assert!(diags.is_empty());
    }

    #[test]
    fn escalation_via_method_call_is_error() {
        let escalation = Expr::MethodCall {
            object: Box::new(Expr::Identifier {
                name: "self".into(),
                span: span(),
            }),
            method: "add_capability".into(),
            args: vec![],
            span: span(),
        };

        let module = Module {
            name: "test".into(),
            declarations: vec![fn_decl(
                "try_escalate",
                vec!["net"],
                vec![Stmt::Expr {
                    expr: escalation,
                    span: span(),
                }],
            )],
            span: span(),
        };
        let diags = check_capabilities(&module, false);
        assert!(!diags.is_empty());
        assert!(diags
            .iter()
            .any(|d| d.code.as_deref() == Some("E0504")));
    }

    #[test]
    fn escalation_via_fn_call_is_error() {
        let escalation = Expr::FnCall {
            callee: Box::new(Expr::Identifier {
                name: "widen_sandbox".into(),
                span: span(),
            }),
            args: vec![],
            span: span(),
        };

        let module = Module {
            name: "test".into(),
            declarations: vec![fn_decl(
                "try_escalate",
                vec!["net"],
                vec![Stmt::Expr {
                    expr: escalation,
                    span: span(),
                }],
            )],
            span: span(),
        };
        let diags = check_capabilities(&module, false);
        assert!(!diags.is_empty());
        assert!(diags
            .iter()
            .any(|d| d.code.as_deref() == Some("E0504")));
    }

    #[test]
    fn all_capability_grants_everything() {
        // Using std::net, std::io, std::crypto in a function with `all`.
        let calls = vec![
            Stmt::Expr {
                expr: stdlib_call("net", "connect"),
                span: span(),
            },
            Stmt::Expr {
                expr: stdlib_call("io", "read"),
                span: span(),
            },
            Stmt::Expr {
                expr: stdlib_call("crypto", "hash"),
                span: span(),
            },
        ];

        let module = Module {
            name: "test".into(),
            declarations: vec![fn_decl("god_mode", vec!["all"], calls)],
            span: span(),
        };
        let diags = check_capabilities(&module, false);
        assert!(
            diags.is_empty(),
            "expected no errors with `all`, got: {diags:?}"
        );
    }

    // -------------------------------------------------------------------
    // Strict mode tests (--strict-capabilities / deny-by-default).
    //
    // These exercise the public `check_capabilities(module, strict)` switch
    // so the wiring stays end-to-end: pipeline.rs -> check_capabilities
    // -> CapabilityChecker { strict_mode } -> per-call guard.
    // -------------------------------------------------------------------

    /// Build a bare-name builtin call expression (e.g. `file_write()`),
    /// which is what the strict-mode path enforces against.
    fn builtin_call(name: &str) -> Expr {
        Expr::FnCall {
            callee: Box::new(Expr::Identifier {
                name: name.into(),
                span: span(),
            }),
            args: vec![],
            span: span(),
        }
    }

    #[test]
    fn strict_unannotated_with_file_write_is_error() {
        // Unannotated function that calls `file_write` (requires `fs:write`).
        // In strict mode this must surface E0505 at the call site.
        let module = Module {
            name: "test".into(),
            declarations: vec![fn_decl(
                "leaks",
                vec![],
                vec![Stmt::Expr {
                    expr: builtin_call("file_write"),
                    span: span(),
                }],
            )],
            span: span(),
        };
        let diags = check_capabilities(&module, true);
        let errors: Vec<_> = diags.iter().filter(|d| d.is_error()).collect();
        assert_eq!(
            errors.len(),
            1,
            "expected exactly one E0505 error, got: {diags:?}"
        );
        assert_eq!(errors[0].code.as_deref(), Some("E0505"));
        assert!(errors[0].message.contains("file_write"));
        assert!(errors[0].message.contains("`fs:write`"));
    }

    #[test]
    fn nonstrict_unannotated_with_file_write_is_ok() {
        // Same module as above, but with strict=false - the existing
        // opt-in behaviour. No errors should be raised.
        let module = Module {
            name: "test".into(),
            declarations: vec![fn_decl(
                "leaks",
                vec![],
                vec![Stmt::Expr {
                    expr: builtin_call("file_write"),
                    span: span(),
                }],
            )],
            span: span(),
        };
        let diags = check_capabilities(&module, false);
        assert!(
            diags.iter().all(|d| !d.is_error()),
            "non-strict mode must not error on unannotated builtin calls, got: {diags:?}"
        );
    }

    #[test]
    fn strict_unannotated_with_no_gated_calls_is_ok() {
        // Unannotated function that touches nothing capability-gated.
        // Strict mode must NOT error - we only deny gated builtins, not
        // every function definition.
        let module = Module {
            name: "test".into(),
            declarations: vec![fn_decl("pure", vec![], vec![])],
            span: span(),
        };
        let diags = check_capabilities(&module, true);
        assert!(
            diags.iter().all(|d| !d.is_error()),
            "pure function in strict mode must have no errors, got: {diags:?}"
        );
    }

    #[test]
    fn strict_annotated_with_matching_cap_is_ok() {
        // Annotated @capabilities(io) function calling file_write.
        // Strict mode must accept this - the annotation grants exactly
        // what the call needs.
        let module = Module {
            name: "test".into(),
            declarations: vec![fn_decl(
                "writer",
                vec!["io"],
                vec![Stmt::Expr {
                    expr: builtin_call("file_write"),
                    span: span(),
                }],
            )],
            span: span(),
        };
        let diags = check_capabilities(&module, true);
        assert!(
            diags.iter().all(|d| !d.is_error()),
            "annotated function with matching cap must not error in strict mode, got: {diags:?}"
        );
    }

    #[test]
    fn unknown_capability_name_warns() {
        let module = Module {
            name: "test".into(),
            declarations: vec![Decl::Function {
                name: "bad_caps".into(),
                generics: vec![],
                params: vec![],
                ret_ty: None,
                body: Some(empty_block()),
                public: false,
                is_async: false,
                annotations: vec![ann("capabilities", vec!["net", "banana"])],
                doc_comments: vec![],
                span: span(),
            }],
            span: span(),
        };
        let diags = check_capabilities(&module, false);
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("banana"));
        assert_eq!(diags[0].code.as_deref(), Some("W-CAP-UNKNOWN"));
    }

    // -----------------------------------------------------------------
    // Inferred mode (--capabilities-mode=inferred / deny-by-default with
    // interior inference). These prove: helpers need no annotation, the
    // boundary (main / annotated fns) is where deny-by-default bites, and
    // authority cannot leak past an unannotated boundary.
    // -----------------------------------------------------------------

    fn call(name: &str) -> Stmt {
        Stmt::Expr {
            expr: builtin_call(name),
            span: span(),
        }
    }

    fn infer(decls: Vec<Decl>) -> Vec<Diagnostic> {
        let module = Module {
            name: "test".into(),
            declarations: decls,
            span: span(),
        };
        check_capabilities_mode(&module, CapabilityMode::Inferred)
    }

    #[test]
    fn inferred_helper_needs_no_annotation() {
        // main @capabilities(fs:write) { helper() }   fn helper() { file_write() }
        // helper is unannotated; inference covers it. Zero errors.
        let helper = fn_decl("helper", vec![], vec![call("file_write")]);
        let main = fn_decl("main", vec!["fs:write"], vec![call("helper")]);
        let diags = infer(vec![main, helper]);
        assert!(diags.is_empty(), "expected clean, got {diags:?}");
    }

    #[test]
    fn inferred_unannotated_main_transitive_write_is_error() {
        // fn main() { helper() }   fn helper() { file_write() }
        // main declares nothing -> deny-by-default: the transitively-required
        // fs:write must be declared on main. Error names the missing cap.
        let helper = fn_decl("helper", vec![], vec![call("file_write")]);
        let main = fn_decl("main", vec![], vec![call("helper")]);
        let diags = infer(vec![main, helper]);
        assert!(
            diags.iter().any(|d| d.code.as_deref() == Some("E0507")),
            "expected E0507 at the boundary, got {diags:?}"
        );
    }

    #[test]
    fn inferred_unannotated_main_direct_builtin_is_error() {
        // fn main() { file_write() }  -> E0505 at the boundary.
        let main = fn_decl("main", vec![], vec![call("file_write")]);
        let diags = infer(vec![main]);
        assert!(
            diags.iter().any(|d| d.code.as_deref() == Some("E0505")),
            "expected E0505, got {diags:?}"
        );
    }

    #[test]
    fn inferred_annotated_main_covers_direct_builtin() {
        let main = fn_decl("main", vec!["fs:write"], vec![call("file_write")]);
        assert!(infer(vec![main]).is_empty());
    }

    #[test]
    fn inferred_pure_helper_is_authority_free() {
        // fn main() { pure() }  fn pure() { println-like/no builtins }  -> clean.
        // A helper that touches no capability provably requires none, so an
        // unannotated main calling it is fine.
        let pure = fn_decl("pure", vec![], vec![call("some_local_fn")]);
        let leaf = fn_decl("some_local_fn", vec![], vec![]);
        let main = fn_decl("main", vec![], vec![call("pure")]);
        assert!(infer(vec![main, pure, leaf]).is_empty());
    }

    #[test]
    fn inferred_chain_depth_three_propagates() {
        // a @capabilities(fs:write) -> b -> c -> file_write ; b,c unannotated.
        let c = fn_decl("c", vec![], vec![call("file_write")]);
        let b = fn_decl("b", vec![], vec![call("c")]);
        let a = fn_decl("a", vec!["fs:write"], vec![call("b")]);
        // `a` is the boundary; give it a main caller so nothing dangles.
        let main = fn_decl("main", vec!["fs:write"], vec![call("a")]);
        let diags = infer(vec![main, a, b, c]);
        assert!(diags.is_empty(), "expected clean chain, got {diags:?}");
    }

    #[test]
    fn inferred_annotation_ceiling_is_enforced() {
        // fn helper @capabilities(fs:read) { file_write() } -> fs:write not
        // covered by the declared fs:read ceiling. E0505.
        let helper = fn_decl("helper", vec!["fs:read"], vec![call("file_write")]);
        let main = fn_decl("main", vec!["fs:read"], vec![call("helper")]);
        let diags = infer(vec![main, helper]);
        assert!(
            diags.iter().any(|d| d.code.as_deref() == Some("E0505")),
            "expected E0505 ceiling violation, got {diags:?}"
        );
    }

    #[test]
    fn inferred_ambient_builtins_never_blocked() {
        // fn main() { exit(); sleep(); }  -> ambient, no annotation needed.
        let main = fn_decl("main", vec![], vec![call("exit"), call("sleep")]);
        assert!(infer(vec![main]).is_empty());
    }

    #[test]
    fn permissive_default_unchanged_by_inference() {
        // The same unannotated-main-writes-file program is clean in Permissive.
        let main = fn_decl("main", vec![], vec![call("file_write")]);
        let module = Module {
            name: "test".into(),
            declarations: vec![main],
            span: span(),
        };
        assert!(check_capabilities_mode(&module, CapabilityMode::Permissive).is_empty());
    }

    // --- Soundness: authority must not leak through method / static dispatch
    // or through gated builtins passed as first-class values (regression tests
    // for holes found by adversarial review). ---

    fn method_call(recv: &str, method: &str) -> Stmt {
        Stmt::Expr {
            expr: Expr::MethodCall {
                object: Box::new(Expr::Identifier {
                    name: recv.into(),
                    span: span(),
                }),
                method: method.into(),
                args: vec![],
                span: span(),
            },
            span: span(),
        }
    }

    fn impl_with_method(target: &str, method: Decl) -> Decl {
        Decl::Impl {
            target: target.into(),
            trait_name: None,
            generics: vec![],
            methods: vec![method],
            doc_comments: vec![],
            span: span(),
        }
    }

    #[test]
    fn inferred_method_call_authority_is_caught() {
        // impl Sink { fn write(self) { file_write(...) } }  (unannotated method)
        // fn main() { s.write() }  (unannotated) -> deny-by-default at boundary.
        // Before the fix, MethodCall never propagated and this LEAKED.
        let write = fn_decl("write", vec![], vec![call("file_write")]);
        let imp = impl_with_method("Sink", write);
        let main = fn_decl("main", vec![], vec![method_call("s", "write")]);
        let diags = infer(vec![imp, main]);
        assert!(
            diags.iter().any(|d| d.is_error()),
            "method-dispatch authority must be caught at the boundary, got {diags:?}"
        );
    }

    #[test]
    fn inferred_method_call_authority_ok_when_declared() {
        // Same, but main declares fs:write -> inference threads it, no error.
        let write = fn_decl("write", vec![], vec![call("file_write")]);
        let imp = impl_with_method("Sink", write);
        let main = fn_decl("main", vec!["fs:write"], vec![method_call("s", "write")]);
        let diags = infer(vec![imp, main]);
        assert!(diags.is_empty(), "declared main must pass, got {diags:?}");
    }

    fn let_stmt(name: &str, value: Expr) -> Stmt {
        Stmt::Let {
            name: name.into(),
            ty: None,
            value: Some(value),
            pattern: None,
            mutable: false,
            span: span(),
        }
    }

    fn ident(name: &str) -> Expr {
        Expr::Identifier {
            name: name.into(),
            span: span(),
        }
    }

    #[test]
    fn inferred_builtin_let_bound_is_caught() {
        // fn main() { let f = file_write }  -- binding a gated builtin to a
        // variable delegates its authority; unannotated main must be rejected.
        // (Non-argument value position -- the second-pass leak.)
        let main = fn_decl("main", vec![], vec![let_stmt("f", ident("file_write"))]);
        let diags = infer(vec![main]);
        assert!(
            diags.iter().any(|d| d.code.as_deref() == Some("E0505")),
            "let-bound gated builtin must require its cap, got {diags:?}"
        );
    }

    #[test]
    fn inferred_builtin_returned_is_caught() {
        // fn get() { return file_write }  -- returning a gated builtin exposes
        // its authority. get's inferred set must include fs:write and propagate.
        let get = Decl::Function {
            name: "get".into(),
            generics: vec![],
            params: vec![],
            ret_ty: None,
            body: Some(Block {
                stmts: vec![Stmt::Return {
                    value: Some(ident("file_write")),
                    span: span(),
                }],
                span: span(),
            }),
            public: false,
            is_async: false,
            annotations: vec![],
            doc_comments: vec![],
            span: span(),
        };
        let main = fn_decl("main", vec![], vec![call("get")]);
        let diags = infer(vec![get, main]);
        assert!(
            diags.iter().any(|d| d.is_error()),
            "returned gated builtin must propagate to the boundary, got {diags:?}"
        );
    }

    #[test]
    fn inferred_free_fn_named_like_builtin_is_not_gated() {
        // A user-DEFINED free function named `file_write` that does pure work
        // resolves (via `defined_fns`) to the user function -- codegen dispatches
        // to it, not the builtin -- so it must NOT be forced to declare fs:write
        // (commit 69a18a3: attribute caps by resolved symbol, not by name). The
        // real, non-shadowed builtin call is still gated (see
        // inferred_unannotated_main_direct_builtin_is_error), and the value-position
        // authority escape is still caught (inferred_builtin_passed_as_value_is_caught).
        let shadow = fn_decl("file_write", vec![], vec![call("some_noop")]);
        let noop = fn_decl("some_noop", vec![], vec![]);
        let main = fn_decl("main", vec![], vec![call("file_write")]);
        let diags = infer(vec![shadow, noop, main]);
        assert!(
            diags.is_empty(),
            "a pure user fn shadowing a builtin name must not be gated, got {diags:?}"
        );
    }

    #[test]
    fn inferred_user_method_named_like_builtin_not_gated() {
        // A METHOD named `write_file` is never a runtime builtin, so method
        // dispatch must NOT force fs:write -- it is gated only by the method's
        // own (here empty) caps. This is the realistic false positive the sound
        // design fixes: methods skip the builtin table entirely.
        let m = fn_decl("write_file", vec![], vec![]);
        let imp = impl_with_method("Doc", m);
        let main = fn_decl("main", vec![], vec![method_call("d", "write_file")]);
        let diags = infer(vec![imp, main]);
        assert!(
            diags.is_empty(),
            "user method colliding with a builtin name must not be gated, got {diags:?}"
        );
    }

    #[test]
    fn inferred_builtin_passed_as_value_is_caught() {
        // fn main() { apply(file_write, ...) }  -- passing a gated builtin as a
        // fn value delegates its authority; unannotated main must be rejected.
        let call_apply = Stmt::Expr {
            expr: Expr::FnCall {
                callee: Box::new(Expr::Identifier {
                    name: "apply".into(),
                    span: span(),
                }),
                args: vec![Expr::Identifier {
                    name: "file_write".into(),
                    span: span(),
                }],
                span: span(),
            },
            span: span(),
        };
        let main = fn_decl("main", vec![], vec![call_apply]);
        let diags = infer(vec![main]);
        assert!(
            diags.iter().any(|d| d.code.as_deref() == Some("E0505")),
            "gated builtin passed as a value must require its cap, got {diags:?}"
        );
    }
}
