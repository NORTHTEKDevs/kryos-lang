//! 1.4.1: actor-qualified handler names for the capability checker.
//!
//! The capability checker is syntactic and keys functions, methods and actor
//! handlers by bare name, so two actors with a handler of the same name shared
//! one entry: a function value forwarded through `A1.go` into `B1.go` was
//! charged `all`. The type checker knows each method call's receiver type.
//! This pass gives the capability checker a copy of the module in which every
//! handler whose name is declared more than once is renamed per actor
//! (`__kact_B1__go`), together with every call the type checker resolved to
//! that actor. The real module (and so MIR) is never touched.
//!
//! The rename is all-or-nothing per name: the checker charges a call to an
//! unknown name nothing, so one call left with the old name while the handler
//! is renamed would be under-charged. A name is renamed only when every method
//! call naming it was resolved, at each of its checks, to one concrete struct
//! or actor (an actor that declares the handler), and no static call on an
//! actor uses it. Otherwise nothing is renamed for it and the merged,
//! over-charging entry stays.

use std::collections::{HashMap, HashSet};

use kryos_ast::{Decl, Expr, Module, Span};
use kryos_capabilities::CapabilityMode;
use kryos_errors::Diagnostic;

use crate::builtin_methods::walk_module;

/// Receiver of each method call: `(declaration index, span, method, argument
/// count)` -> the struct / actor name the receiver resolved to, `None` when it
/// did not resolve to one (or resolved differently at two checks of the call).
pub type MethodReceivers = HashMap<(usize, Span, String, usize), Option<String>>;

/// Prefix of a qualified handler name (`demangle_actor_handlers` maps it back).
pub const QUALIFIED_PREFIX: &str = "__kact_";

fn qualified_handler_name(actor: &str, handler: &str) -> String {
    format!("{QUALIFIED_PREFIX}{actor}__{handler}")
}

/// `text` with every qualified handler name written back as `Actor.handler`.
pub fn demangle_actor_handlers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(QUALIFIED_PREFIX) {
        out.push_str(&rest[..i]);
        let tail = &rest[i + QUALIFIED_PREFIX.len()..];
        let end = tail.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(tail.len());
        let ident = &tail[..end];
        match ident.find("__") {
            Some(j) => {
                out.push_str(&ident[..j]);
                out.push('.');
                out.push_str(&ident[j + 2..]);
            }
            None => {
                out.push_str(QUALIFIED_PREFIX);
                out.push_str(ident);
            }
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn demangle_diagnostic(mut d: Diagnostic) -> Diagnostic {
    d.message = demangle_actor_handlers(&d.message);
    for l in d.labels.iter_mut() {
        l.message = demangle_actor_handlers(&l.message);
    }
    for n in d.notes.iter_mut() {
        *n = demangle_actor_handlers(n);
    }
    d
}

/// The capability check of `module` in `mode`, run on the actor-qualified
/// copy when one applies (see the module docs), with diagnostics naming
/// handlers as `Actor.handler`.
pub fn check_capabilities_qualified(
    module: &Module,
    receivers: &MethodReceivers,
    mode: CapabilityMode,
) -> Vec<Diagnostic> {
    match qualify_actor_handlers(module, receivers) {
        Some(q) => kryos_capabilities::check_capabilities_mode(&q, mode)
            .into_iter()
            .map(demangle_diagnostic)
            .collect(),
        None => kryos_capabilities::check_capabilities_mode(module, mode),
    }
}

/// [`kryos_capabilities::check_dependency_ceilings`] on the same
/// actor-qualified copy [`check_capabilities_qualified`] checks.
pub fn check_dependency_ceilings_qualified(
    module: &Module,
    receivers: &MethodReceivers,
    ceilings: &[kryos_capabilities::DepCeiling],
) -> Vec<Diagnostic> {
    match qualify_actor_handlers(module, receivers) {
        Some(q) => kryos_capabilities::check_dependency_ceilings(&q, ceilings)
            .into_iter()
            .map(demangle_diagnostic)
            .collect(),
        None => kryos_capabilities::check_dependency_ceilings(module, ceilings),
    }
}

/// Usable as a qualified-name component: no `__` (the demangler splits on the
/// first one), no leading or trailing `_`, and not already qualified. The `_`
/// edges matter: actor `A` with handler `_go` and actor `A_` with handler `go`
/// both read `A___go`, which merged the two handlers (verifier round 17).
/// With neither edge an underscore, `{actor}__{handler}` splits one way only.
fn plain(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("__")
        && !name.starts_with('_')
        && !name.ends_with('_')
        && !name.starts_with(QUALIFIED_PREFIX)
}

/// The actor-qualified copy of `module`, or `None` when no handler name
/// qualifies.
pub fn qualify_actor_handlers(module: &Module, receivers: &MethodReceivers) -> Option<Module> {
    let mut owners: HashMap<String, HashSet<String>> = HashMap::new();
    let mut decl_count: HashMap<String, usize> = HashMap::new();
    let mut actor_names: HashSet<String> = HashSet::new();
    for d in &module.declarations {
        match d {
            Decl::Actor { name, handlers, .. } => {
                actor_names.insert(name.clone());
                for h in handlers {
                    owners.entry(h.name.clone()).or_default().insert(name.clone());
                    *decl_count.entry(h.name.clone()).or_default() += 1;
                }
            }
            Decl::Function { name, .. } => *decl_count.entry(name.clone()).or_default() += 1,
            Decl::Impl { methods, .. } | Decl::Trait { methods, .. } => {
                for m in methods {
                    if let Decl::Function { name, .. } = m {
                        *decl_count.entry(name.clone()).or_default() += 1;
                    }
                }
            }
            _ => {}
        }
    }
    let mut candidates: HashSet<String> = owners
        .iter()
        .filter(|(h, actors)| {
            decl_count.get(*h).copied().unwrap_or(0) > 1 && plain(h) && actors.iter().all(|a| plain(a))
        })
        .map(|(h, _)| h.clone())
        .collect();
    if candidates.is_empty() {
        return None;
    }

    let mut q = module.clone();
    let index: HashMap<usize, usize> = q
        .declarations
        .iter()
        .enumerate()
        .map(|(i, d)| (d as *const Decl as usize, i))
        .collect();
    let resolved = |addr: usize, span: Span, method: &str, nargs: usize| -> Option<String> {
        let i = *index.get(&addr)?;
        receivers.get(&(i, span, method.to_string(), nargs)).cloned().flatten()
    };

    // Pass 1: drop every candidate some call keeps from being renamed safely.
    let mut unsafe_names: HashSet<String> = HashSet::new();
    walk_module(&mut q, &mut |addr, e| match e {
        Expr::MethodCall { method, args, span, .. } if candidates.contains(method.as_str()) => {
            match resolved(addr, *span, method, args.len()) {
                Some(t) if actor_names.contains(&t) => {
                    if !owners.get(method.as_str()).is_some_and(|a| a.contains(&t)) {
                        unsafe_names.insert(method.clone());
                    }
                }
                Some(_) => {}
                None => {
                    unsafe_names.insert(method.clone());
                }
            }
        }
        Expr::StaticMethodCall { type_name, method, .. }
            if candidates.contains(method.as_str()) && actor_names.contains(type_name.as_str()) =>
        {
            unsafe_names.insert(method.clone());
        }
        _ => {}
    });
    candidates.retain(|n| !unsafe_names.contains(n));
    if candidates.is_empty() {
        return None;
    }

    // Pass 2: rename the handlers and the calls resolved to their actors.
    walk_module(&mut q, &mut |addr, e| {
        if let Expr::MethodCall { method, args, span, .. } = e {
            if candidates.contains(method.as_str()) {
                if let Some(t) = resolved(addr, *span, method, args.len()) {
                    if actor_names.contains(&t) {
                        let qualified = qualified_handler_name(&t, method);
                        *method = qualified;
                    }
                }
            }
        }
    });
    for d in q.declarations.iter_mut() {
        if let Decl::Actor { name, handlers, .. } = d {
            for h in handlers.iter_mut() {
                if candidates.contains(&h.name) {
                    h.name = qualified_handler_name(name, &h.name);
                }
            }
        }
    }
    Some(q)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demangle_names_the_actor_handler() {
        let q = qualified_handler_name("B1", "go");
        assert_eq!(demangle_actor_handlers(&format!("call to `{q}` requires")), "call to `B1.go` requires");
        assert_eq!(demangle_actor_handlers("call to `go`"), "call to `go`");
    }

    #[test]
    fn names_with_double_underscore_are_never_qualified() {
        assert!(plain("go"));
        assert!(!plain("a__b"));
        assert!(!plain("__kact_A__go"));
    }

    #[test]
    fn underscore_edges_are_never_qualified() {
        assert_eq!(qualified_handler_name("A", "_go"), qualified_handler_name("A_", "go"));
        assert!(!plain("_go"));
        assert!(!plain("A_"));
        assert!(!plain(""));
        assert!(plain("a_b"));
    }
}
