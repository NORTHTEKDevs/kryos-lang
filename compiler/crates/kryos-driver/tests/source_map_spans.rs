//! v1.6 D1: the source map an entry point returns holds every file its
//! diagnostics point into, imported modules and every project file included.

use std::path::{Path, PathBuf};

use kryos_driver::CapabilityMode;
use kryos_errors::{Diagnostic, SourceMap};

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kryos_smspans_{}_{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The file name and 1-based line of the one error's primary span.
fn located(diags: &[Diagnostic], sm: &SourceMap) -> (String, u32) {
    let errs: Vec<_> = diags.iter().filter(|d| d.is_error()).collect();
    assert_eq!(errs.len(), 1, "{diags:#?}");
    let span = errs[0].labels.iter().find(|l| l.is_primary).expect("primary label").span;
    let file = sm.get_file(span.file_id).unwrap_or_else(|| panic!("file {} not in the map", span.file_id));
    let name = Path::new(&file.name).file_name().unwrap().to_string_lossy().to_string();
    (name, sm.offset_to_line_col(span.file_id, span.start).0)
}

const UTIL: &str = "pub fn f() -> i64 {\n    return 1\n}\n\npub fn g() -> i64 {\n    return no_such_name\n}\n";
const MAIN: &str = "use util::{f, g}\n\nfn main() {\n    println(to_string(f() + g()))\n}\n";

#[test]
fn an_error_in_an_imported_module_is_located_in_that_module() {
    let d = dir("module");
    std::fs::write(d.join("util.kry"), UTIL).unwrap();
    let main = d.join("main.kry");
    std::fs::write(&main, MAIN).unwrap();

    let (diags, sm) = kryos_driver::check_file_with_options_full(&main, false, CapabilityMode::Permissive);
    assert_eq!(located(&diags, &sm), ("util.kry".to_string(), 6));

    let text = std::fs::read_to_string(&main).unwrap();
    let (diags, sm) = kryos_driver::check_text_with_options_full(&text, &main, false, CapabilityMode::Permissive);
    assert_eq!(located(&diags, &sm), ("util.kry".to_string(), 6));

    let config = kryos_driver::BuildConfig {
        input: main.to_string_lossy().to_string(),
        output: None,
        mode: kryos_driver::BuildMode::Debug,
        output_type: kryos_driver::OutputType::Mir,
        target: None,
        capabilities: Vec::new(),
        verbose: false,
        skip_ownership: false,
        lto: false,
        debug_info: false,
        use_cache: false,
        split_async_awaits: true,
        strict_capabilities: false,
        capability_mode: CapabilityMode::Permissive,
    };
    let r = kryos_driver::compile_file(&main, &config);
    assert_eq!(located(&r.diagnostics, &r.source_map), ("util.kry".to_string(), 6));
}

#[test]
fn check_project_locates_an_error_in_its_second_file() {
    let d = dir("project");
    std::fs::create_dir_all(d.join("src")).unwrap();
    std::fs::write(d.join("kryos.toml"), "[package]\nname = \"p\"\nversion = \"0.1.0\"\n").unwrap();
    std::fs::write(d.join("src").join("a.kry"), "fn main() {\n    println(\"a\")\n}\n").unwrap();
    std::fs::write(d.join("src").join("b.kry"), "fn helper() -> i64 {\n    return 1\n}\n\nfn other() -> i64 {\n    return missing_b\n}\n").unwrap();

    let (diags, sm) = kryos_driver::check_project_with_options(&d, CapabilityMode::Permissive);
    assert_eq!(located(&diags, &sm), ("b.kry".to_string(), 6));
    let json = kryos_errors::diagnostic_json(diags.iter().find(|d| d.is_error()).unwrap(), &sm);
    assert!(json["span"]["file"].as_str().is_some_and(|f| f.ends_with("b.kry")), "{json}");
}

#[test]
fn renumber_moves_labels_and_fix_spans_of_one_file_only() {
    let mut d = Diagnostic::error("x")
        .with_label(kryos_errors::Span::new(0, 1, 2), "a")
        .with_label(kryos_errors::Span::new(1 << 20, 3, 4), "b");
    d.renumber_file(0, 2);
    assert_eq!(d.labels[0].span.file_id, 2);
    assert_eq!(d.labels[1].span.file_id, 1 << 20);
}
