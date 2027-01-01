//! v1.6 P2: contracts never reach a normal build. A program written with
//! `@requires` / `@ensures` / `@invariant` and the same program with those
//! lines blanked lower to identical MIR and byte-identical LLVM IR. Only the
//! verify lowering (`kryos_mir::set_verify_contracts(true)`) keeps them.

use std::path::{Path, PathBuf};

use kryos_driver::{compile_file, compile_file_with_backend, BuildConfig, BuildMode, CapabilityMode, OutputType};

const WITH_CONTRACTS: &str = "@requires(n >= 0)\n@ensures(result >= 0)\nfn sum(n: i64) -> i64 {\n    let mut i = 0\n    let mut s = 0\n    @invariant(i >= 0 && s >= 0)\n    @invariant(i <= n)\n    while i < n {\n        i = i + 1\n        s = s + i\n    }\n    return s\n}\n\n@requires(b != 0)\nfn div(a: i64, b: i64) -> i64 {\n    return a / b\n}\n\nfn main() {\n    println(to_string(sum(4) + div(9, 3)))\n}\n";

/// Every contract line replaced by a comment of the same length, so no
/// line number or byte offset differs between the two programs.
fn without_contracts() -> String {
    WITH_CONTRACTS
        .lines()
        .map(|l| {
            let t = l.trim_start();
            if t.starts_with("@requires") || t.starts_with("@ensures") || t.starts_with("@invariant") {
                let indent = l.len() - t.len();
                format!("{}//{}", " ".repeat(indent), " ".repeat(t.len() - 2))
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

fn config(path: &Path, output_type: OutputType, output: Option<PathBuf>) -> BuildConfig {
    BuildConfig {
        input: path.to_string_lossy().to_string(),
        output: output.map(|p| p.to_string_lossy().to_string()),
        mode: BuildMode::Debug,
        output_type,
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

fn program_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_contract_erasure_{tag}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn mir_of(path: &Path, src: &str) -> String {
    std::fs::write(path, src).expect("write program");
    let r = compile_file(path, &config(path, OutputType::Mir, None));
    assert!(r.success, "compile failed: {:?}", r.diagnostics);
    r.mir.expect("mir").to_string()
}

fn llvm_ir_of(path: &Path, src: &str) -> String {
    std::fs::write(path, src).expect("write program");
    let out = path.with_extension("ll");
    let _ = std::fs::remove_file(&out);
    let backend = kryos_codegen_llvm::LlvmBackend::new(kryos_codegen_llvm::EmitOptions::default());
    let r = compile_file_with_backend(path, &config(path, OutputType::LlvmIr, Some(out.clone())), Some(&backend));
    assert!(r.success, "compile failed: {:?}", r.diagnostics);
    match r.llvm_ir {
        Some(ir) => ir,
        None => std::fs::read_to_string(&out).expect("llvm ir output"),
    }
}

#[test]
fn the_blanked_variant_keeps_lines_and_offsets() {
    let plain = without_contracts();
    assert_eq!(plain.len(), WITH_CONTRACTS.len());
    assert!(!plain.contains('@'), "{plain}");
}

#[test]
fn contracts_do_not_change_mir() {
    let path = program_dir("mir").join("p.kry");
    let with = mir_of(&path, WITH_CONTRACTS);
    let without = mir_of(&path, &without_contracts());
    assert!(!with.contains("__kryos_"), "a contract reached MIR:\n{with}");
    assert!(with == without, "MIR differs with contracts:\n--- with\n{with}\n--- without\n{without}");
}

#[test]
fn contracts_do_not_change_llvm_ir() {
    let path = program_dir("llvm").join("p.kry");
    let with = llvm_ir_of(&path, WITH_CONTRACTS);
    let without = llvm_ir_of(&path, &without_contracts());
    assert!(with.contains("define"), "no IR: {with}");
    if with.as_bytes() != without.as_bytes() {
        let dir = path.parent().unwrap();
        std::fs::write(dir.join("with.ll"), &with).unwrap();
        std::fs::write(dir.join("without.ll"), &without).unwrap();
        panic!("LLVM IR differs with contracts (see {})", dir.display());
    }
}

#[test]
fn verify_mode_keeps_ghosts_and_markers() {
    let path = program_dir("verify").join("p.kry");
    kryos_mir::set_verify_contracts(true);
    let mir = std::panic::catch_unwind(|| mir_of(&path, WITH_CONTRACTS));
    kryos_mir::set_verify_contracts(false);
    let mir = mir.expect("verify lowering");
    for ghost in ["__kryos_contract_req_sum_0", "__kryos_contract_ens_sum_0", "__kryos_contract_req_div_0"] {
        assert!(mir.contains(ghost), "{ghost} missing:\n{mir}");
    }
    assert_eq!(mir.matches("__kryos_loop_inv(").count(), 2, "one marker per invariant:\n{mir}");
}
