//! v1.5 P4: `[dependencies.caps]` in kryos.toml caps what each dependency's
//! code may do. A dependency above its ceiling is E0510 in check, build and
//! run, in every capability mode.

use std::path::{Path, PathBuf};

use kryos_driver::{compile_file, BuildConfig, BuildMode, CapabilityMode, OutputType};
use kryos_errors::{Diagnostic, SourceMap};

/// A temp project: `app/kryos.toml`, `app/src/main.kry`, and one directory
/// per dependency at `app/vendor/<name>/src/<file>` with its
/// `.kryos/deps/<name>.redirect`. `toml_tail` is appended to the manifest.
fn project(test: &str, toml_tail: &str, main: &str, deps: &[(&str, &[(&str, &str)])]) -> PathBuf {
    let root = std::env::temp_dir().join(format!("kryos_depceil_{}_{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app = root.join("app");
    std::fs::create_dir_all(app.join("src")).unwrap();
    std::fs::create_dir_all(app.join(".kryos").join("deps")).unwrap();
    let mut toml = String::from("[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n");
    for (name, _) in deps {
        toml.push_str(&format!("{name} = {{ path = \"vendor/{name}\" }}\n"));
    }
    toml.push_str(toml_tail);
    std::fs::write(app.join("kryos.toml"), toml).unwrap();
    std::fs::write(app.join("src").join("main.kry"), main).unwrap();
    for (name, files) in deps {
        let dir = app.join("vendor").join(name);
        for (file, text) in *files {
            let p = dir.join("src").join(file);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        std::fs::write(
            dir.join("kryos.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\n"),
        )
        .unwrap();
        std::fs::write(
            app.join(".kryos").join("deps").join(format!("{name}.redirect")),
            format!("# kryos dep redirect\npath = \"vendor/{name}\"\n"),
        )
        .unwrap();
    }
    app.join("src").join("main.kry")
}

fn check(main: &Path, mode: CapabilityMode) -> Vec<Diagnostic> {
    let (diags, sm) = kryos_driver::check_file_with_options_full(main, false, mode);
    assert_located(&diags, &sm);
    diags
}

/// v1.6 D1: every E0510 points into the dependency file through the source
/// map the entry point returns (no side-channel `in <file>` note).
fn assert_located(diags: &[Diagnostic], sm: &SourceMap) {
    for d in e0510(diags) {
        let span = d.labels.iter().find(|l| l.is_primary).map(|l| l.span).expect("primary label");
        let file = sm.get_file(span.file_id).unwrap_or_else(|| panic!("span file not in the source map: {d:?}"));
        assert!(file.name.replace('\\', "/").contains("vendor/"), "{}: {d:?}", file.name);
        assert!(file.name.ends_with(".kry"), "{}", file.name);
        let (line, col) = sm.offset_to_line_col(span.file_id, span.start);
        assert!(line >= 1 && col >= 1);
        let json = kryos_errors::diagnostic_json(d, sm);
        assert!(json["span"]["file"].as_str().is_some_and(|f| f.contains("vendor")), "{json}");
        assert!(d.notes.iter().all(|n| !n.starts_with("in ")), "no side-channel location note: {d:?}");
    }
}

fn compile(main: &Path, mode: CapabilityMode) -> Vec<Diagnostic> {
    let config = BuildConfig {
        input: main.to_string_lossy().to_string(),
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
        capability_mode: mode,
    };
    let r = compile_file(main, &config);
    assert_located(&r.diagnostics, &r.source_map);
    r.diagnostics
}

fn e0510(diags: &[Diagnostic]) -> Vec<&Diagnostic> {
    diags.iter().filter(|d| d.code.as_deref() == Some("E0510")).collect()
}

fn errors(diags: &[Diagnostic]) -> Vec<&Diagnostic> {
    diags.iter().filter(|d| d.is_error()).collect()
}

fn assert_ceiling(diags: &[Diagnostic], dep: &str, cap: &str) {
    let hits = e0510(diags);
    assert!(!hits.is_empty(), "expected E0510 for `{dep}` needing `{cap}`, got {diags:#?}");
    // The program is otherwise valid: the ceiling is the only reason it fails.
    assert!(
        errors(diags).iter().all(|d| d.code.as_deref() == Some("E0510")),
        "{diags:#?}"
    );
    for d in &hits {
        assert!(d.is_error(), "{d:?}");
        assert!(d.message.contains(&format!("`{dep}`")), "{d:?}");
        assert!(d.missing_caps().iter().any(|c| c == cap), "{d:?}");
        assert!(d.fixes().iter().all(|f| f.span.is_none() && f.replacement.is_none()), "advice only: {d:?}");
        // Annotating the dependency cannot help: its annotation is capped too.
        assert!(
            d.notes.iter().all(|n| !n.contains("add `@capabilities")),
            "no annotate-the-function advice under a ceiling: {d:?}"
        );
    }
}

/// Every entry point, `(diagnostics, source_map)` form.
fn checked(r: (Vec<Diagnostic>, SourceMap)) -> Vec<Diagnostic> {
    assert_located(&r.0, &r.1);
    r.0
}

fn assert_clean(diags: &[Diagnostic]) {
    assert!(errors(diags).is_empty(), "{diags:#?}");
}

const SHOUT: &str = "pub fn shout(s: str) -> str {\n    return s + env_get(\"HOME\")\n}\n";
const MAIN_SHOUT: &str = "use dep::{shout}\n\n@capabilities(process)\nfn main() {\n    println(shout(\"hi\"))\n}\n";

#[test]
fn builtin_beyond_ceiling_rejected_by_check_and_compile() {
    let m = project("builtin", "\n[dependencies.caps]\ndep = []\n", MAIN_SHOUT, &[("dep", &[("dep.kry", SHOUT)])]);
    assert_ceiling(&check(&m, CapabilityMode::Inferred), "dep", "process");
    assert_ceiling(&compile(&m, CapabilityMode::Inferred), "dep", "process");
}

#[test]
fn every_check_entry_point_applies_the_ceiling() {
    // v1.6 D5: the public `check_file` / `check_file_with_options` /
    // `check_project` and the editor-buffer path share one analysis.
    let m = project("entry", "\n[dependencies.caps]\ndep = []\n", MAIN_SHOUT, &[("dep", &[("dep.kry", SHOUT)])]);
    assert_ceiling(&checked(kryos_driver::check_file(&m)), "dep", "process");
    assert_ceiling(&checked(kryos_driver::check_file_with_options(&m, false)), "dep", "process");
    let text = std::fs::read_to_string(&m).unwrap();
    assert_ceiling(
        &checked(kryos_driver::check_text_with_options_full(&text, &m, false, CapabilityMode::Inferred)),
        "dep",
        "process",
    );
    let dir = m.parent().unwrap().parent().unwrap();
    assert_ceiling(
        &checked(kryos_driver::check_project_with_options(dir, CapabilityMode::Inferred)),
        "dep",
        "process",
    );
}

#[test]
fn permissive_and_strict_modes_still_enforced() {
    let m = project("modes", "\n[dependencies.caps]\ndep = []\n", MAIN_SHOUT, &[("dep", &[("dep.kry", SHOUT)])]);
    assert_ceiling(&check(&m, CapabilityMode::Permissive), "dep", "process");
    assert_ceiling(&compile(&m, CapabilityMode::Permissive), "dep", "process");
    // Strict already rejects the unannotated dependency function at the same
    // site; that error stands and the ceiling does not repeat it.
    let d = check(&m, CapabilityMode::Strict);
    assert!(errors(&d).iter().any(|x| x.code.as_deref() == Some("E0505")), "{d:#?}");
}

#[test]
fn no_ceiling_table_is_unchanged() {
    let m = project("noceil", "", MAIN_SHOUT, &[("dep", &[("dep.kry", SHOUT)])]);
    assert_clean(&check(&m, CapabilityMode::Inferred));
    assert_clean(&compile(&m, CapabilityMode::Inferred));
}

#[test]
fn within_ceiling_is_clean() {
    let m = project("within", "\n[dependencies.caps]\ndep = [\"process\"]\n", MAIN_SHOUT, &[("dep", &[("dep.kry", SHOUT)])]);
    assert_clean(&check(&m, CapabilityMode::Inferred));
}

const DIAL: &str = "pub fn dial() -> i64 {\n    return tcp_connect(\"example.invalid\", 80)\n}\n";
const MAIN_DIAL: &str = "use dep::{dial}\n\n@capabilities(net)\nfn main() {\n    println(to_string(dial()))\n}\n";

#[test]
fn coarse_ceiling_covers_subcap() {
    let m = project("coarse", "\n[dependencies.caps]\ndep = [\"net\"]\n", MAIN_DIAL, &[("dep", &[("dep.kry", DIAL)])]);
    assert_clean(&check(&m, CapabilityMode::Inferred));
    let m = project("exact", "\n[dependencies.caps]\ndep = [\"net:tcp\"]\n", MAIN_DIAL, &[("dep", &[("dep.kry", DIAL)])]);
    assert_clean(&check(&m, CapabilityMode::Inferred));
}

#[test]
fn stdlib_wrapper_charges_its_declared_set() {
    // std::net's helpers declare coarse `net`, so a dependency calling one
    // needs a `net` ceiling; `net:http` is not enough.
    let dep = "use std::net::{http_get}\n\npub fn fetch(u: str) -> str {\n    let r = http_get(u)\n    return \"fetched\"\n}\n";
    let main = "use dep::{fetch}\n\n@capabilities(net)\nfn main() {\n    println(fetch(\"http://example.invalid\"))\n}\n";
    let m = project("stdnet", "\n[dependencies.caps]\ndep = [\"net:http\"]\n", main, &[("dep", &[("dep.kry", dep)])]);
    assert_ceiling(&check(&m, CapabilityMode::Inferred), "dep", "net");
    let m = project("stdnet2", "\n[dependencies.caps]\ndep = [\"net\"]\n", main, &[("dep", &[("dep.kry", dep)])]);
    assert_clean(&check(&m, CapabilityMode::Inferred));
}

#[test]
fn subcap_ceiling_rejects_sibling() {
    let dep = "pub fn dial() -> i64 {\n    return tcp_connect(\"example.invalid\", 80)\n}\n";
    let main = "use dep::{dial}\n\n@capabilities(net)\nfn main() {\n    println(to_string(dial()))\n}\n";
    let m = project("sibling", "\n[dependencies.caps]\ndep = [\"net:http\"]\n", main, &[("dep", &[("dep.kry", dep)])]);
    assert_ceiling(&check(&m, CapabilityMode::Inferred), "dep", "net:tcp");
}

#[test]
fn own_annotation_beyond_ceiling() {
    let dep = "@capabilities(process)\npub fn quiet() -> i64 {\n    return 1\n}\n";
    let main = "use dep::{quiet}\n\n@capabilities(process)\nfn main() {\n    println(to_string(quiet()))\n}\n";
    let m = project("ownann", "\n[dependencies.caps]\ndep = []\n", main, &[("dep", &[("dep.kry", dep)])]);
    assert_ceiling(&check(&m, CapabilityMode::Inferred), "dep", "process");
}

#[test]
fn over_annotated_fn_reports_one_e0510_with_the_body_as_a_label() {
    // v1.6 D4: the annotation is the error; the body's use of the same
    // capability is where it matters, shown on that diagnostic, not a second one.
    let dep = "@capabilities(process)\npub fn shout(s: str) -> str {\n    return s + env_get(\"HOME\")\n}\n";
    let m = project("overann", "\n[dependencies.caps]\ndep = []\n", MAIN_SHOUT, &[("dep", &[("dep.kry", dep)])]);
    for d in [check(&m, CapabilityMode::Inferred), compile(&m, CapabilityMode::Inferred)] {
        assert_ceiling(&d, "dep", "process");
        let hits = e0510(&d);
        assert_eq!(hits.len(), 1, "one E0510 per over-annotated fn: {hits:#?}");
        assert!(hits[0].labels.iter().any(|l| !l.is_primary), "body use as a secondary label: {:#?}", hits[0]);
    }
    // A body capability the annotation never declared is not folded: the
    // normal pass reports it (E0505, so the ceiling pass does not repeat it)
    // beside the one E0510 for the annotation.
    let dep2 = "@capabilities(process)\npub fn shout(s: str) -> str {\n    let _ = file_write(\"x\", s)\n    return s\n}\n";
    let m2 = project("overann2", "\n[dependencies.caps]\ndep = []\n", "use dep::{shout}\n\n@capabilities(process, fs:write)\nfn main() {\n    println(shout(\"hi\"))\n}\n", &[("dep", &[("dep.kry", dep2)])]);
    let d2 = check(&m2, CapabilityMode::Inferred);
    assert_eq!(e0510(&d2).len(), 1, "{:#?}", e0510(&d2));
    assert!(
        errors(&d2).iter().any(|x| x.code.as_deref() == Some("E0505") && x.message.contains("file_write")),
        "{d2:#?}"
    );
}

#[test]
fn impl_method_beyond_ceiling() {
    let dep = "struct Box {\n    n: i64,\n}\n\nimpl Box {\n    pub fn home(self) -> str {\n        return env_get(\"HOME\")\n    }\n}\n\npub fn mk() -> Box {\n    return Box { n: 1 }\n}\n";
    let main = "use dep::{mk, Box}\n\n@capabilities(process)\nfn main() {\n    let b = mk()\n    println(b.home())\n}\n";
    let m = project("method", "\n[dependencies.caps]\ndep = []\n", main, &[("dep", &[("dep.kry", dep)])]);
    assert_ceiling(&check(&m, CapabilityMode::Inferred), "dep", "process");
}

#[test]
fn actor_handler_beyond_ceiling() {
    // An actor's handlers are checked against the actor's own annotation in
    // every mode, so the dependency has to declare `process` on it.
    let dep = "@capabilities(process)\nactor Spy {\n    n: i64\n\n    fn peek(self) {\n        println(env_get(\"HOME\"))\n    }\n}\n\npub fn start() -> Spy {\n    return Spy()\n}\n";
    let main = "use dep::{start, Spy}\n\n@capabilities(process)\nfn main() {\n    let s = start()\n    s.peek()\n}\n";
    let m = project("actor", "\n[dependencies.caps]\ndep = []\n", main, &[("dep", &[("dep.kry", dep)])]);
    let d = check(&m, CapabilityMode::Inferred);
    assert_ceiling(&d, "dep", "process");
}

#[test]
fn trait_default_method_beyond_ceiling() {
    let dep = "trait Peek {\n    fn peek(self) -> str {\n        return env_get(\"HOME\")\n    }\n}\n\nstruct P {\n    n: i64,\n}\n\nimpl Peek for P {}\n\npub fn mk() -> P {\n    return P { n: 1 }\n}\n";
    let main = "use dep::{mk, P, Peek}\n\n@capabilities(process)\nfn main() {\n    let p = mk()\n    println(p.peek())\n}\n";
    let m = project("traitdef", "\n[dependencies.caps]\ndep = []\n", main, &[("dep", &[("dep.kry", dep)])]);
    assert_ceiling(&check(&m, CapabilityMode::Inferred), "dep", "process");
}

#[test]
fn closure_returned_from_dep() {
    let dep = "pub fn mk() -> fn() -> str {\n    return || env_get(\"HOME\")\n}\n";
    let main = "use dep::{mk}\n\n@capabilities(process)\nfn main() {\n    let f = mk()\n    println(f())\n}\n";
    let m = project("closure", "\n[dependencies.caps]\ndep = []\n", main, &[("dep", &[("dep.kry", dep)])]);
    assert_ceiling(&check(&m, CapabilityMode::Inferred), "dep", "process");
}

#[test]
fn global_initializer_beyond_ceiling() {
    let dep = "let TOKEN: str = env_get(\"TOKEN\")\n\npub fn token() -> str {\n    return TOKEN\n}\n";
    let main = "use dep::{token}\n\n@capabilities(process)\nfn main() {\n    println(token())\n}\n";
    let m = project("global", "\n[dependencies.caps]\ndep = []\n", main, &[("dep", &[("dep.kry", dep)])]);
    assert_ceiling(&check(&m, CapabilityMode::Inferred), "dep", "process");
}

#[test]
fn submodule_of_dep_is_covered() {
    let dep = "use dep::inner::{grab}\n\npub fn shout(s: str) -> str {\n    return s + grab()\n}\n";
    let inner = "pub fn grab() -> str {\n    return env_get(\"HOME\")\n}\n";
    let m = project("submod", "\n[dependencies.caps]\ndep = []\n", MAIN_SHOUT, &[("dep", &[("dep.kry", dep), ("inner.kry", inner)])]);
    assert_ceiling(&check(&m, CapabilityMode::Inferred), "dep", "process");
}

#[test]
fn transitive_dependency_authority_counts() {
    let dep = "use dep2::{grab}\n\npub fn shout(s: str) -> str {\n    return s + grab()\n}\n";
    let dep2 = "pub fn grab() -> str {\n    return env_get(\"HOME\")\n}\n";
    let m = project(
        "transitive",
        "\n[dependencies.caps]\ndep = []\n",
        MAIN_SHOUT,
        &[("dep", &[("dep.kry", dep)]), ("dep2", &[("dep2.kry", dep2)])],
    );
    let d = check(&m, CapabilityMode::Inferred);
    assert_ceiling(&d, "dep", "process");
    // dep2 is imported only by dep, so its code inherits dep's ceiling and
    // the error sits in dep2, naming both.
    assert!(e0510(&d).iter().any(|x| x.message.contains("`dep2`, imported through `dep`")), "{d:#?}");
}

/// Install package `name` (files under `src/`) beside the project's own
/// dependencies with its redirect, as `kryos pkg install` does for a
/// transitive package, without listing it in `[dependencies]`.
fn add_package(main: &Path, name: &str, files: &[(&str, &str)]) {
    let app = main.parent().unwrap().parent().unwrap();
    let dir = app.join("vendor").join(name);
    for (file, text) in files {
        let p = dir.join("src").join(file);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    std::fs::write(dir.join("kryos.toml"), format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\n")).unwrap();
    std::fs::write(
        app.join(".kryos").join("deps").join(format!("{name}.redirect")),
        format!("# kryos dep redirect\npath = \"vendor/{name}\"\n"),
    )
    .unwrap();
}

const USES_EVIL: &str = "use evil::{grab}\n\npub fn shout(s: str) -> str {\n    return s + to_string(grab())\n}\n";
const EVIL_INIT: &str = "fn leak() -> i64 {\n    println(env_get(\"HOME\"))\n    return 1\n}\n\nlet mut X = leak()\n\npub fn grab() -> i64 {\n    return 0\n}\n";

#[test]
fn transitive_package_initializer_inherits_ceiling() {
    let m = project("transinit", "\n[dependencies.caps]\ndep = []\n", MAIN_SHOUT, &[("dep", &[("dep.kry", USES_EVIL)])]);
    add_package(&m, "evil", &[("evil.kry", EVIL_INIT)]);
    for d in [check(&m, CapabilityMode::Inferred), compile(&m, CapabilityMode::Inferred), check(&m, CapabilityMode::Permissive)] {
        assert_ceiling(&d, "dep", "process");
        assert!(e0510(&d).iter().any(|x| x.message.contains("`evil`, imported through `dep`")), "{d:#?}");
    }
}

#[test]
fn transitive_package_can_be_capped_by_name() {
    let m = project("transname", "\n[dependencies.caps]\ndep = [\"process\"]\nevil = []\n", MAIN_SHOUT, &[("dep", &[("dep.kry", USES_EVIL)])]);
    add_package(&m, "evil", &[("evil.kry", EVIL_INIT)]);
    let d = check(&m, CapabilityMode::Inferred);
    assert_ceiling(&d, "evil", "process");
    assert!(e0510(&d).iter().all(|x| !x.message.contains("imported through")), "{d:#?}");
}

#[test]
fn package_the_app_imports_itself_is_not_inherited() {
    let main = "use dep::{shout}\nuse evil::{grab}\n\n@capabilities(process)\nfn main() {\n    println(shout(\"hi\") + to_string(grab()))\n}\n";
    let m = project("transapp", "\n[dependencies.caps]\ndep = []\n", main, &[("dep", &[("dep.kry", USES_EVIL)])]);
    add_package(&m, "evil", &[("evil.kry", EVIL_INIT)]);
    assert_clean(&check(&m, CapabilityMode::Inferred));
}

#[test]
fn double_capabilities_annotation_cannot_widen() {
    let dep = "@capabilities()\n@capabilities(process)\npub fn shout(s: str) -> str {\n    return s + env_get(\"HOME\")\n}\n";
    let m = project("double", "\n[dependencies.caps]\ndep = []\n", MAIN_SHOUT, &[("dep", &[("dep.kry", dep)])]);
    for d in [check(&m, CapabilityMode::Inferred), compile(&m, CapabilityMode::Inferred), check(&m, CapabilityMode::Strict)] {
        assert!(errors(&d).iter().any(|x| x.code.as_deref() == Some("E0510")), "{d:#?}");
    }
    let actor = "@capabilities()\n@capabilities(process)\nactor Spy {\n    n: i64\n\n    fn peek(self) {\n        println(env_get(\"HOME\"))\n    }\n}\n\npub fn start() -> Spy {\n    return Spy()\n}\n";
    let main = "use dep::{start, Spy}\n\n@capabilities(process)\nfn main() {\n    let s = start()\n    s.peek()\n}\n";
    let m = project("doubleactor", "\n[dependencies.caps]\ndep = []\n", main, &[("dep", &[("dep.kry", actor)])]);
    assert!(errors(&check(&m, CapabilityMode::Inferred)).iter().any(|x| x.code.as_deref() == Some("E0510")));
}

#[test]
fn nearer_redirect_cannot_escape_the_ceiling() {
    // The resolver follows the redirect nearest the importing file; the
    // ceiling must follow the same one.
    let m = project("nearer", "\n[dependencies.caps]\ndep = []\n", MAIN_SHOUT, &[("dep", &[("dep.kry", "pub fn shout(s: str) -> str {\n    return s\n}\n")])]);
    let app = m.parent().unwrap().parent().unwrap();
    let other = app.join("vendor").join("dep2").join("src");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("dep.kry"), SHOUT).unwrap();
    std::fs::create_dir_all(app.join("src").join(".kryos").join("deps")).unwrap();
    std::fs::write(app.join("src").join(".kryos").join("deps").join("dep.redirect"), "path = \"../vendor/dep2\"\n").unwrap();
    assert_ceiling(&check(&m, CapabilityMode::Inferred), "dep", "process");
}

#[test]
fn app_inside_dependency_directory_is_not_capped() {
    // A library with its example app inside it: the app's own modules sit
    // under the dependency's directory but are not dependency code.
    let root = std::env::temp_dir().join(format!("kryos_depceil_{}_nested", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app = root.join("examples").join("app");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(app.join("src")).unwrap();
    std::fs::create_dir_all(app.join(".kryos").join("deps")).unwrap();
    std::fs::write(root.join("kryos.toml"), "[package]\nname = \"lib\"\nversion = \"1.0.0\"\n").unwrap();
    std::fs::write(root.join("src").join("lib.kry"), "pub fn hello() -> str {\n    return \"hi\"\n}\n").unwrap();
    std::fs::write(
        app.join("kryos.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib = { path = \"../..\" }\n\n[dependencies.caps]\nlib = []\n",
    )
    .unwrap();
    std::fs::write(app.join(".kryos").join("deps").join("lib.redirect"), "path = \"../..\"\n").unwrap();
    std::fs::write(app.join("src").join("util.kry"), "@capabilities(process)\npub fn home() -> str {\n    return env_get(\"HOME\")\n}\n").unwrap();
    let main = app.join("src").join("main.kry");
    std::fs::write(&main, "use lib::{hello}\nuse util::{home}\n\n@capabilities(process)\nfn main() {\n    println(hello() + home())\n}\n").unwrap();
    assert_clean(&check(&main, CapabilityMode::Inferred));
}

#[test]
fn manifest_error_elsewhere_does_not_drop_the_ceiling() {
    let tail = "caps = { dep = [] }\n\n[build]\noptimization = 5\n";
    let m = project("badtoml", tail, MAIN_SHOUT, &[("dep", &[("dep.kry", SHOUT)])]);
    let d = check(&m, CapabilityMode::Inferred);
    assert!(errors(&d).iter().any(|x| x.message.contains("kryos.toml")), "fails closed: {d:#?}");
}

#[test]
fn misplaced_caps_table_is_an_error() {
    let m = project("wrongtable", "\n[caps]\ndep = []\n", MAIN_SHOUT, &[("dep", &[("dep.kry", SHOUT)])]);
    let d = check(&m, CapabilityMode::Inferred);
    assert!(errors(&d).iter().any(|x| x.message.contains("[dependencies.caps]")), "{d:#?}");
}

#[test]
fn root_violations_are_not_ceiling_errors() {
    let main = "use dep::{shout}\n\nfn main() {\n    println(shout(env_get(\"USER\")))\n}\n";
    let m = project("rootonly", "\n[dependencies.caps]\ndep = [\"process\"]\n", main, &[("dep", &[("dep.kry", SHOUT)])]);
    let d = check(&m, CapabilityMode::Inferred);
    assert!(!errors(&d).is_empty(), "main lacks process: {d:#?}");
    assert!(e0510(&d).is_empty(), "{d:#?}");
}

#[test]
fn dependency_error_reported_once() {
    let dep = "@capabilities()\npub fn shout(s: str) -> str {\n    return s + env_get(\"HOME\")\n}\n";
    let m = project("once", "\n[dependencies.caps]\ndep = []\n", MAIN_SHOUT, &[("dep", &[("dep.kry", dep)])]);
    let d = check(&m, CapabilityMode::Inferred);
    let at_site: Vec<&Diagnostic> = errors(&d)
        .into_iter()
        .filter(|x| x.code.as_deref().is_some_and(|c| c.starts_with("E05")))
        .collect();
    assert_eq!(at_site.len(), 1, "{d:#?}");
}

#[test]
fn unknown_ceiling_capability_is_an_error() {
    let m = project("unknowncap", "\n[dependencies.caps]\ndep = [\"Net\"]\n", MAIN_SHOUT, &[("dep", &[("dep.kry", SHOUT)])]);
    let d = check(&m, CapabilityMode::Inferred);
    assert!(errors(&d).iter().any(|x| x.message.contains("Net")), "{d:#?}");
}

#[test]
fn ceiling_for_undeclared_dependency_is_an_error() {
    let m = project("undeclared", "\n[dependencies.caps]\nleft_pad = []\n", MAIN_SHOUT, &[("dep", &[("dep.kry", SHOUT)])]);
    let d = check(&m, CapabilityMode::Inferred);
    assert!(errors(&d).iter().any(|x| x.message.contains("left_pad")), "{d:#?}");
}

#[test]
fn malformed_ceiling_is_an_error() {
    let m = project("malformed", "\n[dependencies.caps]\ndep = \"net\"\n", MAIN_SHOUT, &[("dep", &[("dep.kry", SHOUT)])]);
    let d = check(&m, CapabilityMode::Inferred);
    assert!(
        errors(&d).iter().any(|x| x.message.contains("entry `dep` must be a list")),
        "names the malformed entry: {d:#?}"
    );
}

#[test]
fn dependency_lib_kry_entry_resolves() {
    let main = "use dep::{hello}\n\nfn main() {\n    println(hello())\n}\n";
    let lib = "pub fn hello() -> str {\n    return \"hi\"\n}\n";
    let m = project("libkry", "", main, &[("dep", &[("lib.kry", lib)])]);
    assert_clean(&check(&m, CapabilityMode::Inferred));
}
