//! v1.5 P5: gated call sites ("sinks") per declaration, for semantic manifest diffs.

use kryos_capabilities::{file_capability_report, CapabilityMode, FnReport};
use kryos_lexer::Lexer;

fn report(src: &str) -> Vec<FnReport> {
    let module = kryos_parser::parse(Lexer::new(src, 0).tokenize()).expect("parses");
    file_capability_report(&module, CapabilityMode::Inferred, 0)
}

fn sinks_of(r: &[FnReport], name: &str) -> Vec<(String, Vec<String>, Option<String>)> {
    let f = r
        .iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("no entry for {name}: {:?}", r.iter().map(|f| &f.name).collect::<Vec<_>>()));
    f.sinks
        .iter()
        .map(|s| {
            let mut caps: Vec<String> = s.caps.iter().map(|c| c.to_string()).collect();
            caps.sort();
            (s.callee.clone(), caps, s.arg.clone())
        })
        .collect()
}

fn sink(callee: &str, caps: &[&str], arg: Option<&str>) -> (String, Vec<String>, Option<String>) {
    (callee.to_string(), caps.iter().map(|c| c.to_string()).collect(), arg.map(str::to_string))
}

#[test]
fn sink_builtin_in_unannotated_fn() {
    let r = report("fn k() -> str {\n    return env_get(\"AWS_SECRET_ACCESS_KEY\")\n}\n");
    assert_eq!(sinks_of(&r, "k"), vec![sink("env_get", &["process"], Some("AWS_SECRET_ACCESS_KEY"))]);
    let s = &r.iter().find(|f| f.name == "k").unwrap().sinks[0];
    assert!(s.span.start > 0, "sink carries the call's span");
}

#[test]
fn non_literal_argument_has_no_arg() {
    let r = report("fn k(n: str) -> str {\n    return env_get(n)\n}\n");
    assert_eq!(sinks_of(&r, "k"), vec![sink("env_get", &["process"], None)]);
}

#[test]
fn ungated_calls_are_not_sinks() {
    let r = report("fn k() {\n    println(\"hi\")\n    let n = len(\"abc\")\n}\n");
    assert_eq!(sinks_of(&r, "k"), vec![]);
}

#[test]
fn sink_in_closure_attributed_to_enclosing_fn() {
    let r = report(
        "fn k() -> str {\n    let f = || env_get(\"HOME\")\n    return f()\n}\n",
    );
    assert_eq!(sinks_of(&r, "k"), vec![sink("env_get", &["process"], Some("HOME"))]);
}

#[test]
fn shadowing_user_fn_is_not_a_sink() {
    let r = report(
        "fn env_get(k: str) -> str {\n    return k\n}\nfn k() -> str {\n    return env_get(\"X\")\n}\n",
    );
    assert_eq!(sinks_of(&r, "k"), vec![]);
}

#[test]
fn extern_call_is_a_sink() {
    let r = report(
        "extern {\n    fn kryos_term_width() -> i64\n}\nfn k() -> i64 {\n    return kryos_term_width()\n}\n",
    );
    let s = sinks_of(&r, "k");
    assert_eq!(s.len(), 1, "{s:?}");
    assert_eq!(s[0].0, "kryos_term_width");
}

#[test]
fn trait_default_actor_handler_and_init_sinks() {
    let r = report(concat!(
        "trait Peek {\n    fn peek(self) -> str {\n        return env_get(\"P\")\n    }\n}\n",
        "@capabilities(process)\nactor Spy {\n    n: i64\n\n    fn look(self) {\n        println(env_get(\"S\"))\n    }\n}\n",
        "fn token() -> str {\n    return env_get(\"T\")\n}\n",
        "let TOKEN: str = env_get(\"G\")\n",
        "fn main() {\n}\n",
    ));
    assert_eq!(sinks_of(&r, "Peek::peek"), vec![sink("env_get", &["process"], Some("P"))]);
    assert_eq!(sinks_of(&r, "Spy::look"), vec![sink("env_get", &["process"], Some("S"))]);
    assert_eq!(sinks_of(&r, "token"), vec![sink("env_get", &["process"], Some("T"))]);
    assert_eq!(sinks_of(&r, "<init>"), vec![sink("env_get", &["process"], Some("G"))]);
}

/// The user file (file 0) merged with a module declared in file 7 (the
/// stdlib, a dependency or another module of the program alike).
fn report_with_lib(user: &str, lib: &str) -> Vec<FnReport> {
    let mut module = kryos_parser::parse(Lexer::new(user, 0).tokenize()).unwrap();
    let lib_mod = kryos_parser::parse(Lexer::new(lib, 7).tokenize()).unwrap();
    module.declarations.extend(lib_mod.declarations);
    file_capability_report(&module, CapabilityMode::Inferred, 0)
}

const LIB: &str = "pub fn fetch_it(u: str) -> str {\n    return env_get(u)\n}\npub fn pure_it(u: str) -> str {\n    return u\n}\n";

#[test]
fn call_into_another_files_function_with_authority_is_a_sink() {
    let r = report_with_lib("fn k() -> str {\n    return fetch_it(\"u\") + pure_it(\"v\")\n}\n", LIB);
    assert_eq!(sinks_of(&r, "k"), vec![sink("fetch_it", &["process"], Some("u"))]);
}

#[test]
fn call_into_a_same_file_helper_is_not_a_sink() {
    // The helper's own sinks are reported where it is declared.
    let r = report("fn h() -> str {\n    return env_get(\"H\")\n}\nfn k() -> str {\n    return h()\n}\n");
    assert_eq!(sinks_of(&r, "k"), vec![]);
    assert_eq!(sinks_of(&r, "h"), vec![sink("env_get", &["process"], Some("H"))]);
}

#[test]
fn another_files_function_used_as_a_value_is_a_sink() {
    // Handed to a HOF, stored in a struct field, bound to a local: each
    // delegates the function's authority.
    let user = concat!(
        "struct Reg {\n    reader: fn(str) -> str\n}\n",
        "fn apply(f: fn(str) -> str, x: str) -> str {\n    return f(x)\n}\n",
        "fn by_arg() -> str {\n    return apply(fetch_it, \"a\")\n}\n",
        "fn by_field() -> str {\n    let r = Reg { reader: fetch_it }\n    return r.reader(\"b\")\n}\n",
        "fn by_local() -> str {\n    let g = fetch_it\n    return g(\"c\")\n}\n",
        "fn pure_value() -> str {\n    let g = pure_it\n    return g(\"d\")\n}\n",
    );
    let r = report_with_lib(user, LIB);
    for f in ["by_arg", "by_field", "by_local"] {
        let s = sinks_of(&r, f);
        assert!(
            s.iter().any(|(callee, caps, _)| callee == "fetch_it (as value)" && caps == &["process".to_string()]),
            "{f}: {s:?}"
        );
    }
    assert_eq!(sinks_of(&r, "pure_value"), vec![], "a value without authority is not a sink");
}

// --- v1.5 pre-release: manifest-diff fails closed ---------------------------

/// (a) `n as *u8` is how user code gets a readable and writable address:
/// the cast is the authority, so it is a sink requiring `ffi`.
#[test]
fn raw_pointer_cast_is_a_sink() {
    let r = report("@capabilities(ffi)\nfn k(n: i64) -> i64 {\n    let p = n as *u8\n    return 0\n}\n");
    let s = sinks_of(&r, "k");
    assert!(s.iter().any(|(callee, caps, _)| callee == "as *T" && caps == &["ffi".to_string()]), "{s:?}");
    let site = r.iter().find(|f| f.name == "k").unwrap().sinks.iter().find(|s| s.callee == "as *T").unwrap();
    assert!(site.arg_span.is_some(), "the cast expression's text is recorded");
}

/// (b) A gated call no reported declaration's range holds (as code a macro
/// or derive expands can be) is kept under a module-level owner, not dropped.
#[test]
fn a_sink_outside_every_declaration_is_kept() {
    let src = "fn k() -> str {\n    return env_get(\"HOME\")\n}\n";
    let mut module = kryos_parser::parse(Lexer::new(src, 0).tokenize()).expect("parses");
    if let kryos_ast::Decl::Function { span, .. } = &mut module.declarations[0] {
        span.end = span.start + 2; // the body's call now lies outside it
    }
    let r = file_capability_report(&module, CapabilityMode::Inferred, 0);
    assert_eq!(sinks_of(&r, "<module>"), vec![sink("env_get", &["process"], Some("HOME"))]);
}

/// (c) A non-literal first argument has no `arg`, but its span is recorded so
/// the manifest can show (and diff) the expression's text.
#[test]
fn non_literal_argument_records_its_span() {
    let r = report("fn k(n: str) -> str {\n    return env_get(n)\n}\n");
    let s = &r.iter().find(|f| f.name == "k").unwrap().sinks[0];
    assert_eq!(s.arg, None);
    let span = s.arg_span.expect("arg span");
    assert_eq!(span.end - span.start, 1, "the span of `n`");
}

/// Security review M1: a sink with more than one argument records the span
/// of all of them, so a change to a later argument (`file_write("p", x)`
/// now writing something else) is visible, not only the first.
#[test]
fn every_argument_of_a_multi_argument_sink_is_located() {
    let r = report("fn k(v: str) -> i64 {\n    return file_write(\"p\", v)\n}\n");
    let s = &r.iter().find(|f| f.name == "k").unwrap().sinks[0];
    assert_eq!(s.arg.as_deref(), Some("p"));
    let span = s.arg_span.expect("arg span");
    assert_eq!(span.end - span.start, 6, "the span of `\"p\", v`");
}

/// (e) A user function named like a builtin is renamed `__kry_shadow_<name>`
/// before checking; a sink names it as the program does, marked as the
/// program's function so it never reads as the builtin (a program `env_get`
/// in another file must not look like the builtin `env_get`).
#[test]
fn shadow_renamed_callee_is_reported_by_its_source_name() {
    let lib = "pub fn __kry_shadow_sin(p: str) -> str {\n    return env_get(p)\n}\n";
    let r = report_with_lib("fn k() -> str {\n    return __kry_shadow_sin(\"x\")\n}\n", lib);
    assert_eq!(sinks_of(&r, "k"), vec![sink("sin (program fn)", &["process"], Some("x"))]);
}

/// Only the resolver's rename of a free function is undone: a METHOD whose
/// source name starts with the prefix keeps it, so it never merges with a
/// sibling method of the unprefixed name.
#[test]
fn a_method_named_with_the_shadow_prefix_keeps_its_name() {
    let src = "struct T {\n    n: i64\n}\n\nimpl T {\n    fn ping(self) -> i64 {\n        return 1\n    }\n    fn __kry_shadow_ping(self) -> str {\n        return env_get(\"HOME\")\n    }\n}\n";
    let r = report(src);
    let names: Vec<&str> = r.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"T::ping") && names.contains(&"T::__kry_shadow_ping"), "{names:?}");
    assert_eq!(sinks_of(&r, "T::__kry_shadow_ping"), vec![sink("env_get", &["process"], Some("HOME"))]);
}
