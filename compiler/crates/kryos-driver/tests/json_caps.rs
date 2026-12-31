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

#[test]
fn two_missing_caps_in_one_fn_share_one_merged_fix() {
    // v1.6 D3: applying any one diagnostic's fix declares everything that
    // declaration lacks, so the fixes never conflict.
    let src = "@capabilities(net:http)\nfn main() {\n    let s = file_read(\"x.txt\")\n    println(s + env_get(\"HOME\"))\n}\n";
    let (diags, src) = check_mode("merged", src, CapabilityMode::Strict);
    let errs = cap_errors(&diags);
    assert!(errs.len() >= 2, "{diags:?}");
    let want = vec!["fs:read".to_string(), "net:http".to_string(), "process".to_string()];
    for d in &errs {
        assert_eq!(d.caps(), want, "{d:?}");
        assert_eq!(d.fixes().len(), 1, "{d:?}");
        assert_eq!(d.fixes()[0], errs[0].fixes()[0], "one fix per declaration");
    }
    let fixed = apply(&src, &errs[0].fixes()[0]);
    let (ds, _) = check_mode("merged_done", &fixed, CapabilityMode::Strict);
    assert!(cap_errors(&ds).is_empty(), "{fixed}\n{ds:?}");
}

#[test]
fn a_second_capabilities_annotation_is_read_and_folded_by_the_fix() {
    // v1.6 D3: the checker unions every `@capabilities` on a declaration, so
    // `inferred_caps` and the fix read them all, and the fix leaves one.
    let src = "@capabilities(fs:read)\n@capabilities(net:http)\nfn main() {\n    let s = file_read(\"x.txt\")\n    println(s + env_get(\"HOME\"))\n}\n";
    let (diags, src) = check("double", src);
    let errs = cap_errors(&diags);
    assert_eq!(errs.len(), 1, "{diags:?}");
    let d = errs[0];
    assert_eq!(d.missing_caps(), vec!["process".to_string()]);
    assert_eq!(d.caps(), vec!["fs:read".to_string(), "net:http".to_string(), "process".to_string()]);
    let fixed = apply(&src, &d.fixes()[0]);
    assert_eq!(fixed.matches("@capabilities").count(), 1, "{fixed}");
    assert!(fixed.contains("@capabilities(fs:read, net:http, process)\nfn main()"), "{fixed}");
    let (ds, _) = check("double_done", &fixed);
    assert!(cap_errors(&ds).is_empty(), "{fixed}\n{ds:?}");
}

#[test]
fn annotations_with_another_between_get_no_edit() {
    // A rewrite across `@budget` would delete it: advice only, no span.
    let src = "@capabilities(fs:read)\n@budget(calls = 5)\n@capabilities(net:http)\nfn main() {\n    println(env_get(\"HOME\"))\n}\n";
    let (diags, _) = check("between", src);
    let errs = cap_errors(&diags);
    assert_eq!(errs.len(), 1, "{diags:?}");
    assert_eq!(errs[0].fixes().len(), 1, "{:?}", errs[0].fixes());
    assert!(errs[0].fixes()[0].span.is_none() && errs[0].fixes()[0].replacement.is_none(), "{:?}", errs[0].fixes());
    assert!(errs[0].fixes()[0].message.contains("@capabilities(fs:read, net:http, process)"), "{:?}", errs[0].fixes());
}
