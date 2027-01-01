//! v1.6 P2 Task 6: `kryos check --verify`. Tests that need a solver print
//! `SKIP: z3 not found` and pass when none is installed (CI installs one).

use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_verify_cli_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn program(tag: &str, src: &str) -> PathBuf {
    let p = temp_dir(tag).join("p.kry");
    std::fs::write(&p, src).expect("write");
    p
}

fn z3() -> Option<PathBuf> {
    let z = kryos_verify_z3();
    if z.is_none() {
        println!("SKIP: z3 not found");
    }
    z
}

fn kryos_verify_z3() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("KRYOS_Z3").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let exe = if cfg!(windows) { "z3.exe" } else { "z3" };
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(exe)).find(|p| p.is_file())
}

/// Runs kryos with `KRYOS_Z3` set to `z3` and a private cache directory.
fn kryos(args: &[&str], z3: &Path, cache: &Path) -> (String, String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_kryos"))
        .args(args)
        .env("KRYOS_Z3", z3)
        .env("KRYOS_CACHE_DIR", cache)
        .output()
        .expect("spawn kryos");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

const GOOD: &str = "@requires(a > 0)\n@ensures(result > a)\nfn inc(a: i64) -> i64 {\n    return a + 1\n}\n\nfn main() {\n    println(to_string(inc(1)))\n}\n";

const BAD: &str = "@ensures(result >= 0)\nfn dec(a: i64) -> i64 {\n    return a - 1\n}\n\nfn main() {\n    println(to_string(dec(1)))\n}\n";

#[test]
fn verify_reports_proved_and_exits_0() {
    let Some(z) = z3() else { return };
    let p = program("proved", GOOD);
    let cache = temp_dir("proved_cache");
    let (_out, err, code) = kryos(&["check", "--verify", p.to_str().unwrap()], &z, &cache);
    assert_eq!(code, 0, "{err}");
    // inc's @ensures and the @requires at main's call inc(1).
    assert!(err.contains("2 proved, 0 refuted, 0 unknown"), "{err}");
}

#[test]
fn verify_refuted_exits_1_with_e0560_and_counterexample() {
    let Some(z) = z3() else { return };
    let p = program("refuted", BAD);
    let cache = temp_dir("refuted_cache");
    let (_out, err, code) = kryos(&["check", "--verify", p.to_str().unwrap()], &z, &cache);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("error[E0560]"), "{err}");
    assert!(err.contains("@ensures(result >= 0)"), "{err}");
    assert!(err.contains("p.kry:1"), "{err}");
    assert!(err.contains("counterexample: a = "), "{err}");
}

#[test]
fn verify_json_schema() {
    let Some(z) = z3() else { return };
    let p = program("json", BAD);
    let cache = temp_dir("json_cache");
    let (out, err, code) = kryos(&["check", "--verify", "--verify-json", p.to_str().unwrap()], &z, &cache);
    assert_eq!(code, 1, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {out}"));
    let items = v.as_array().expect("array");
    assert_eq!(items.len(), 1, "{out}");
    let obj = items[0].as_object().expect("object");
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, vec!["contract", "counterexample", "file", "function", "kind", "line", "reason", "status"]);
    assert_eq!(obj["function"], "dec");
    assert_eq!(obj["kind"], "ensures");
    assert_eq!(obj["status"], "refuted");
    assert_eq!(obj["line"], 1);
    assert!(obj["counterexample"]["a"].is_i64(), "{out}");
}

#[test]
fn verify_without_z3_warns_w0560_exits_0() {
    let p = program("noz3", BAD);
    let cache = temp_dir("noz3_cache");
    let (_out, err, code) = kryos(&["check", "--verify", p.to_str().unwrap()], Path::new("no-such-z3"), &cache);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("warning[W0560]"), "{err}");
    assert!(err.contains("0 proved, 0 refuted, 1 unknown"), "{err}");
    let smt = cache.join("smt");
    assert!(!smt.exists() || std::fs::read_dir(&smt).expect("dir").next().is_none(), "nothing cached");
}

/// A stand-in solver that records that it ran.
fn marker_solver(dir: &Path) -> (PathBuf, PathBuf) {
    let marker = dir.join("ran.txt");
    if cfg!(windows) {
        let p = dir.join("markz3.cmd");
        std::fs::write(&p, format!("@echo off\r\necho ran> \"{}\"\r\nexit /b 3\r\n", marker.display())).expect("script");
        (p, marker)
    } else {
        let p = dir.join("markz3");
        std::fs::write(&p, format!("#!/bin/sh\necho ran > '{}'\nexit 3\n", marker.display())).expect("script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        (p, marker)
    }
}

#[test]
fn check_without_verify_never_runs_z3() {
    let p = program("plain", GOOD);
    let dir = temp_dir("plain_solver");
    let (solver, marker) = marker_solver(&dir);
    let (_out, err, code) = kryos(&["check", p.to_str().unwrap()], &solver, &dir);
    assert_eq!(code, 0, "{err}");
    assert!(!marker.exists(), "plain check ran the solver");
    let (_out, err, code) = kryos(&["check", "--verify", p.to_str().unwrap()], &solver, &dir);
    assert_eq!(code, 0, "{err}");
    assert!(marker.exists(), "--verify did not run the stand-in solver: {err}");
}

#[test]
fn explain_e0560_and_w0560() {
    for code in ["E0560", "W0560"] {
        let out = Command::new(env!("CARGO_BIN_EXE_kryos")).args(["explain", code]).output().expect("spawn");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{code}: {text}");
        assert!(text.contains(code) && text.contains("--verify"), "{code}: {text}");
    }
}

#[test]
fn manifest_and_audit_hide_contract_ghosts() {
    let p = program("ghosts", "@requires(a > 0)\n@ensures(result > a)\n@capabilities(io)\nfn inc(a: i64) -> i64 {\n    return a + 1\n}\n\n@capabilities(io)\nfn main() {\n    println(to_string(inc(1)))\n}\n");
    let cache = temp_dir("ghosts_cache");
    for args in [vec!["manifest"], vec!["manifest", "--strict"], vec!["manifest", "--inferred"], vec!["audit"]] {
        let mut a = args.clone();
        a.push(p.to_str().unwrap());
        let (out, err, _code) = kryos(&a, Path::new("no-such-z3"), &cache);
        assert!(!out.contains("__kryos") && !err.contains("__kryos"), "{args:?}: {out}{err}");
    }
    let (out, _err, _code) = kryos(&["manifest", p.to_str().unwrap()], Path::new("no-such-z3"), &cache);
    assert!(out.contains("\"inc\""), "{out}");
}

#[test]
fn refuted_requires_names_the_call_site() {
    let Some(z) = z3() else { return };
    let src = "@requires(b != 0)\nfn dv(a: i64, b: i64) -> i64 {\n    return a / b\n}\n\nfn main() {\n    let s: str = \"x\"\n    println(s)\n    println(to_string(dv(9, 0)))\n}\n";
    let p = program("callsite", src);
    let cache = temp_dir("callsite_cache");
    let (_out, err, code) = kryos(&["check", "--verify", p.to_str().unwrap()], &z, &cache);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("error[E0560]: `@requires(b != 0)` of `dv` does not hold at a call in `main`"), "{err}");
    assert!(err.contains("p.kry:9"), "{err}");
}

/// P2 security review D: a contract in an imported module was silently
/// skipped (0 refuted, exit 0). It must at least be reported as not
/// verified.
#[test]
fn imported_module_contract_is_reported_not_skipped() {
    let Some(z) = z3() else { return };
    let dir = temp_dir("imported");
    std::fs::create_dir_all(dir.join("src")).expect("src");
    std::fs::write(dir.join("kryos.toml"), "[package]\nname = \"imp\"\nversion = \"0.1.0\"\n").expect("toml");
    std::fs::write(dir.join("src").join("lib2.kry"), "@ensures(result > x)\npub fn inc(x: i64) -> i64 {\n    return x\n}\n").expect("lib");
    std::fs::write(dir.join("src").join("main.kry"), "use lib2::*\n\nfn main() {\n    println(to_string(inc(1)))\n}\n").expect("main");
    let cache = temp_dir("imported_cache");
    let (_out, err, code) = kryos(&["check", "--verify", dir.to_str().unwrap()], &z, &cache);
    assert!(err.contains("inc") && (err.contains("warning[W0560]") || err.contains("error[E0560]")), "{err}");
    assert!(!err.contains("0 proved, 0 refuted, 0 unknown"), "{err}");
    assert!(code == 0 || code == 1, "{err}");
}

/// P2 security review B: a relative PATH entry (`.`, or the empty entry a
/// trailing `;` makes) must never resolve the solver from the project.
#[test]
fn relative_path_entry_never_runs_a_planted_solver() {
    let dir = temp_dir("planted");
    let exe = if cfg!(windows) { "z3.exe" } else { "z3" };
    // On Windows the planted copy of a .cmd fails to start rather than
    // writing the marker; either way the message is no longer "not found".
    let (solver, marker) = marker_solver(&dir);
    std::fs::copy(&solver, dir.join(exe)).expect("plant");
    let p = program("planted_prog", GOOD);
    let path = std::env::join_paths([PathBuf::from("."), PathBuf::from("")]).expect("path");
    let out = Command::new(env!("CARGO_BIN_EXE_kryos"))
        .args(["check", "--verify", p.to_str().unwrap()])
        .current_dir(&dir)
        .env_remove("KRYOS_Z3")
        .env("PATH", &path)
        .env("KRYOS_CACHE_DIR", dir.join("cache"))
        .output()
        .expect("spawn kryos");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!marker.exists(), "the planted solver ran: {err}");
    assert!(err.contains("z3 not found"), "{err}");
}

/// The JSON row of `function`'s contract of `kind`.
fn row<'a>(rows: &'a serde_json::Value, function: &str, kind: &str) -> &'a serde_json::Value {
    rows.as_array().expect("array").iter().find(|r| r["function"] == function && r["kind"] == kind).unwrap_or_else(|| panic!("no {kind} row for {function}: {rows}"))
}

fn verify_json(tag: &str, src: &str) -> Option<(serde_json::Value, i32)> {
    let z = z3()?;
    let p = program(tag, src);
    let cache = temp_dir(&format!("{tag}_cache"));
    let (out, err, code) = kryos(&["check", "--verify", "--verify-json", p.to_str().unwrap()], &z, &cache);
    let rows = serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("json: {e}\n{out}\n{err}"));
    Some((rows, code))
}

/// P2 review C1: a callee `@ensures` that traps for some inputs must not be
/// assumed as `false` at the call, proving anything in the caller.
#[test]
fn trapping_callee_ensures_does_not_prove_the_caller() {
    let src = "@ensures(result / (x - x) == 1)\nfn anything(x: i64) -> i64 {\n    return x\n}\n\n@ensures(result == 42)\nfn caller(x: i64) -> i64 {\n    let y = anything(x)\n    return 7\n}\n\nfn main() {\n    println(to_string(caller(1)))\n}\n";
    let Some((rows, code)) = verify_json("trap_ens", src) else { return };
    assert_eq!(row(&rows, "anything", "ensures")["status"], "refuted", "{rows}");
    assert_ne!(row(&rows, "caller", "ensures")["status"], "proved", "{rows}");
    assert_eq!(code, 1);
}

/// P2 review I1: in a function with no contracts of its own, a value from an
/// uncontracted callee is unmodeled, so a requires on it is unknown.
#[test]
fn uncontracted_callee_value_is_unknown_in_a_lenient_caller() {
    let src = "@requires(x > 0)\nfn need(x: i64) -> i64 {\n    return x\n}\n\nfn five() -> i64 {\n    return 5\n}\n\nfn main() {\n    println(to_string(need(five())))\n}\n";
    let Some((rows, code)) = verify_json("lenient", src) else { return };
    assert_eq!(row(&rows, "main", "requires-at-call")["status"], "unknown", "{rows}");
    assert_eq!(code, 0, "{rows}");
}

/// P2 review I2: a counterexample through a loop cut says "is not proved",
/// labels the cut values, and never shows compiler temporaries.
#[test]
fn loop_cut_counterexample_is_relative_and_names_only_source_locals() {
    let Some(z) = z3() else { return };
    let src = "@requires(n >= 0)\n@requires(n < 1000)\n@ensures(result == n)\nfn wk(n: i64) -> i64 {\n    let mut i = 0\n    @invariant(i >= 0)\n    while i < n {\n        i = i + 1\n    }\n    return i\n}\n\nfn main() {\n    println(to_string(wk(10)))\n}\n";
    let p = program("cut_cex", src);
    let cache = temp_dir("cut_cex_cache");
    let (_out, err, code) = kryos(&["check", "--verify", p.to_str().unwrap()], &z, &cache);
    assert!(err.contains("is not proved") && err.contains("`i` at the loop head"), "{err}");
    assert!(!err.contains("`_"), "temporary in the counterexample: {err}");
    assert_eq!(code, 1);
}

/// P2 review C2: a call-site requires inside a method or a closure is checked.
#[test]
fn requires_at_calls_in_methods_and_closures_are_checked() {
    let src = "@requires(x > 0)\nfn need(x: i64) -> i64 {\n    return x\n}\n\nstruct C {\n    n: i64,\n}\n\nimpl C {\n    fn run(self) -> i64 {\n        return need(0 - 1)\n    }\n}\n\nfn main() {\n    let c = C { n: 3 }\n    println(to_string(c.run()))\n    let f = |k: i64| need(0 - 2)\n    println(to_string(f(1)))\n}\n";
    let Some((rows, code)) = verify_json("methods", src) else { return };
    let refuted = rows.as_array().unwrap().iter().filter(|r| r["kind"] == "requires-at-call" && r["status"] == "refuted").count();
    assert_eq!(refuted, 2, "{rows}");
    assert_eq!(code, 1);
}
