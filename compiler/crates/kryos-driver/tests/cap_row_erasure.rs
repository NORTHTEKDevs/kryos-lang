//! v1.6 P1: capability rows on function types (`fn() -> T @ {..}`) are a
//! type-level fact only. A program written with rows on every function type
//! and the same program without them lower to identical MIR and identical
//! LLVM IR.

use std::path::{Path, PathBuf};

use kryos_driver::{compile_file, compile_file_with_backend, BuildConfig, BuildMode, CapabilityMode, OutputType};

const WITH_ROWS: &str = "struct Tool {\n    run: fn(str) -> str @ {fs:read},\n}\n\nfn apply(f: fn(str) -> str @ {fs:read}, p: str) -> str {\n    return f(p)\n}\n\nfn make() -> fn(i64) -> i64 @ {} {\n    return |x| x + 1\n}\n\n@capabilities(all)\nfn main() {\n    let reader: fn(str) -> str @ {fs:read} = |p| file_read(p)\n    let t = Tool { run: reader }\n    let inc: fn(i64) -> i64 @ {} = make()\n    let fs: [fn(i64) -> i64 @ {}] = [inc]\n    if fs[0](1) == 3 {\n        println(apply(t.run, \"missing.txt\"))\n    }\n    println(to_string(inc(41)))\n}\n";

fn without_rows() -> String {
    WITH_ROWS.replace(" @ {fs:read}", "").replace(" @ {}", "")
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

/// Both variants are written to the SAME path, so nothing path-derived
/// (a module name, a source file name) can differ between them.
fn program_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_row_erasure_{tag}_{}", std::process::id()));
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
fn the_row_free_variant_really_drops_every_row() {
    let plain = without_rows();
    assert!(!plain.contains(" @ {"), "{plain}");
    assert_eq!(WITH_ROWS.matches(" @ {").count(), 6);
}

#[test]
fn rows_leave_the_mir_identical() {
    let path = program_dir("mir").join("p.kry");
    let with = mir_of(&path, WITH_ROWS);
    let without = mir_of(&path, &without_rows());
    assert!(!with.is_empty());
    assert!(with == without, "MIR differs with rows:\n--- with\n{with}\n--- without\n{without}");
}

#[test]
fn rows_leave_the_llvm_ir_byte_identical() {
    let path = program_dir("llvm").join("p.kry");
    let with = llvm_ir_of(&path, WITH_ROWS);
    let without = llvm_ir_of(&path, &without_rows());
    assert!(with.contains("define"), "no IR: {with}");
    if with.as_bytes() != without.as_bytes() {
        let dir = path.parent().unwrap();
        std::fs::write(dir.join("with.ll"), &with).unwrap();
        std::fs::write(dir.join("without.ll"), &without).unwrap();
        panic!("LLVM IR differs with rows (see {})", dir.display());
    }
}

/// The erasure comparison above is only meaningful if one program always
/// lowers to the same IR: the type drop helpers, enum helpers, arc drops and
/// vtable thunks used to come out in HashMap order, different per process.
#[test]
fn the_same_program_gives_the_same_llvm_ir_every_time() {
    let path = program_dir("repro").join("p.kry");
    let first = llvm_ir_of(&path, &without_rows());
    for round in 1..4 {
        let again = llvm_ir_of(&path, &without_rows());
        assert!(first == again, "LLVM IR changed on compile {round}");
    }
}

const DYN_PROGRAM: &str = "trait Shape {\n    fn area(self) -> i64\n    fn name(self) -> str\n    fn sides(self) -> i64\n}\n\nstruct Sq { s: i64 }\nstruct Rect { w: i64, h: i64 }\nstruct Tri { b: i64, h: i64 }\n\nimpl Shape for Sq {\n    fn area(self) -> i64 { return self.s * self.s }\n    fn name(self) -> str { return \"sq\" }\n    fn sides(self) -> i64 { return 4 }\n}\n\nimpl Shape for Rect {\n    fn area(self) -> i64 { return self.w * self.h }\n    fn name(self) -> str { return \"rect\" }\n    fn sides(self) -> i64 { return 4 }\n}\n\nimpl Shape for Tri {\n    fn area(self) -> i64 { return self.b * self.h / 2 }\n    fn name(self) -> str { return \"tri\" }\n    fn sides(self) -> i64 { return 3 }\n}\n\nfn show(d: dyn Shape) -> str {\n    return d.name() + to_string(d.area() + d.sides())\n}\n\nfn main() {\n    let a: dyn Shape = Sq { s: 2 }\n    let b: dyn Shape = Rect { w: 2, h: 3 }\n    let c: dyn Shape = Tri { b: 4, h: 2 }\n    println(show(a) + show(b) + show(c))\n}\n";

#[test]
fn a_program_with_trait_objects_gives_the_same_llvm_ir_every_time() {
    let path = program_dir("repro_dyn").join("p.kry");
    let first = llvm_ir_of(&path, DYN_PROGRAM);
    assert!(first.contains("define"), "no IR: {first}");
    for round in 1..6 {
        let again = llvm_ir_of(&path, DYN_PROGRAM);
        assert!(first == again, "LLVM IR changed on compile {round}");
    }
}
