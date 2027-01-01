//! v1.6 P2: `--dump-cap-types` lists the user's functions, never the
//! contract ghosts. Its own test binary: the report is process-wide.

use kryos_driver::CapabilityMode;

const MAIN: &str = "\nfn main() {\n    println(to_string(f(1)))\n}\n";

#[test]
fn dump_cap_types_hides_ghosts() {
    kryos_driver::request_cap_type_report();
    let path = std::env::temp_dir().join(format!("kryos_contracts_dump_{}.kry", std::process::id()));
    std::fs::write(&path, format!("@requires(a > 0)\n@ensures(result > 0)\nfn f(a: i64) -> i64 {{\n    return a\n}}\n{MAIN}")).unwrap();
    let (diags, _) = kryos_driver::check_file_with_options_full(&path, false, CapabilityMode::Inferred);
    let errs: Vec<String> = diags.iter().filter(|d| d.is_error()).map(|d| d.message.clone()).collect();
    let lines = kryos_driver::take_cap_type_report();
    assert_eq!(errs, Vec::<String>::new());
    assert!(lines.iter().any(|l| l.starts_with("fn f ")), "{lines:?}");
    assert!(lines.iter().all(|l| !l.contains("__kryos_")), "{lines:?}");
}
