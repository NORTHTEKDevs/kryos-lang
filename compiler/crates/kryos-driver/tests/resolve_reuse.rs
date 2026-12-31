//! Resolve work reused within and across compiles must not change what a
//! compile sees: each module file is read once per compile, and stdlib-trust
//! marking (who may touch an `@opaque` handle's fields) is the same warm as
//! cold.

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

fn on_big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(f)
        .expect("spawn")
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e));
}

fn temp_project(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_resolve_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn codes(r: &CompileResult) -> Vec<String> {
    r.diagnostics.iter().filter_map(|d| d.code.as_ref().map(|c| c.to_string())).collect()
}

#[test]
fn each_module_file_is_read_once_per_compile() {
    on_big_stack(|| {
        let dir = temp_project("once");
        std::fs::write(dir.join("util.kry"), "use std::string::{repeat}\n\nfn twice(s: str) -> str {\n    return repeat(s, 2)\n}\n").unwrap();
        let main = dir.join("main.kry");
        std::fs::write(&main, "use util::{twice}\nuse std::string::{repeat}\n\nfn main() {\n    println(twice(repeat(\"a\", 3)))\n}\n").unwrap();
        let r = compile_file(&main, &mir_config(&main));
        assert!(r.success, "{:?}", r.diagnostics);
        let files = kryos_driver::resolve::read_source_paths().len() as u64;
        assert!(files >= 2, "util and std::string were read");
        assert_eq!(kryos_driver::resolve::module_reads(), files, "a module file was read more than once");
    });
}

/// SEC-5: each read module enters the build-cache key as the SHA-256 of its
/// text, not a 64-bit hash a crafted module could collide with.
#[test]
fn read_sources_fingerprint_uses_sha256() {
    on_big_stack(|| {
        let dir = temp_project("fp");
        std::fs::write(dir.join("util.kry"), "fn one() -> i64 {\n    return 1\n}\n").unwrap();
        let main = dir.join("main.kry");
        std::fs::write(&main, "use util::{one}\n\nfn main() {\n    println(to_string(one()))\n}\n").unwrap();
        let r = compile_file(&main, &mir_config(&main));
        assert!(r.success, "{:?}", r.diagnostics);
        let fp = kryos_driver::resolve::read_sources_fingerprint();
        let text = std::fs::read_to_string(dir.join("util.kry")).unwrap();
        let hash = kryos_package::sha256::sha256_hex(text.as_bytes());
        // Each entry is `<len>:<path><len>:<hash>`: the path's field is
        // followed directly by the 64-hex SHA-256 field of its text.
        let at = fp.find("util.kry").expect("util.kry was read");
        assert!(fp[at..].starts_with(&format!("util.kry64:{hash}")), "{fp}");
    });
}

const FORGE: &str = "use std::sync::{atomic_int, AtomicInt}\n\nfn main() {\n    let a = atomic_int(3)\n    println(to_string(a.cell))\n}\n";
const LEGIT: &str = "use std::sync::{atomic_int, AtomicInt}\n\nfn main() {\n    let a = atomic_int(3)\n    println(to_string(a.load()))\n}\n";
const UTIL_FORGE: &str = "use std::sync::{atomic_int, AtomicInt}\n\nfn peek() -> i64 {\n    let a = atomic_int(3)\n    return a.cell\n}\n";
const UTIL_LEGIT: &str = "use std::sync::{atomic_int, AtomicInt}\n\nfn peek() -> i64 {\n    let a = atomic_int(3)\n    return a.load()\n}\n";
const MAIN_UTIL: &str = "use util::{peek}\n\nfn main() {\n    println(to_string(peek()))\n}\n";

#[test]
fn stdlib_trust_preserved_warm() {
    on_big_stack(|| {
        let dir = temp_project("trust");
        let main = dir.join("main.kry");
        let util = dir.join("util.kry");
        // (main text, util text): every step must give the cold result.
        let steps: [(&str, &str); 6] = [
            (LEGIT, UTIL_LEGIT),
            (FORGE, UTIL_LEGIT),
            (LEGIT, UTIL_LEGIT),
            (MAIN_UTIL, UTIL_LEGIT),
            (MAIN_UTIL, UTIL_FORGE),
            (MAIN_UTIL, UTIL_LEGIT),
        ];
        let mut session = CompileSession::new();
        for (i, (m, u)) in steps.iter().enumerate() {
            std::fs::write(&main, m).unwrap();
            std::fs::write(&util, u).unwrap();
            let cold = compile_file(&main, &mir_config(&main));
            let warm = session.compile(&main, &mir_config(&main), None);
            let forged = m.contains("a.cell") || (m.contains("peek") && u.contains("a.cell"));
            assert_eq!(cold.success, !forged, "step {i} cold: {:?}", cold.diagnostics);
            if forged {
                assert!(codes(&cold).iter().any(|c| c == "E0505"), "step {i} cold: {:?}", cold.diagnostics);
            }
            assert_eq!(warm.success, cold.success, "step {i} warm: {:?}", warm.diagnostics);
            assert_eq!(codes(&warm), codes(&cold), "step {i}");
        }
    });
}
