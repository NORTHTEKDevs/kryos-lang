//! `CompileSession`: a warm compile must produce exactly what a cold one does.

use std::path::{Path, PathBuf};

use kryos_driver::{
    check_file_with_options_full, compile_file, BuildConfig, BuildMode, CapabilityMode, CompileResult,
    CompileSession, OutputType,
};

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

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn kry_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "kry"))
        .collect();
    v.sort();
    v
}

/// Every example plus every 8th zero_holes fixture.
fn corpus() -> Vec<PathBuf> {
    let mut v = kry_files(&repo().join("examples"));
    v.extend(kry_files(&repo().join("tests/zero_holes")).into_iter().step_by(8));
    assert!(v.len() > 20, "corpus too small: {}", v.len());
    v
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

#[test]
fn session_matches_cold_compile() {
    on_big_stack(session_matches_cold_compile_body);
}

fn session_matches_cold_compile_body() {
    let mut session = CompileSession::new();
    for path in corpus() {
        let config = mir_config(&path);
        let cold = fingerprint(&compile_file(&path, &config));
        let first = fingerprint(&session.compile(&path, &config, None));
        let warm = fingerprint(&session.compile(&path, &config, None));
        assert!(cold == first, "first session compile differs from cold for {}: {}", path.display(), first_diff(&cold, &first));
        assert!(cold == warm, "warm session compile differs from cold for {}: {}", path.display(), first_diff(&cold, &warm));

        let cold_check = format!("{:?}", check_file_with_options_full(&path, false, CapabilityMode::Inferred).0);
        let warm_check = format!("{:?}", session.check(&path, CapabilityMode::Inferred).0);
        assert!(cold_check == warm_check, "warm check differs from cold for {}", path.display());
    }
}

/// Function order in the MIR must not depend on HashMap iteration: the
/// actor dispatch functions came out in a different order per compile.
/// Ten compiles of a two-actor program agree by chance 1 time in 512.
#[test]
fn mir_function_order_is_deterministic() {
    on_big_stack(|| {
        let path = repo().join("tests/zero_holes/actor_msg_actor_arg.kry");
        let config = mir_config(&path);
        let first = fingerprint(&compile_file(&path, &config));
        for _ in 0..9 {
            let again = fingerprint(&compile_file(&path, &config));
            assert!(first == again, "MIR differs between compiles: {}", first_diff(&first, &again));
        }
    });
}

/// The boxes of a closure's read-only `let mut` captures (G4 R49-4) must be
/// numbered in capture order, not HashSet order: `__lambda_0`'s parameters
/// swapped between compiles of this two-box fixture.
#[test]
fn capture_box_order_is_deterministic() {
    on_big_stack(|| {
        let path = repo().join("tests/zero_holes/r48_capture_loop_scalar_sum.kry");
        let config = mir_config(&path);
        let first = fingerprint(&compile_file(&path, &config));
        for _ in 0..9 {
            let again = fingerprint(&compile_file(&path, &config));
            assert!(first == again, "MIR differs between compiles: {}", first_diff(&first, &again));
        }
    });
}

/// Edits to an imported module (a parameter type, a struct field, a
/// capability annotation, a gated call) give, warm, exactly the MIR and
/// diagnostics of a cold compile.
#[test]
fn imported_module_edits_match_cold_compile() {
    on_big_stack(|| {
        let dir = temp_project("imported_edit");
        let main = dir.join("main.kry");
        let util = dir.join("util.kry");
        std::fs::write(
            &main,
            "use util::{f, P}\n\nfn main() {\n    let p: P = P { a: 2 }\n    println(to_string(f(p.a)))\n}\n",
        )
        .unwrap();
        let edits = [
            "struct P {\n    a: i64,\n}\n\nfn f(x: i64) -> i64 {\n    return x + 1\n}\n",
            "struct P {\n    a: i64,\n}\n\nfn f(x: str) -> i64 {\n    return len(x)\n}\n",
            "struct P {\n    a: str,\n}\n\nfn f(x: i64) -> i64 {\n    return x * 2\n}\n",
            "struct P {\n    a: i64,\n}\n\nfn f(x: i64) -> i64 {\n    return len(env_get(\"HOME\")) + x\n}\n",
            "struct P {\n    a: i64,\n}\n\n@capabilities(process)\nfn f(x: i64) -> i64 {\n    return x\n}\n",
            "struct P {\n    a: i64,\n}\n\nfn f(x: i64) -> i64 {\n    return x - 1\n}\n",
        ];
        let config = mir_config(&main);
        let mut session = CompileSession::new();
        for (i, text) in edits.iter().enumerate() {
            std::fs::write(&util, text).unwrap();
            let cold = fingerprint(&compile_file(&main, &config));
            let warm = fingerprint(&session.compile(&main, &config, None));
            assert!(cold == warm, "edit {i}: warm compile differs from cold: {}", first_diff(&cold, &warm));
            let cold_check = format!("{:?}", check_file_with_options_full(&main, false, CapabilityMode::Inferred).0);
            let warm_check = format!("{:?}", session.check(&main, CapabilityMode::Inferred).0);
            assert!(cold_check == warm_check, "edit {i}: warm check differs from cold:\n cold {cold_check}\n warm {warm_check}");
        }
    });
}

fn temp_project(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_session_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A long watch session must not grow: 50 edits that rename a function keep
/// the session at the modules the program imports.
#[test]
fn watch_session_evicts_deleted_functions() {
    let dir = temp_project("rename");
    let main = dir.join("main.kry");
    let util = dir.join("util.kry");
    let mut session = CompileSession::new();
    let mut sizes = Vec::new();
    for i in 0..50 {
        std::fs::write(&util, format!("fn f{i}() -> i64 {{\n    return {i}\n}}\n")).unwrap();
        std::fs::write(&main, format!("use util::{{f{i}}}\n\nfn main() {{\n    println(to_string(f{i}()))\n}}\n")).unwrap();
        let (diags, _) = session.check(&main, CapabilityMode::Inferred);
        assert!(diags.iter().all(|d| !d.is_error()), "edit {i}: {diags:?}");
        sizes.push(session.cached_modules());
    }
    assert!(sizes.iter().all(|s| *s == sizes[0]), "session grew across renames: {sizes:?}");
}

#[test]
fn session_evicts_modules_no_longer_imported() {
    let dir = temp_project("evict");
    let main = dir.join("main.kry");
    std::fs::write(dir.join("a.kry"), "fn one() -> i64 {\n    return 1\n}\n").unwrap();
    std::fs::write(dir.join("b.kry"), "fn two() -> i64 {\n    return 2\n}\n").unwrap();
    std::fs::write(&main, "use a::{one}\nuse b::{two}\n\nfn main() {\n    println(to_string(one() + two()))\n}\n").unwrap();
    let mut session = CompileSession::new();
    session.check(&main, CapabilityMode::Inferred);
    let with_b = session.cached_modules();

    std::fs::write(&main, "use a::{one}\n\nfn main() {\n    println(to_string(one()))\n}\n").unwrap();
    let (diags, _) = session.check(&main, CapabilityMode::Inferred);
    assert!(diags.iter().all(|d| !d.is_error()), "{diags:?}");
    assert_eq!(session.cached_modules(), with_b - 1, "b.kry is no longer imported and must be dropped");
}

/// An editor buffer is checked like the file would be: imports resolve, and
/// an unannotated `main` reading the environment is rejected as in `kryos check`.
#[test]
fn check_text_resolves_imports_of_an_unsaved_buffer() {
    let dir = temp_project("text");
    let main = dir.join("main.kry");
    std::fs::write(dir.join("a.kry"), "fn one() -> i64 {\n    return 1\n}\n").unwrap();
    let mut session = CompileSession::new();
    let buffer = "use a::{one}\nuse std::string::{repeat}\n\nfn main() {\n    println(repeat(to_string(one()), 2))\n}\n";
    let (diags, _) = session.check_text(buffer, &main, CapabilityMode::Inferred);
    assert!(diags.iter().all(|d| !d.is_error()), "{diags:?}");
    let (diags, _) = session.check_text("fn main() {\n    println(env_get(\"HOME\"))\n}\n", &main, CapabilityMode::Inferred);
    assert!(diags.iter().any(|d| d.code.as_deref() == Some("E0505")), "{diags:?}");
}

#[test]
fn session_reparses_only_changed_files() {
    let dir = std::env::temp_dir().join(format!("kryos_session_reparse_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.kry");
    let a = dir.join("a.kry");
    std::fs::write(&a, "fn one() -> i64 {\n    return 1\n}\n").unwrap();
    std::fs::write(dir.join("b.kry"), "fn two() -> i64 {\n    return 2\n}\n").unwrap();
    std::fs::write(
        &main,
        "use a::{one}\nuse b::{two}\nuse std::string::{repeat}\n\nfn main() {\n    println(repeat(to_string(one() + two()), 2))\n}\n",
    )
    .unwrap();

    let mut session = CompileSession::new();
    let (diags, _) = session.check(&main, CapabilityMode::Inferred);
    assert!(diags.iter().all(|d| !d.is_error()), "{diags:?}");
    let cold_parses = session.module_parses();
    assert!(cold_parses >= 3, "a, b and std::string must be parsed once: {cold_parses}");

    session.check(&main, CapabilityMode::Inferred);
    assert_eq!(session.module_parses(), cold_parses, "an unchanged import must not be re-parsed");

    std::fs::write(&a, "fn one() -> i64 {\n    return 10\n}\n").unwrap();
    let (diags, _) = session.check(&main, CapabilityMode::Inferred);
    assert!(diags.iter().all(|d| !d.is_error()), "{diags:?}");
    assert_eq!(session.module_parses(), cold_parses + 1, "only the edited module is re-parsed");

    std::fs::write(&a, "fn one() -> i64 {\n    return \"ten\"\n}\n").unwrap();
    let (diags, _) = session.check(&main, CapabilityMode::Inferred);
    assert!(diags.iter().any(|d| d.is_error()), "the edited module's new text must be checked");
}

/// A compile that panics must not leave the session's cache installed on the
/// thread (the next cold compile there would read it) nor lose it.
#[test]
fn panic_in_warm_compile_leaves_no_cache_installed() {
    let dir = temp_project("panic_guard");
    let main = dir.join("main.kry");
    std::fs::write(dir.join("a.kry"), "fn one() -> i64 {\n    return 1\n}\n").unwrap();
    std::fs::write(&main, "use a::{one}\n\nfn main() {\n    println(to_string(one()))\n}\n").unwrap();
    let mut session = CompileSession::new();
    session.check(&main, CapabilityMode::Inferred);
    let held = session.cached_modules();
    assert!(held >= 1);

    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        session.run_warm(|| panic!("compile panicked"));
    }));
    assert!(caught.is_err());
    let (leftover, _) = kryos_driver::resolve::take_parse_cache();
    assert!(leftover.is_empty(), "the panicking compile left {} cached modules installed", leftover.len());
    assert_eq!(session.cached_modules(), held, "the session must get its cache back after a panic");
}

/// P6b M3: a compile that panics drops the lowering cache (it may be half
/// done) but not the session's lowering counters.
#[test]
fn panic_in_warm_compile_keeps_lowering_stats() {
    on_big_stack(|| {
        let dir = temp_project("panic_stats");
        let main = dir.join("main.kry");
        std::fs::write(&main, "fn main() {\n    println(\"hi\")\n}\n").unwrap();
        let mut session = CompileSession::new();
        let r = session.compile(&main, &mir_config(&main), None);
        assert!(r.success, "{:?}", r.diagnostics);
        let before = session.lowering_stats();
        assert!(before.0 + before.1 > 0, "the first compile lowered something");

        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            session.run_warm(|| panic!("compile panicked"));
        }));
        assert!(caught.is_err());
        assert_eq!(session.lowering_stats(), before, "a panicking compile reset the lowering counters");
    });
}

/// v1.6 E3: a root that fails to lex or parse reads no module, which says
/// nothing about what the program imports: the session keeps its modules.
#[test]
fn root_parse_error_keeps_the_sessions_modules() {
    let dir = temp_project("root_parse_error");
    let main = dir.join("main.kry");
    std::fs::write(dir.join("a.kry"), "fn one() -> i64 {\n    return 1\n}\n").unwrap();
    let good = "use a::{one}\nuse std::string::{repeat}\n\nfn main() {\n    println(repeat(to_string(one()), 2))\n}\n";
    std::fs::write(&main, good).unwrap();
    let mut session = CompileSession::new();
    session.check(&main, CapabilityMode::Inferred);
    let (held, parses) = (session.cached_modules(), session.module_parses());
    assert!(held > 0);

    for broken in ["use a::{one}\n\nfn main( {\n", "fn main() {\n    let s = \"unterminated\n}\n"] {
        std::fs::write(&main, broken).unwrap();
        let (diags, _) = session.check(&main, CapabilityMode::Inferred);
        assert!(diags.iter().any(|d| d.is_error()), "{broken:?} must fail");
        assert_eq!(session.cached_modules(), held, "{broken:?} evicted the session");
    }
    std::fs::write(&main, good).unwrap();
    session.check(&main, CapabilityMode::Inferred);
    assert_eq!(session.module_parses(), parses, "fixing the root re-parsed modules");
}

/// v1.6 E4: `check` of a project records what every file read, not only the
/// last file's imports (`kryos check --watch <dir>` watches that set).
#[test]
fn check_project_records_every_files_imports() {
    let dir = temp_project("project_reads");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(dir.join("kryos.toml"), "[package]\nname = \"p\"\nversion = \"0.1.0\"\n").unwrap();
    std::fs::write(src.join("ua.kry"), "fn a1() -> i64 {\n    return 1\n}\n").unwrap();
    std::fs::write(src.join("ub.kry"), "fn b1() -> i64 {\n    return 2\n}\n").unwrap();
    std::fs::write(src.join("main.kry"), "use ua::{a1}\n\nfn main() {\n    println(to_string(a1()))\n}\n").unwrap();
    std::fs::write(src.join("other.kry"), "use ub::{b1}\n\nfn helper() -> i64 {\n    return b1()\n}\n").unwrap();
    kryos_driver::check_project_with_options(&dir, CapabilityMode::Permissive);
    let read: Vec<String> = kryos_driver::resolve::read_source_paths()
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    for m in ["ua.kry", "ub.kry"] {
        assert!(read.iter().any(|r| r == m), "{m} missing from {read:?}");
    }
}

/// A cached module is keyed by its whole text, not a hash of it: a reused AST
/// always comes from exactly the text on disk.
#[test]
fn parse_cache_keys_on_the_full_text() {
    let dir = temp_project("full_text_key");
    let main = dir.join("main.kry");
    let a = dir.join("a.kry");
    let text = "fn one() -> i64 {\n    return 1\n}\n";
    std::fs::write(&a, text).unwrap();
    std::fs::write(&main, "use a::{one}\n\nfn main() {\n    println(to_string(one()))\n}\n").unwrap();
    kryos_driver::resolve::install_parse_cache(Default::default());
    check_file_with_options_full(&main, false, CapabilityMode::Inferred);
    let (cache, _) = kryos_driver::resolve::take_parse_cache();
    let canon = std::fs::canonicalize(&a).unwrap();
    let (key, _) = cache.get(&canon).expect("a.kry cached");
    assert_eq!(key.as_ref(), text);
}
