//! v1.6 P2 Task 4: the MIR -> SMT-LIB2 encoder, checked textually (no solver).

use std::path::PathBuf;

use kryos_driver::{compile_file, BuildConfig, BuildMode, CapabilityMode, OutputType};
use kryos_mir::ir::MirModule;
use kryos_verify::{obligations, FnObligations, ObligationKind};

fn verify_mir(tag: &str, src: &str) -> MirModule {
    let dir = std::env::temp_dir().join(format!("kryos_verify_encode_{tag}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path: PathBuf = dir.join("p.kry");
    std::fs::write(&path, src).expect("write");
    let config = BuildConfig {
        input: path.to_string_lossy().to_string(),
        output: None,
        mode: BuildMode::Debug,
        output_type: OutputType::Mir,
        target: None,
        capabilities: Vec::new(),
        verbose: false,
        skip_ownership: false,
        lto: false,
        debug_info: false,
        use_cache: false,
        split_async_awaits: true,
        strict_capabilities: false,
        capability_mode: CapabilityMode::Permissive,
    };
    kryos_mir::set_verify_contracts(true);
    let r = compile_file(&path, &config);
    kryos_mir::set_verify_contracts(false);
    assert!(r.success, "compile failed: {:?}", r.diagnostics);
    r.mir.expect("mir")
}

fn only(fns: &[FnObligations], name: &str) -> FnObligations {
    fns.iter().find(|f| f.function == name).unwrap_or_else(|| panic!("no obligations for {name}: {fns:?}")).clone()
}

fn run(tag: &str, src: &str, target: &str) -> FnObligations {
    let m = verify_mir(tag, src);
    only(&obligations(&m, &[target.to_string()]), target)
}

#[test]
fn straight_line_ensures_query() {
    let f = run(
        "straight",
        "@requires(a > 0)\n@ensures(result > a)\nfn inc(a: i64) -> i64 {\n    return a + 1\n}\nfn main() {\n    println(to_string(inc(1)))\n}\n",
        "inc",
    );
    assert_eq!(f.unknown, None);
    let ens: Vec<_> = f.items.iter().filter(|o| o.kind == ObligationKind::Ensures).collect();
    assert_eq!(ens.len(), 1, "{:?}", f.items);
    let q = &ens[0].query;
    assert!(q.contains("(declare-const p_a (_ BitVec 64))"), "{q}");
    assert!(q.contains("(bvsgt p_a"), "requires assumed: {q}");
    assert!(q.contains("(assert (not "), "{q}");
    assert!(q.contains("(check-sat)"), "{q}");
    assert!(q.contains("(get-value (p_a))"), "{q}");
    assert_eq!(ens[0].model_vars, vec![("a".to_string(), "p_a".to_string())]);
    assert_eq!(ens[0].contract_index, 0);
}

#[test]
fn overflow_is_assumed_not_to_happen() {
    let f = run(
        "overflow",
        "@ensures(result == a + b)\nfn add(a: i64, b: i64) -> i64 {\n    return a + b\n}\nfn main() {\n    println(to_string(add(1, 2)))\n}\n",
        "add",
    );
    assert_eq!(f.unknown, None);
    let q = &f.items[0].query;
    assert!(q.contains("(bvadd ((_ sign_extend 1) p_a) ((_ sign_extend 1) p_b))"), "{q}");
}

#[test]
fn call_to_contracted_fn_makes_requires_obligation() {
    let f = run(
        "call",
        "@requires(b != 0)\n@ensures(result * b <= a)\nfn dv(a: i64, b: i64) -> i64 {\n    return a / b\n}\nfn use_it(x: i64) -> i64 {\n    return dv(x, 2)\n}\nfn main() {\n    println(to_string(use_it(9)))\n}\n",
        "use_it",
    );
    assert_eq!(f.unknown, None);
    let req: Vec<_> = f.items.iter().filter(|o| o.kind == ObligationKind::RequiresAtCall).collect();
    assert_eq!(req.len(), 1, "{:?}", f.items);
    assert_eq!(req[0].callee.as_deref(), Some("dv"));
    assert!(req[0].query.contains("(assert (not "), "{}", req[0].query);
}

#[test]
fn loop_makes_entry_and_preserved_obligations() {
    let f = run(
        "loop",
        "@requires(n >= 0)\n@ensures(result == n)\nfn count(n: i64) -> i64 {\n    let mut i = 0\n    @invariant(i >= 0 && i <= n)\n    while i < n {\n        i = i + 1\n    }\n    return i\n}\nfn main() {\n    println(to_string(count(3)))\n}\n",
        "count",
    );
    assert_eq!(f.unknown, None);
    let kinds: Vec<_> = f.items.iter().map(|o| o.kind).collect();
    assert!(kinds.contains(&ObligationKind::InvariantEntry), "{kinds:?}");
    assert!(kinds.contains(&ObligationKind::InvariantPreserved), "{kinds:?}");
    assert!(kinds.contains(&ObligationKind::Ensures), "{kinds:?}");
}

#[test]
fn unsupported_type_is_unknown() {
    let f = run(
        "unsupported",
        "@ensures(result >= 0)\nfn n(a: i64) -> i64 {\n    let s: str = to_string(a)\n    return len(s)\n}\nfn main() {\n    println(to_string(n(5)))\n}\n",
        "n",
    );
    let why = f.unknown.expect("unknown");
    assert!(why.contains("str"), "{why}");
}

#[test]
fn caller_without_contracts_still_checks_requires() {
    // `main` handles strings, which the model does not cover; the call's
    // @requires is still an obligation, and it does not depend on them.
    let f = run(
        "caller",
        "@requires(b != 0)\nfn dv(a: i64, b: i64) -> i64 {\n    return a / b\n}\nfn main() {\n    let s: str = \"x\"\n    println(s)\n    println(to_string(dv(9, 3)))\n}\n",
        "main",
    );
    assert_eq!(f.unknown, None);
    assert_eq!(f.items.len(), 1, "{:?}", f.items);
    assert_eq!(f.items[0].kind, ObligationKind::RequiresAtCall);
    assert!(!f.items[0].approximate);
}

#[test]
fn requires_fed_by_an_opaque_value_is_approximate() {
    let f = run(
        "opaque",
        "@requires(b != 0)\nfn dv(a: i64, b: i64) -> i64 {\n    return a / b\n}\nfn main() {\n    let s: str = \"abc\"\n    println(to_string(dv(9, len(s))))\n}\n",
        "main",
    );
    assert_eq!(f.unknown, None);
    assert_eq!(f.items.len(), 1, "{:?}", f.items);
    assert!(f.items[0].approximate, "len(s) is opaque");
}
