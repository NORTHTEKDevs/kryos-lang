//! Stdlib-trust marks (which functions and files are the stdlib's own) are
//! per compile. `check_source`, a public entry point, must start from no
//! marks like every other entry point: a mark left by an earlier compile on
//! the same thread would exempt a user function of the same name from the
//! `any`-slot checks (v1.5 SEC-3).

use std::path::Path;

use kryos_driver::pipeline::check_source;
use kryos_driver::{compile_file, BuildConfig, BuildMode, CapabilityMode, OutputType};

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

const USER_UNWRAP: &str = "fn unwrap(a: any) -> any {\n    return a\n}\n\nfn main() {\n    let x = unwrap(\"hi\")\n    println(to_string(x))\n}\n";

fn has_e0110(diags: &[kryos_errors::Diagnostic]) -> bool {
    diags.iter().any(|d| d.code.as_ref().is_some_and(|c| c == "E0110"))
}

#[test]
fn check_source_does_not_inherit_trust_from_an_earlier_compile() {
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(|| {
            let (fresh, _) = check_source(USER_UNWRAP, "user.kry");
            assert!(has_e0110(&fresh), "control: a fresh check rejects a str in an any slot: {fresh:?}");

            let dir = std::env::temp_dir().join(format!("kryos_trust_reset_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let main = dir.join("main.kry");
            std::fs::write(
                &main,
                "use std::option::{Option, Some, unwrap}\n\nfn main() {\n    let o: Option<i64> = Some(3)\n    println(to_string(unwrap(o)))\n}\n",
            )
            .unwrap();
            let r = compile_file(&main, &mir_config(&main));
            assert!(r.success, "{:?}", r.diagnostics);

            let (after, _) = check_source(USER_UNWRAP, "user.kry");
            assert!(
                has_e0110(&after),
                "check_source after a compile that marked std's `unwrap` trusted accepted a str in an any slot: {after:?}"
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

const METHOD_TRIM: &str = "fn main() {\n    let s: str = \" a \"\n    println(s.trim())\n}\n";

fn has_e0107(diags: &[kryos_errors::Diagnostic]) -> bool {
    diags.iter().any(|d| d.code.as_ref().is_some_and(|c| c == "E0107"))
}

/// The builtin names an earlier compile's program shadowed are per compile
/// too: a stale mark makes `s.trim()` an E0107 in an unrelated program.
#[test]
fn check_source_does_not_inherit_shadowed_builtins() {
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(|| {
            let (fresh, _) = check_source(METHOD_TRIM, "user.kry");
            assert!(!has_e0107(&fresh), "control: s.trim() checks clean: {fresh:?}");

            let dir = std::env::temp_dir().join(format!("kryos_shadow_reset_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let main = dir.join("main.kry");
            std::fs::write(
                &main,
                "fn trim(n: i64) -> i64 {\n    return n + 1\n}\n\nfn main() {\n    println(to_string(trim(1)))\n}\n",
            )
            .unwrap();
            let r = compile_file(&main, &mir_config(&main));
            assert!(r.success, "{:?}", r.diagnostics);

            let (after, _) = check_source(METHOD_TRIM, "user.kry");
            assert!(
                !has_e0107(&after),
                "check_source after a compile whose program shadowed `trim` rejected s.trim(): {after:?}"
            );
        })
        .unwrap()
        .join()
        .unwrap();
}
