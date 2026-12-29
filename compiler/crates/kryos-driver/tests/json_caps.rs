//! v1.5 P3: capability diagnostics carry the capability sets and a mechanical
//! fix that `--message-format=json` reports (`inferred_caps`, `missing_caps`,
//! `suggested_fixes`).

use kryos_driver::CapabilityMode;
use kryos_errors::{Diagnostic, Fix};

fn check(name: &str, src: &str) -> (Vec<Diagnostic>, String) {
    check_mode(name, src, CapabilityMode::Inferred)
}

fn check_mode(name: &str, src: &str, mode: CapabilityMode) -> (Vec<Diagnostic>, String) {
    let dir = std::env::temp_dir().join(format!("kryos_json_caps_{}_{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.kry"));
    std::fs::write(&path, src).unwrap();
    let (diags, _) = kryos_driver::check_file_with_options_full(&path, false, mode);
    let _ = std::fs::remove_dir_all(&dir);
    (diags, src.to_string())
}

#[test]
fn strict_mode_fixes_each_function_including_an_indented_method() {
    let src = "struct S { n: i64 }\n\nimpl S {\n    fn go(self) -> str {\n        return file_read(\"x.txt\")\n    }\n}\n\nfn main() {\n    let s = S { n: 1 }\n    println(s.go())\n}\n";
    let mut cur = src.to_string();
    for _ in 0..6 {
        let (ds, _) = check_mode("strict_iter", &cur, CapabilityMode::Strict);
        let Some(d) = cap_errors(&ds).into_iter().next().cloned() else { break };
        assert_eq!(d.fixes().len(), 1, "{d:?}");
        cur = apply(&cur, &d.fixes()[0]);
    }
    assert!(cur.contains("    @capabilities(fs:read) fn go(self)"), "{cur}");
    assert!(cur.contains("@capabilities(fs:read) fn main()"), "{cur}");
    let (ds, _) = check_mode("strict_done", &cur, CapabilityMode::Strict);
    assert!(cap_errors(&ds).is_empty(), "{cur}\n{ds:?}");
}

fn apply(src: &str, fix: &Fix) -> String {
    let span = fix.span.expect("fix has a span");
    let rep = fix.replacement.as_deref().expect("fix has a replacement");
    format!("{}{}{}", &src[..span.start as usize], rep, &src[span.end as usize..])
}

fn cap_errors(diags: &[Diagnostic]) -> Vec<&Diagnostic> {
    diags
        .iter()
        .filter(|d| d.is_error() && d.code.as_deref().is_some_and(|c| c.starts_with("E05")))
        .collect()
}

#[test]
fn boundary_call_needs_fs_read() {
    let src = "fn helper() -> str {\n    return file_read(\"x.txt\")\n}\n\nfn main() {\n    println(helper())\n}\n";
    let (diags, src) = check("boundary", src);
    let errs = cap_errors(&diags);
    assert_eq!(errs.len(), 1, "{diags:?}");
    let d = errs[0];
    assert_eq!(d.missing_caps(), vec!["fs:read".to_string()]);
    assert_eq!(d.caps(), vec!["fs:read".to_string()]);
    assert_eq!(d.fixes().len(), 1, "{:?}", d.fixes());
    let fixed = apply(&src, &d.fixes()[0]);
    assert!(fixed.contains("@capabilities(fs:read) fn main()"), "{fixed}");
    let (diags2, _) = check("boundary_fixed", &fixed);
    assert!(cap_errors(&diags2).is_empty(), "{diags2:?}");
}

#[test]
fn annotated_main_fix_replaces_annotation() {
    let src = "@capabilities(net:http)\nfn main() {\n    let s = file_read(\"x.txt\")\n    println(s)\n}\n";
    let (diags, src) = check("annotated", src);
    let errs = cap_errors(&diags);
    assert_eq!(errs.len(), 1, "{diags:?}");
    let d = errs[0];
    assert_eq!(d.missing_caps(), vec!["fs:read".to_string()]);
    assert_eq!(d.caps(), vec!["fs:read".to_string(), "net:http".to_string()]);
    assert_eq!(d.fixes().len(), 1, "{:?}", d.fixes());
    let fixed = apply(&src, &d.fixes()[0]);
    assert!(fixed.starts_with("@capabilities(fs:read, net:http)\nfn main()"), "{fixed}");
    let (diags2, _) = check("annotated_fixed", &fixed);
    assert!(cap_errors(&diags2).is_empty(), "{diags2:?}");
}

#[test]
fn method_call_inside_impl_targets_the_method() {
    let src = "struct S { n: i64 }\n\nimpl S {\n    pub fn go(self) -> str {\n        return file_read(\"x.txt\")\n    }\n}\n\nfn main() {\n    let s = S { n: 1 }\n    println(s.go())\n}\n";
    let (diags, src) = check("method", src);
    let errs = cap_errors(&diags);
    assert!(!errs.is_empty(), "{diags:?}");
    // Apply every fix, one diagnostic at a time, re-checking in between.
    let mut cur = src.clone();
    for _ in 0..4 {
        let (ds, _) = check("method_iter", &cur);
        let Some(d) = cap_errors(&ds).into_iter().next().cloned() else { break };
        assert!(!d.missing_caps().is_empty(), "{d:?}");
        assert_eq!(d.fixes().len(), 1, "{d:?}");
        cur = apply(&cur, &d.fixes()[0]);
    }
    // Inferred mode: an impl method is interior, the boundary is `main`.
    assert!(cur.contains("@capabilities(fs:read) fn main()"), "{cur}");
    let (ds, _) = check("method_done", &cur);
    assert!(cap_errors(&ds).is_empty(), "{cur}\n{ds:?}");
}

#[test]
fn non_cap_diagnostic_has_no_caps() {
    let src = "fn main() {\n    let n: i64 = \"oops\"\n    println(to_string(n))\n}\n";
    let (diags, _) = check("noncap", src);
    let d = diags.iter().find(|d| d.code.as_deref() == Some("E0100")).expect("E0100");
    assert!(d.caps().is_empty() && d.missing_caps().is_empty() && d.fixes().is_empty());
}
