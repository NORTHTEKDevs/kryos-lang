//! v1.6 P1: a written capability row on a function type (`fn() -> T @ {..}`)
//! is a checked upper bound on every value that flows into it
//! (docs/capability-effects-spec.md Section 3).

use kryos_driver::check_source;

/// Every error message, in order.
fn errors(src: &str) -> Vec<String> {
    let (diags, _) = check_source(src, "cap_rows.kry");
    diags.iter().filter(|d| d.is_error()).map(|d| d.message.clone()).collect()
}

/// The sealed-row violations only (the heuristic checker's E0507s say
/// something else).
fn row_errors(src: &str) -> Vec<String> {
    errors(src).into_iter().filter(|m| m.contains("its type allows")).collect()
}

fn assert_one_row_error(src: &str, cap: &str) {
    let errs = row_errors(src);
    assert!(
        errs.iter().any(|m| m.contains(&format!("`{cap}`"))),
        "expected a row error naming `{cap}`, got {errs:?} (all: {:?})",
        errors(src)
    );
}

#[test]
fn a_value_within_its_row_checks_clean() {
    let src = "@capabilities(fs:read)\nfn main() {\n    let f: fn() -> str @ {fs:read} = || file_read(\"x\")\n    println(f())\n}\n";
    assert_eq!(errors(src), Vec::<String>::new());
}

#[test]
fn an_empty_row_rejects_a_gated_lambda() {
    let src = "@capabilities(io)\nfn main() {\n    let f: fn() -> str @ {} = || file_read(\"x\")\n    println(f())\n}\n";
    assert_one_row_error(src, "fs:read");
}

#[test]
fn an_empty_row_accepts_a_pure_lambda() {
    let src = "fn main() {\n    let f: fn(i64) -> i64 @ {} = |x| x + 1\n    println(f(2))\n}\n";
    assert_eq!(errors(src), Vec::<String>::new());
}

#[test]
fn a_parameter_row_rejects_a_wider_argument() {
    let src = "fn run(f: fn() -> i64 @ {fs:read}) -> i64 {\n    return f()\n}\n\n@capabilities(io)\nfn main() {\n    println(run(|| file_write(\"x\", \"y\")))\n}\n";
    assert_one_row_error(src, "fs:write");
}

#[test]
fn a_coarse_row_covers_its_sub_capabilities() {
    let src = "@capabilities(io)\nfn main() {\n    let f: fn() -> str @ {io} = || file_read(\"x\")\n    println(f())\n}\n";
    assert_eq!(row_errors(src), Vec::<String>::new());
}

#[test]
fn a_fine_row_rejects_the_coarse_family() {
    let src = "@capabilities(io)\nfn main() {\n    let a: fn() -> str @ {io} = || file_read(\"x\")\n    let b: fn() -> str @ {fs:read} = a\n    println(b())\n}\n";
    assert_one_row_error(src, "io");
}

#[test]
fn a_sealed_array_slot_does_not_widen() {
    let src = "@capabilities(io)\nfn main() {\n    let mut fs_: [fn() -> str @ {fs:read}] = [|| file_read(\"a\")]\n    fs_ = push(fs_, || to_string(file_write(\"x\", \"y\")))\n    println(fs_[1]())\n}\n";
    assert_one_row_error(src, "fs:write");
}

#[test]
fn a_function_declared_later_is_judged_on_its_own_row() {
    let src = "@capabilities(io)\nfn main() {\n    let f: fn() -> str @ {} = later\n    println(f())\n}\n\nfn later() -> str {\n    return file_read(\"x\")\n}\n";
    assert_one_row_error(src, "fs:read");
}

#[test]
fn an_unknown_capability_in_a_row_is_an_error() {
    let src = "fn main() {\n    let f: fn() -> i64 @ {bogus} = || 1\n    println(f())\n}\n";
    let errs = errors(src);
    assert!(errs.iter().any(|m| m.contains("unknown capability `bogus`")), "{errs:?}");
}

/// Calling a value whose type carries a sealed row charges the caller that
/// row: inside `deny!(fs:write)`, a `@ {fs:read}` parameter may be called and
/// a `@ {fs:write}` one may not, with no caller in sight.
#[test]
fn a_sealed_row_is_charged_at_the_call_inside_deny() {
    let ok = "fn g(f: fn() -> str @ {fs:read}) {\n    deny!(fs:write) {\n        println(f())\n    }\n}\n\nfn main() {\n}\n";
    assert_eq!(errors(ok), Vec::<String>::new());
    let bad = "fn h(f: fn() -> str @ {fs:write}) {\n    deny!(fs:write) {\n        println(f())\n    }\n}\n\nfn main() {\n}\n";
    let errs = errors(bad);
    assert!(errs.iter().any(|m| m.contains("`fs:write` is denied in this block")), "{errs:?}");
}
