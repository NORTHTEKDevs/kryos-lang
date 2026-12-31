//! The lowering cache: a warm compile that replays lowered declarations
//! must produce exactly what a cold one does. Its own test binary, so its
//! replay counts stay exact and are not affected by other suites' compiles.

use std::path::{Path, PathBuf};

use kryos_driver::{compile_file, compile_file_with_backend, BuildConfig, BuildMode, CapabilityMode, CompileResult, CompileSession, OutputType};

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

/// Carryover A7: in the edit-to-run bench, one warm compile in 21 replayed
/// nothing. Same pattern here (prime, then root-only edits with a cold
/// compile between warm ones): every warm compile must replay the same
/// number of declarations.
#[test]
fn every_warm_root_edit_replays_the_imports() {
    on_big_stack(|| {
        let dir = temp_project("replay_every");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/bench/edit_to_run/multi_file");
        for entry in std::fs::read_dir(&fixture).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().is_some_and(|e| e == "kry") {
                std::fs::copy(&p, dir.join(p.file_name().unwrap())).unwrap();
            }
        }
        let main = dir.join("main.kry");
        let backend = kryos_codegen_cranelift::CraneliftBackend::new();
        let mut config = mir_config(&main);
        config.output_type = OutputType::Object;
        config.output = Some(dir.join("main.obj").to_string_lossy().to_string());
        let edit = |n: usize| {
            let mut text = std::fs::read_to_string(&main).unwrap();
            text.push_str(&format!("// edit {n}\n"));
            std::fs::write(&main, text).unwrap();
        };
        let mut session = CompileSession::new();
        assert!(session.compile(&main, &config, Some(&backend)).success, "prime compile failed");
        let mut per_compile = Vec::new();
        for rep in 0..8 {
            edit(2 * rep);
            assert!(compile_file_with_backend(&main, &config, Some(&backend)).success);
            edit(2 * rep + 1);
            let (before, _) = session.lowering_stats();
            assert!(session.compile(&main, &config, Some(&backend)).success);
            per_compile.push(session.lowering_stats().0 - before);
        }
        assert!(per_compile.iter().all(|&n| n > 0 && n == per_compile[0]), "replayed per warm compile: {per_compile:?}");
    });
}

/// Codegen reuse: a warm Cranelift object is byte-for-byte the cold one, and
/// an edit to one function reuses the machine code of the others.
#[test]
fn warm_object_bytes_equal_cold() {
    on_big_stack(|| {
        let dir = temp_project("code_cache");
        let main = dir.join("main.kry");
        let util = dir.join("util.kry");
        std::fs::write(&util, UTIL_BASE).unwrap();
        let mains = [
            MAIN_BASE.to_string(),
            MAIN_BASE.replace("g(1)", "g(2)"),
            MAIN_BASE.replace("repeat(p.greet(), 2)", "repeat(p.greet(), 3) + \"!\""),
            MAIN_BASE.to_string(),
        ];
        let backend = kryos_codegen_cranelift::CraneliftBackend::new();
        let mut config = mir_config(&main);
        config.output_type = OutputType::Object;
        config.output = Some(dir.join("main.obj").to_string_lossy().to_string());
        let mut session = CompileSession::new();
        for (i, m) in mains.iter().enumerate() {
            std::fs::write(&main, m).unwrap();
            let cold = compile_file_with_backend(&main, &config, Some(&backend));
            assert!(cold.success, "edit {i}: cold compile failed: {:?}", cold.diagnostics);
            let (hits_before, _) = session.codegen_stats();
            let warm = session.compile(&main, &config, Some(&backend));
            let (hits_after, _) = session.codegen_stats();
            assert!(warm.success, "edit {i}: warm compile failed: {:?}", warm.diagnostics);
            let (c, w) = (cold.object_bytes.expect("cold object"), warm.object_bytes.expect("warm object"));
            assert!(c == w, "edit {i}: warm object differs from cold ({} vs {} bytes)", c.len(), w.len());
            if i > 0 {
                assert!(hits_after > hits_before, "edit {i}: no function's machine code was reused");
            }
        }
    });
}

/// The warm-corpus gate (`tests/warm_corpus_gate.sh`): every example and
/// zero_holes fixture compiled to an object cold, then twice through one
/// session that the previous fixture left warm. MIR, diagnostics and object
/// bytes must equal the cold compile's. Slow; run on demand.
#[test]
#[ignore]
fn warm_corpus_matches_cold() {
    on_big_stack(|| {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let mut files = Vec::new();
        for dir in ["examples", "tests/zero_holes"] {
            let mut v: Vec<PathBuf> = std::fs::read_dir(repo.join(dir))
                .unwrap()
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "kry"))
                .collect();
            v.sort();
            files.extend(v);
        }
        if let Ok(filter) = std::env::var("KRYOS_WARM_CORPUS_FILTER") {
            files.retain(|p| p.to_string_lossy().contains(&filter));
        }
        let backend = kryos_codegen_cranelift::CraneliftBackend::new();
        let out = std::env::temp_dir().join(format!("kryos_warm_corpus_{}.obj", std::process::id()));
        let mut session = CompileSession::new();
        let mut failures = Vec::new();
        for path in &files {
            let mut config = mir_config(path);
            config.output_type = OutputType::Object;
            config.output = Some(out.to_string_lossy().to_string());
            let cold = compile_file_with_backend(path, &config, Some(&backend));
            let cold_fp = fingerprint(&cold);
            // A second cold compile tells a cache defect from a compile that
            // is not deterministic to begin with.
            let cold2 = compile_file_with_backend(path, &config, Some(&backend));
            let cold2_fp = fingerprint(&cold2);
            if cold2_fp != cold_fp || cold2.object_bytes != cold.object_bytes {
                let what = if cold2_fp != cold_fp { first_diff(&cold_fp, &cold2_fp) } else { "object bytes".into() };
                if let Ok(dir) = std::env::var("KRYOS_WARM_CORPUS_DUMP") {
                    let stem = path.file_stem().unwrap().to_string_lossy().to_string();
                    std::fs::write(Path::new(&dir).join(format!("{stem}.cold.obj")), cold.object_bytes.as_deref().unwrap_or_default()).unwrap();
                    std::fs::write(Path::new(&dir).join(format!("{stem}.cold2.obj")), cold2.object_bytes.as_deref().unwrap_or_default()).unwrap();
                }
                failures.push(format!("{}: two cold compiles differ: {what}", path.display()));
                continue;
            }
            for round in 0..2 {
                let warm = session.compile(path, &config, Some(&backend));
                let warm_fp = fingerprint(&warm);
                if cold_fp != warm_fp {
                    failures.push(format!("{} (round {round}): {}", path.display(), first_diff(&cold_fp, &warm_fp)));
                } else if cold.object_bytes != warm.object_bytes {
                    if let Ok(dir) = std::env::var("KRYOS_WARM_CORPUS_DUMP") {
                        let stem = path.file_stem().unwrap().to_string_lossy().to_string();
                        std::fs::write(Path::new(&dir).join(format!("{stem}.cold.obj")), cold.object_bytes.as_deref().unwrap_or_default()).unwrap();
                        std::fs::write(Path::new(&dir).join(format!("{stem}.warm{round}.obj")), warm.object_bytes.as_deref().unwrap_or_default()).unwrap();
                    }
                    failures.push(format!("{} (round {round}): object bytes differ", path.display()));
                }
            }
        }
        let (replayed, lowered) = session.lowering_stats();
        let (hits, misses) = session.codegen_stats();
        println!("warm corpus: {} files; lowering replayed {replayed} lowered {lowered}; codegen reused {hits} compiled {misses}", files.len());
        assert!(failures.is_empty(), "{} warm compiles differ from cold:\n{}", failures.len(), failures.join("\n"));
        assert!(replayed > 0 && hits > 0, "the warm path was never exercised");
    });
}

/// Cold Cranelift objects are deterministic: the per-type drop helpers were
/// declared in HashMap order, so two compiles of one program swapped their
/// symbols (found by the warm-corpus gate; the cache cannot match a cold
/// compile that does not match itself). Five struct types with heap fields
/// agree by chance in about 1 of 120 compile pairs.
#[test]
fn cold_object_is_deterministic() {
    on_big_stack(|| {
        let dir = temp_project("cold_det");
        let main = dir.join("main.kry");
        let mut src = String::new();
        for t in ["A", "B", "C", "D", "E"] {
            src += &format!("struct {t} {{\n    s: str,\n}}\n\nenum E{t} {{\n    V(str),\n    W,\n}}\n\n");
        }
        src += "fn main() {\n    let a = A { s: \"a\" }\n    let b = B { s: \"b\" }\n    let c = C { s: \"c\" }\n    let d = D { s: \"d\" }\n    let e = E { s: \"e\" }\n    let x = EA.V(\"x\")\n    let y = EB.V(\"y\")\n    let z = EC.V(\"z\")\n    let u = ED.V(\"u\")\n    let w = EE.V(\"w\")\n    println(a.s + b.s + c.s + d.s + e.s)\n    match x { EA.V(s) => println(s), _ => {} }\n    match y { EB.V(s) => println(s), _ => {} }\n    match z { EC.V(s) => println(s), _ => {} }\n    match u { ED.V(s) => println(s), _ => {} }\n    match w { EE.V(s) => println(s), _ => {} }\n}\n";
        std::fs::write(&main, src).unwrap();
        let backend = kryos_codegen_cranelift::CraneliftBackend::new();
        let mut config = mir_config(&main);
        config.output_type = OutputType::Object;
        config.output = Some(dir.join("main.obj").to_string_lossy().to_string());
        let first = compile_file_with_backend(&main, &config, Some(&backend));
        assert!(first.success, "compile failed: {:?}", first.diagnostics);
        for i in 0..4 {
            let again = compile_file_with_backend(&main, &config, Some(&backend));
            assert!(again.object_bytes == first.object_bytes, "compile {i} produced a different object");
        }
    });
}

/// Same, for a function holding refs: the locals reloaded after a call were
/// walked in HashMap order (`borrow_slots`), so the machine code differed
/// between compiles of one program.
#[test]
fn cold_object_with_refs_is_deterministic() {
    on_big_stack(|| {
        let main = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/zero_holes/ref_named_ref_legal.kry");
        let backend = kryos_codegen_cranelift::CraneliftBackend::new();
        let mut config = mir_config(&main);
        config.output_type = OutputType::Object;
        config.output = Some(temp_project("cold_det_refs").join("main.obj").to_string_lossy().to_string());
        let first = compile_file_with_backend(&main, &config, Some(&backend));
        assert!(first.success, "compile failed: {:?}", first.diagnostics);
        for i in 0..4 {
            let again = compile_file_with_backend(&main, &config, Some(&backend));
            assert!(again.object_bytes == first.object_bytes, "compile {i} produced a different object");
        }
    });
}

/// The struct-cycle error names the cycle from its first declared struct,
/// not from whichever struct HashMap iteration reached first (two cold
/// compiles reported `B -> C -> A -> B` and `A -> B -> C -> A`).
#[test]
fn struct_cycle_error_is_deterministic() {
    on_big_stack(|| {
        let main = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/zero_holes/struct_cycle_behind_chain.kry");
        let config = mir_config(&main);
        for i in 0..6 {
            let r = compile_file(&main, &config);
            let msg = r.diagnostics.first().map(|d| d.message.clone()).unwrap_or_default();
            assert!(msg.contains("A -> B -> C -> A"), "compile {i}: {msg}");
        }
    });
}

/// An imported function's trace location is its own file and declaration
/// line. It was the root file's path and that file's last line (a stdlib
/// span resolved against the root file and clamped), which also made every
/// stdlib function's code change with the root file's length.
#[test]
fn imported_function_trace_location_is_its_own() {
    on_big_stack(|| {
        let dir = temp_project("trace_loc");
        let main = dir.join("main.kry");
        let stdlib = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib/string.kry");
        let text = std::fs::read_to_string(&stdlib).unwrap();
        let want = text.lines().position(|l| l.starts_with("fn repeat(")).expect("fn repeat in string.kry") as u32 + 1;
        let config = mir_config(&main);
        for pad in ["", "\n\n\n\n\n"] {
            std::fs::write(&main, format!("use std::string::{{repeat}}\n\nfn main() {{\n    println(repeat(\"ab\", 3))\n}}\n{pad}")).unwrap();
            let r = compile_file(&main, &config);
            assert!(r.success, "compile failed: {:?}", r.diagnostics);
            let mir = r.mir.expect("mir");
            let f = mir.functions.iter().find(|f| f.name.contains("repeat")).expect("repeat lowered");
            let file = f.source_file.clone().unwrap_or_default();
            assert!(file.ends_with("string.kry"), "{}: file {file}", f.name);
            assert_eq!(f.source_line, want, "{}: line", f.name);
        }
    });
}
