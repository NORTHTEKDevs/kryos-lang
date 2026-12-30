//! The lowering cache: a warm compile that replays lowered declarations
//! must produce exactly what a cold one does. Its own test binary: lowering
//! keeps process-wide state, and a compile on another test thread between
//! two session compiles would turn every replay into a miss.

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

/// Compile on a thread with the CLI's 256 MiB stack: the test harness's
/// default stack is too small for the larger examples.
fn on_big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(f)
        .expect("spawn")
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e));
}

fn first_diff(a: &str, b: &str) -> String {
    let (al, bl): (Vec<&str>, Vec<&str>) = (a.lines().collect(), b.lines().collect());
    match al.iter().zip(&bl).position(|(x, y)| x != y) {
        Some(i) => format!("line {i}:\n  cold: {}\n  warm: {}", al[i], bl[i]),
        None => format!("lengths differ: {} vs {} lines", al.len(), bl.len()),
    }
}

fn temp_project(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_session_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const UTIL_BASE: &str = "struct P {\n    a: i64,\n}\n\nenum Shape {\n    Circle(i64),\n    Square(i64),\n}\n\ntrait Named {\n    fn name(self) -> str\n    fn greet(self) -> str {\n        return \"hi \" + self.name()\n    }\n}\n\nimpl Named for P {\n    fn name(self) -> str {\n        return \"p\" + to_string(self.a)\n    }\n}\n\nfn twice<T>(x: T) -> [T] {\n    return [x, x]\n}\n\nfn area(s: Shape) -> i64 {\n    match s {\n        Shape.Circle(r) => return r * r * 3,\n        Shape.Square(w) => return w * w,\n    }\n}\n\nfn f(x: i64) -> i64 {\n    return x + 1\n}\n";

const MAIN_BASE: &str = "use util::{f, P, Shape, area, twice, Named}\nuse std::string::{repeat}\n\nfn main() {\n    let p: P = P { a: 2 }\n    let xs = twice(f(p.a))\n    let g = |n| n + len(xs)\n    let mut ys = []\n    ys = push(ys, p)\n    println(repeat(p.greet(), 2))\n    println(to_string(area(Shape.Circle(g(1)))) + to_string(len(ys)))\n}\n";

/// The lowering cache replays unchanged declarations and still gives, after
/// every kind of edit, exactly the MIR and diagnostics of a cold compile.
#[test]
fn warm_lowering_matches_cold_across_edits() {
    on_big_stack(|| {
        let dir = temp_project("lower_cache");
        let main = dir.join("main.kry");
        let util = dir.join("util.kry");
        let swap = |text: &str, from: &str, to: &str| -> String {
            assert!(text.contains(from), "edit anchor {from:?} missing");
            text.replace(from, to)
        };
        // (util text, main text, expect a replay of the stdlib declarations)
        let edits: Vec<(String, String, bool)> = vec![
            (UTIL_BASE.into(), MAIN_BASE.into(), false),
            // a body edit in the root file
            (UTIL_BASE.into(), swap(MAIN_BASE, "g(1)", "g(2)"), true),
            // a line inserted above the root's lambda and empty-array let (their spans shift)
            (UTIL_BASE.into(), swap(MAIN_BASE, "    let p: P", "    let k = 5\n    let p: P"), true),
            // a body edit in the imported user module (merged before the
            // stdlib modules main imports after it, so they lower again)
            (swap(UTIL_BASE, "x + 1", "x + 2"), MAIN_BASE.into(), false),
            // a signature change
            (swap(UTIL_BASE, "fn f(x: i64) -> i64 {\n    return x + 1", "fn f(x: i64) -> i32 {\n    return (x + 1) as i32"), MAIN_BASE.into(), false),
            // a struct field's type
            (swap(UTIL_BASE, "    a: i64,", "    a: i32,"), MAIN_BASE.into(), false),
            // an enum variant
            (swap(swap(UTIL_BASE, "    Square(i64),", "    Square(i64),\n    Tri(i64),").as_str(), "Shape.Square(w) => return w * w,", "Shape.Square(w) => return w * w,\n        Shape.Tri(t) => return t,"), MAIN_BASE.into(), false),
            // a generic function's body
            (swap(UTIL_BASE, "return [x, x]", "return [x, x, x]"), MAIN_BASE.into(), false),
            // a trait default method's body
            (swap(UTIL_BASE, "\"hi \"", "\"hello \""), MAIN_BASE.into(), false),
            // a capability annotation and a gated call
            (swap(UTIL_BASE, "fn f(x: i64) -> i64 {\n    return x + 1", "@capabilities(process)\nfn f(x: i64) -> i64 {\n    return x + len(env_get(\"HOME\"))"), MAIN_BASE.into(), false),
            // an import removed
            (UTIL_BASE.into(), swap(swap(MAIN_BASE, "use std::string::{repeat}\n", "").as_str(), "repeat(p.greet(), 2)", "p.greet()"), false),
            (UTIL_BASE.into(), MAIN_BASE.into(), false),
            (UTIL_BASE.into(), swap(MAIN_BASE, "g(1)", "g(3)"), true),
        ];
        let config = mir_config(&main);
        let mut session = CompileSession::new();
        for (i, (u, m, expect_replay)) in edits.iter().enumerate() {
            std::fs::write(&util, u).unwrap();
            std::fs::write(&main, m).unwrap();
            let cold_result = compile_file(&main, &config);
            if i == 0 {
                assert!(cold_result.success, "the base program must compile: {:?}", cold_result.diagnostics);
            }
            let cold = fingerprint(&cold_result);
            let (replayed_before, _) = session.lowering_stats();
            let warm = fingerprint(&session.compile(&main, &config, None));
            let (replayed_after, _) = session.lowering_stats();
            assert!(cold == warm, "edit {i}: warm compile differs from cold: {}", first_diff(&cold, &warm));
            if *expect_replay {
                assert!(replayed_after > replayed_before, "edit {i}: unchanged declarations were lowered again");
            }
        }
    });
}
