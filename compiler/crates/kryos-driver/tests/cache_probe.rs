//! Generalization probe for the warm `CompileSession`: a long sequence of
//! realistic and adversarial edits to a root file and a user module, each
//! compiled cold and warm, must give identical MIR and diagnostics at every
//! step; and two sessions compiling on two threads at once must each match
//! their cold result.

use std::path::{Path, PathBuf};

use kryos_driver::{compile_file, BuildConfig, BuildMode, CapabilityMode, CompileResult, CompileSession, OutputType};

fn mir_config(path: &Path) -> BuildConfig {
    BuildConfig {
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
        capability_mode: CapabilityMode::Inferred,
    }
}

fn fingerprint(r: &CompileResult) -> String {
    format!(
        "success={}\ndiagnostics={:?}\nmir={}",
        r.success,
        r.diagnostics,
        r.mir.as_ref().map(|m| m.to_string()).unwrap_or_default()
    )
}

fn on_big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(f)
        .expect("spawn")
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e));
}

fn temp_project(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_probe_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn first_diff(a: &str, b: &str) -> String {
    let (al, bl): (Vec<&str>, Vec<&str>) = (a.lines().collect(), b.lines().collect());
    match al.iter().zip(&bl).position(|(x, y)| x != y) {
        Some(i) => format!("line {i}:\n  cold: {}\n  warm: {}", al[i], bl[i]),
        None => format!("lengths differ: {} vs {} lines", al.len(), bl.len()),
    }
}

const UTIL: &str = "use std::string::{repeat}\n\nstruct Box {\n    v: str,\n    n: i64,\n}\n\nenum Tag {\n    A(i64),\n    B(str),\n}\n\nfn wrap(s: str) -> Box {\n    return Box { v: repeat(s, 2), n: len(s) }\n}\n\nfn tag_len(t: Tag) -> i64 {\n    match t {\n        Tag.A(n) => return n,\n        Tag.B(s) => return len(s),\n    }\n}\n\nfn first<T>(xs: [T]) -> T {\n    return xs[0]\n}\n";

const MAIN: &str = "use util::{Box, Tag, wrap, tag_len, first}\nuse std::iter::{map}\n\nfn main() {\n    let b: Box = wrap(\"ab\")\n    let xs = map([1, 2, 3], |x: i64| x * b.n)\n    println(b.v + to_string(first(xs)) + to_string(tag_len(Tag.B(\"xyz\"))))\n}\n";

fn sub(base: &str, from: &str, to: &str) -> String {
    assert!(base.contains(from), "probe edit `{from}` not found");
    base.replacen(from, to, 1)
}

/// (label, root text, util text, util present)
fn steps() -> Vec<(&'static str, String, String, bool)> {
    let m = MAIN.to_string();
    let u = UTIL.to_string();
    let mut v: Vec<(&'static str, String, String, bool)> = Vec::new();
    let mut s = |l: &'static str, m: String, u: String| v.push((l, m, u, true));
    // Boundary
    s("base", m.clone(), u.clone());
    s("same again", m.clone(), u.clone());
    s("empty root", String::new(), u.clone());
    s("whitespace root", "   \n\t\n".into(), u.clone());
    s("base back", m.clone(), u.clone());
    s("bom util", m.clone(), format!("\u{feff}{u}"));
    s("crlf util", m.clone(), u.replace('\n', "\r\n"));
    s("crlf root", m.replace('\n', "\r\n"), u.clone());
    s("trailing comment util", m.clone(), format!("{u}// tail\n"));
    s("leading comment util", m.clone(), format!("// head\n{u}"));
    s("unicode string", sub(&m, "\"ab\"", "\"\u{e9}\u{1f600}\u{5d0}\""), u.clone());
    s("long name", sub(&m, "let b: Box", &format!("let b{}: Box", "x".repeat(300))).replace("b.n", &format!("b{}.n", "x".repeat(300))).replace("b.v", &format!("b{}.v", "x".repeat(300))), u.clone());
    s("base 2", m.clone(), u.clone());
    // Data shape: struct / enum / generic / signature edits in the module
    s("field added", m.clone(), sub(&u, "    n: i64,\n}", "    n: i64,\n    extra: bool,\n}").replace("n: len(s) }", "n: len(s), extra: true }"));
    s("field reordered", m.clone(), sub(&u, "    v: str,\n    n: i64,", "    n: i64,\n    v: str,"));
    s("field type changed", m.clone(), sub(&u, "    n: i64,\n}", "    n: i32,\n}").replace("n: len(s) }", "n: len(s) as i32 }"));
    s("struct made copy", m.clone(), sub(&u, "struct Box {", "@copy\nstruct Box {"));
    s("variant added", m.clone(), sub(&u, "    B(str),\n}", "    B(str),\n    C,\n}").replace("        Tag.B(s) => return len(s),\n", "        Tag.B(s) => return len(s),\n        Tag.C => return 0,\n"));
    s("variant payload changed", m.clone(), sub(&u, "    A(i64),", "    A(str),").replace("Tag.A(n) => return n,", "Tag.A(n) => return len(n),"));
    s("generic made concrete", m.clone(), sub(&u, "fn first<T>(xs: [T]) -> T {", "fn first(xs: [i64]) -> i64 {"));
    s("body edit", m.clone(), sub(&u, "repeat(s, 2)", "repeat(s, 3)"));
    s("signature edit", m.clone(), sub(&u, "fn wrap(s: str) -> Box {", "fn wrap(s: str, k: i64) -> Box {").replace("repeat(s, 2)", "repeat(s, k)"));
    s("caller fixed", sub(&m, "wrap(\"ab\")", "wrap(\"ab\", 4)"), sub(&u, "fn wrap(s: str) -> Box {", "fn wrap(s: str, k: i64) -> Box {").replace("repeat(s, 2)", "repeat(s, k)"));
    s("base 3", m.clone(), u.clone());
    s("fn reordered", m.clone(), {
        let (a, b) = u.split_at(u.find("fn first").unwrap());
        format!("{b}\n{a}")
    });
    s("struct renamed (broken)", m.clone(), u.replace("Box", "Crate"));
    s("both renamed", m.replace("Box", "Crate"), u.replace("Box", "Crate"));
    s("base 4", m.clone(), u.clone());
    // Errors and recovery
    s("parse error util", m.clone(), sub(&u, "fn wrap(", "fn wrap(("));
    s("recovered", m.clone(), u.clone());
    s("type error root", sub(&m, "first(xs)", "first(\"no\")"), u.clone());
    s("undefined name", sub(&m, "tag_len(", "tag_lenx("), u.clone());
    s("unknown import item", sub(&m, "first}", "first, nope}"), u.clone());
    s("unknown module", sub(&m, "use util::", "use utilx::"), u.clone());
    s("recovered 2", m.clone(), u.clone());
    // Adversarial: capabilities, @opaque, externs, reserved names
    s("env read no caps", sub(&m, "fn main() {\n", "fn main() {\n    println(env_get(\"HOME\"))\n"), u.clone());
    s("env read with caps", sub(&m, "fn main() {\n", "@capabilities(process)\nfn main() {\n    println(env_get(\"HOME\"))\n"), u.clone());
    s("module reads env", m.clone(), sub(&u, "fn wrap(s: str) -> Box {\n", "fn wrap(s: str) -> Box {\n    println(env_get(\"X\"))\n"));
    s("module writes file", m.clone(), sub(&u, "fn wrap(s: str) -> Box {\n", "fn wrap(s: str) -> Box {\n    file_write(\"x.txt\", s)\n"));
    s("main grants fs", sub(&m, "fn main() {", "@capabilities(fs:write)\nfn main() {"), sub(&u, "fn wrap(s: str) -> Box {\n", "fn wrap(s: str) -> Box {\n    file_write(\"x.txt\", s)\n"));
    s("only fs:read", sub(&m, "fn main() {", "@capabilities(fs:read)\nfn main() {"), sub(&u, "fn wrap(s: str) -> Box {\n", "fn wrap(s: str) -> Box {\n    file_write(\"x.txt\", s)\n"));
    s("opaque forge in module", m.clone(), format!("use std::sync::{{atomic_int, AtomicInt}}\n{}", sub(&u, "fn wrap(s: str) -> Box {\n", "fn wrap(s: str) -> Box {\n    let a = atomic_int(1)\n    println(to_string(a.cell))\n")));
    s("opaque legit in module", m.clone(), format!("use std::sync::{{atomic_int, AtomicInt}}\n{}", sub(&u, "fn wrap(s: str) -> Box {\n", "fn wrap(s: str) -> Box {\n    let a = atomic_int(1)\n    println(to_string(a.load()))\n")));
    s("opaque forge in root", format!("use std::sync::{{atomic_int, AtomicInt}}\n{}", sub(&m, "fn main() {\n", "fn main() {\n    let a = atomic_int(1)\n    println(to_string(a.cell))\n")), u.clone());
    s("raw memory in module", m.clone(), sub(&u, "fn wrap(s: str) -> Box {\n", "fn wrap(s: str) -> Box {\n    let p = alloc(8)\n"));
    s("extern in module", m.clone(), format!("extern {{\n    fn kryos_env_get_len() -> i64\n}}\n{}", sub(&u, "fn wrap(s: str) -> Box {\n", "fn wrap(s: str) -> Box {\n    println(to_string(kryos_env_get_len()))\n")));
    s("reserved name in module", m.clone(), format!("{u}\nfn __kryos_arc_drop_Box(x: i64) -> i64 {{\n    return x\n}}\n"));
    s("shadow builtin in module", m.clone(), format!("{u}\nfn len(x: str) -> i64 {{\n    return 7\n}}\n"));
    s("recovered 3", m.clone(), u.clone());
    // Heavy tail: many declarations, a large module
    s("big module", m.clone(), {
        let mut big = u.clone();
        for i in 0..300 {
            big.push_str(&format!("\nfn gen{i}(x: i64) -> i64 {{\n    return x * {i} + len(\"{i}\")\n}}\n"));
        }
        big
    });
    s("big module edited mid", m.clone(), {
        let mut big = u.clone();
        for i in 0..300 {
            let k = if i == 150 { 9999 } else { i };
            big.push_str(&format!("\nfn gen{i}(x: i64) -> i64 {{\n    return x * {k} + len(\"{i}\")\n}}\n"));
        }
        big
    });
    s("recovered 4", m.clone(), u.clone());
    let mut out = v;
    out.push(("module deleted", m.clone(), u.clone(), false));
    out.push(("module restored", m.clone(), u.clone(), true));
    out.push(("module deleted, root standalone", "fn main() {\n    println(\"solo\")\n}\n".into(), u.clone(), false));
    out.push(("final base", m, u, true));
    out
}

#[test]
fn warm_matches_cold_across_probe_edits() {
    on_big_stack(|| {
        let dir = temp_project("edits");
        let main = dir.join("main.kry");
        let util = dir.join("util.kry");
        let mut session = CompileSession::new();
        let mut failures = Vec::new();
        let all = steps();
        for (i, (label, m, u, util_present)) in all.iter().enumerate() {
            std::fs::write(&main, m).unwrap();
            if *util_present {
                std::fs::write(&util, u).unwrap();
            } else {
                let _ = std::fs::remove_file(&util);
            }
            let cold_r = compile_file(&main, &mir_config(&main));
            // The adversarial steps must really be rejected (a probe whose
            // every step compiled, or every step failed, would prove nothing).
            let must_fail = ["no caps", "module reads env", "module writes file", "only fs:read", "forge", "raw memory", "extern in module", "reserved name", "parse error", "type error", "undefined", "unknown", "broken"];
            let must_pass = ["base", "recovered", "legit", "with caps", "grants fs", "caller fixed", "both renamed", "big module", "solo"];
            if must_fail.iter().any(|k| label.contains(k)) && cold_r.success {
                failures.push(format!("step {i} `{label}`: compiled, expected rejection"));
            }
            if must_pass.iter().any(|k| label.contains(k)) && !label.contains("deleted") && !cold_r.success {
                failures.push(format!("step {i} `{label}`: rejected: {:?}", cold_r.diagnostics));
            }
            let cold = fingerprint(&cold_r);
            let warm = fingerprint(&session.compile(&main, &mir_config(&main), None));
            if cold != warm {
                failures.push(format!("step {i} `{label}`: {}", first_diff(&cold, &warm)));
            }
        }
        eprintln!("cache_probe: {} steps, lowering {:?}", all.len(), session.lowering_stats());
        assert!(failures.is_empty(), "{} of {} steps differ:\n{}", failures.len(), all.len(), failures.join("\n"));
    });
}

const COPY_A: &str = "@copy\nstruct Q {\n    a: i64,\n}\n\nfn main() {\n    let xs = [(Q { a: 1 }, 2), (Q { a: 3 }, 4)]\n    let t = xs[1]\n    println(to_string(t.0.a))\n}\n";
const OWNED_B: &str = "struct Q {\n    a: str,\n}\n\nfn main() {\n    let xs = [(Q { a: \"x\" }, 2), (Q { a: \"y\" }, 4)]\n    let t = xs[1]\n    println(t.0.a)\n}\n";

#[test]
fn concurrent_sessions_match_cold() {
    let run = |tag: &'static str, src: &'static str| {
        std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn(move || {
                let dir = temp_project(tag);
                let main = dir.join("main.kry");
                std::fs::write(&main, src).unwrap();
                let cold = fingerprint(&compile_file(&main, &mir_config(&main)));
                let mut session = CompileSession::new();
                for i in 0..12 {
                    std::fs::write(&main, format!("{src}// edit {i}\n")).unwrap();
                    let warm = fingerprint(&session.compile(&main, &mir_config(&main), None));
                    let cold_now = fingerprint(&compile_file(&main, &mir_config(&main)));
                    assert_eq!(cold_now, warm, "{tag} rep {i}: {}", first_diff(&cold_now, &warm));
                }
                cold
            })
            .expect("spawn")
    };
    let a = run("conc_a", COPY_A);
    let b = run("conc_b", OWNED_B);
    a.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
    b.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
}
