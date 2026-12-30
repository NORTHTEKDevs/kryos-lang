//! v1.5 P5: gated call sites ("sinks") per declaration, for semantic manifest diffs.

use kryos_capabilities::{file_capability_report, CapabilityMode, FnReport};
use kryos_lexer::Lexer;

fn report(src: &str) -> Vec<FnReport> {
    let module = kryos_parser::parse(Lexer::new(src, 0).tokenize()).expect("parses");
    file_capability_report(&module, CapabilityMode::Inferred, 0, &|_| false)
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

#[test]
fn trusted_function_with_authority_is_a_sink() {
    // file 0 is the user file; the helper is declared in file 7, which the
    // predicate marks trusted (stands in for the stdlib).
    let user = "fn k() -> str {\n    return fetch_it(\"u\")\n}\n";
    let lib = "fn fetch_it(u: str) -> str {\n    return env_get(u)\n}\n";
    let mut module = kryos_parser::parse(Lexer::new(user, 0).tokenize()).unwrap();
    let lib_mod = kryos_parser::parse(Lexer::new(lib, 7).tokenize()).unwrap();
    module.declarations.extend(lib_mod.declarations);
    let r = file_capability_report(&module, CapabilityMode::Inferred, 0, &|id| id == 7);
    assert_eq!(sinks_of(&r, "k"), vec![sink("fetch_it", &["process"], Some("u"))]);
    let untrusted = file_capability_report(&module, CapabilityMode::Inferred, 0, &|_| false);
    assert_eq!(sinks_of(&untrusted, "k"), vec![], "a call into non-stdlib code is not a sink");
}
