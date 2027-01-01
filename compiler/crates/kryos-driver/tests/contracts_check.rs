//! v1.6 P2: contracts are checked as pure boolean ghosts in every mode.

use kryos_driver::CapabilityMode;
use std::sync::atomic::{AtomicUsize, Ordering};

fn check(src: &str, mode: CapabilityMode) -> Vec<(String, String)> {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("kryos_contracts_check_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join(format!("c{}.kry", SEQ.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&path, src).expect("write program");
    let (diags, _) = kryos_driver::check_file_with_options_full(&path, false, mode);
    diags
        .iter()
        .filter(|d| d.is_error())
        .map(|d| (d.code.clone().unwrap_or_default(), d.message.clone()))
        .collect()
}

fn errors(src: &str) -> Vec<(String, String)> {
    check(src, CapabilityMode::Inferred)
}

fn has_code(errs: &[(String, String)], code: &str) -> bool {
    errs.iter().any(|(c, _)| c == code)
}

const MAIN: &str = "\nfn main() {\n    println(to_string(f(1)))\n}\n";

#[test]
fn non_bool_contract_is_e0100() {
    let errs = errors(&format!("@requires(a + 1)\nfn f(a: i64) -> i64 {{\n    return a\n}}\n{MAIN}"));
    assert!(has_code(&errs, "E0100"), "{errs:?}");
    assert!(errs.iter().all(|(_, m)| !m.contains("__kryos_")), "ghost name leaked: {errs:?}");
    assert!(errs.iter().any(|(_, m)| m.contains("contract of `f`")), "{errs:?}");
}

#[test]
fn ensures_result_typed_as_return() {
    let ok = errors(&format!("@ensures(result + 1 > 0)\nfn f(a: i64) -> i64 {{\n    return a\n}}\n{MAIN}"));
    assert_eq!(ok, Vec::new());
    let bad = errors(
        "@ensures(result + 1 > 0)\nfn f(a: i64) -> str {\n    return \"x\"\n}\n\nfn main() {\n    println(f(1))\n}\n",
    );
    assert!(has_code(&bad, "E0100"), "{bad:?}");
}

#[test]
fn result_in_requires_is_e0102() {
    let errs = errors(&format!("@requires(result > 0)\nfn f(a: i64) -> i64 {{\n    return a\n}}\n{MAIN}"));
    assert!(has_code(&errs, "E0102"), "{errs:?}");
}

#[test]
fn contract_body_local_is_e0102() {
    let errs = errors(&format!(
        "@ensures(x > 0)\nfn f(a: i64) -> i64 {{\n    let x = a\n    return x\n}}\n{MAIN}"
    ));
    assert!(has_code(&errs, "E0102"), "{errs:?}");
}

#[test]
fn contract_using_capability_rejected_every_mode() {
    let src = format!(
        "@requires(file_exists(\"x\") == 1)\n@capabilities(fs:read)\nfn f(a: i64) -> i64 {{\n    return a\n}}\n\n@capabilities(fs:read)\nfn main() {{\n    println(to_string(f(1)))\n}}\n"
    );
    for mode in [CapabilityMode::Permissive, CapabilityMode::Inferred, CapabilityMode::Strict] {
        let errs = check(&src, mode);
        assert!(!errs.is_empty(), "{mode:?}: a contract must not use a capability");
        assert!(errs.iter().all(|(_, m)| !m.contains("__kryos_")), "{mode:?}: {errs:?}");
    }
}

#[test]
fn invariant_using_capability_rejected_every_mode() {
    let src = "@capabilities(fs:read)\nfn main() {\n    let mut i = 0\n    @invariant(file_exists(\"x\") == 1)\n    while i < 3 {\n        i = i + 1\n    }\n}\n";
    for mode in [CapabilityMode::Permissive, CapabilityMode::Inferred, CapabilityMode::Strict] {
        let errs = check(src, mode);
        assert!(!errs.is_empty(), "{mode:?}: an invariant must not use a capability");
    }
    // An unannotated helper in permissive mode is otherwise not checked at all.
    let helper = "fn spin() {\n    let mut i = 0\n    @invariant(file_exists(\"x\") == 1)\n    while i < 3 {\n        i = i + 1\n    }\n}\n\nfn main() {\n    spin()\n}\n";
    let errs = check(helper, CapabilityMode::Permissive);
    assert!(!errs.is_empty(), "permissive, unannotated: an invariant must not use a capability");
}

#[test]
fn invariant_must_be_bool() {
    let errs = errors("fn main() {\n    let mut i = 0\n    @invariant(i)\n    while i < 3 {\n        i = i + 1\n    }\n}\n");
    assert!(has_code(&errs, "E0100"), "{errs:?}");
}

#[test]
fn contracts_pass_strict_mode() {
    let src = "@requires(n >= 0)\n@ensures(result >= 0)\n@capabilities()\nfn sum(n: i64) -> i64 {\n    let mut i = 0\n    let mut s = 0\n    @invariant(i >= 0 && s >= 0)\n    while i < n {\n        i = i + 1\n        s = s + i\n    }\n    return s\n}\n\n@capabilities()\nfn main() {\n    println(to_string(sum(3)))\n}\n";
    for mode in [CapabilityMode::Permissive, CapabilityMode::Inferred, CapabilityMode::Strict] {
        assert_eq!(check(src, mode), Vec::new(), "{mode:?}");
    }
}
