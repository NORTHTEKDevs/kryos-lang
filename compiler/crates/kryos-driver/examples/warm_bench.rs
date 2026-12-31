//! Cold vs warm (`CompileSession`) edit-to-check and edit-to-object times.
//!
//! `cargo run --release -p kryos-driver --example warm_bench -- <reps> <file.kry>...`
//!
//! Each fixture is copied into a temp directory, and every rep appends a
//! comment to the copy first, so each compile sees an edited root file. Cold
//! starts from an empty parse cache each rep; warm reuses one session primed
//! by one untimed compile. Prints the median per mode in milliseconds.

use std::path::{Path, PathBuf};
use std::time::Instant;

use kryos_driver::{
    check_file_with_options_full, compile_file_with_backend, BuildConfig, BuildMode, CapabilityMode, CompileSession,
    OutputType,
};

const MODE: CapabilityMode = CapabilityMode::Inferred;

fn object_config(path: &Path) -> BuildConfig {
    BuildConfig {
        input: path.to_string_lossy().to_string(),
        output: Some(path.with_extension("obj").to_string_lossy().to_string()),
        mode: BuildMode::Debug,
        output_type: OutputType::Object,
        target: None,
        capabilities: Vec::new(),
        verbose: false,
        skip_ownership: false,
        lto: false,
        debug_info: false,
        use_cache: false,
        split_async_awaits: true,
        strict_capabilities: false,
        capability_mode: MODE,
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}

fn edit(path: &Path, rep: usize) {
    let mut text = std::fs::read_to_string(path).expect("read fixture copy");
    text.push_str(&format!("// edit {rep}\n"));
    std::fs::write(path, text).expect("write fixture copy");
}

/// Time `cold` and `warm` alternately, each after its own edit, so drift in
/// machine load hits both modes alike. Returns the two medians.
fn time_pair(path: &Path, reps: usize, mut cold: impl FnMut(), mut warm: impl FnMut()) -> (f64, f64) {
    let (mut c, mut w) = (Vec::with_capacity(reps), Vec::with_capacity(reps));
    for rep in 0..reps {
        edit(path, 2 * rep);
        let t = Instant::now();
        cold();
        c.push(t.elapsed().as_secs_f64() * 1000.0);
        edit(path, 2 * rep + 1);
        let t = Instant::now();
        warm();
        w.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    (median(c), median(w))
}

fn bench(fixture: &Path, reps: usize) {
    let dir = std::env::temp_dir().join(format!("kryos_warm_bench_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    // A directory fixture is a multi-file program: copy its `.kry` files and
    // compile (and edit) its `main.kry`.
    let path: PathBuf = if fixture.is_dir() {
        for entry in std::fs::read_dir(fixture).expect("read fixture dir") {
            let p = entry.expect("dir entry").path();
            if p.extension().is_some_and(|e| e == "kry") {
                std::fs::copy(&p, dir.join(p.file_name().unwrap())).expect("copy module");
            }
        }
        dir.join("main.kry")
    } else {
        let path = dir.join(fixture.file_name().expect("fixture name"));
        std::fs::copy(fixture, &path).expect("copy fixture");
        path
    };
    let backend = kryos_codegen_cranelift::CraneliftBackend::new();
    let config = object_config(&path);

    let mut session = CompileSession::new();
    session.check(&path, MODE);
    let (cold_check, warm_check) = time_pair(
        &path,
        reps,
        || {
            check_file_with_options_full(&path, false, MODE);
        },
        || {
            session.check(&path, MODE);
        },
    );
    let mut session = CompileSession::new();
    session.compile(&path, &config, Some(&backend));
    let (cold_obj, warm_obj) = time_pair(
        &path,
        reps,
        || assert!(compile_file_with_backend(&path, &config, Some(&backend)).success, "compile failed"),
        || assert!(session.compile(&path, &config, Some(&backend)).success, "compile failed"),
    );
    let (hits, misses) = session.codegen_stats();
    let (replayed, lowered) = session.lowering_stats();
    eprintln!("warm_bench: codegen reused {hits} compiled {misses}; lowering replayed {replayed} lowered {lowered}");
    let _ = std::fs::remove_dir_all(&dir);

    println!(
        "| {} | {cold_check:.2} | {warm_check:.2} | {cold_obj:.2} | {warm_obj:.2} |",
        fixture.file_name().unwrap().to_string_lossy()
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (reps, files) = args.split_first().expect("usage: warm_bench <reps> <file.kry>...");
    let reps: usize = reps.parse().expect("reps must be a number");
    println!("| fixture | cold check | warm check | cold object | warm object |");
    println!("|---|---|---|---|---|");
    for f in files {
        let f = PathBuf::from(f);
        std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn(move || bench(&f, reps))
            .expect("spawn")
            .join()
            .expect("bench thread");
    }
}
