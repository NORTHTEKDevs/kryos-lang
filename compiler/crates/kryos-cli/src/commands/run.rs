//! `kryos run` - compile and execute a Kryos file.

use std::time::Instant;

use kryos_driver::{BuildConfig, BuildMode, OutputType};
use kryos_errors::render_diagnostic;

/// Unique per-invocation scratch directory for the linked binary; removed on drop.
struct RunDir(std::path::PathBuf);

impl RunDir {
    fn create() -> std::io::Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let mut last_err = None;
        for _ in 0..64 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("kryos_run_{}_{nanos}_{n}", std::process::id()));
            // create_dir (not create_dir_all) fails if the name is taken, so two
            // invocations can never share a directory.
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(RunDir(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last_err = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| std::io::Error::other("no unique temp dir")))
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Execute the run command without timing output (the historical entry point).
pub fn execute(
    file: &str,
    args: &[String],
    cap_mode: kryos_driver::CapabilityMode,
) -> Result<(), String> {
    execute_inner(file, args, false, cap_mode, false, None)
}

/// `kryos watch`'s run: like [`execute`], but compiled in the watch's warm
/// `session`, and a program that exits non-zero is reported as `Err` instead
/// of ending this process.
pub fn execute_for_watch(
    file: &str,
    cap_mode: kryos_driver::CapabilityMode,
    session: &mut kryos_driver::CompileSession,
) -> Result<(), String> {
    execute_inner(file, &[], false, cap_mode, false, Some(session))
}

/// `kryos run` from the CLI: `time` prints "compile: Xms, exec: Yms, total:
/// Zms" to stderr after the program exits, `json` reports the
/// compile diagnostics as `--message-format=json` lines (the summary line is
/// printed before the program starts, so the program's own stdout follows it).
pub fn execute_with(
    file: &str,
    args: &[String],
    time: bool,
    cap_mode: kryos_driver::CapabilityMode,
    json: bool,
) -> Result<(), String> {
    execute_inner(file, args, time, cap_mode, json, None)
}

/// `watch` is the watch's session: compile warm, and report a program's
/// non-zero exit instead of exiting with it.
fn execute_inner(
    file: &str,
    args: &[String],
    time: bool,
    cap_mode: kryos_driver::CapabilityMode,
    json: bool,
    watch: Option<&mut kryos_driver::CompileSession>,
) -> Result<(), String> {
    let exit_with_program = watch.is_none();
    let total_start = Instant::now();
    let mut resolved = std::path::PathBuf::from(file);

    // Project mode: `kryos run` / `kryos run <dir>` resolves the project's
    // entry point, mirroring `kryos check <dir>` (and cargo's bare `run`).
    if resolved.is_dir() {
        let manifest = resolved.join("kryos.toml");
        if !manifest.exists() {
            return Err(format!(
                "no kryos.toml found in `{}` -- pass a .kry file, or run `kryos new <name>` to create a project",
                resolved.display()
            ));
        }
        // Validate the manifest up front (matches `check`/`build`) instead of
        // silently ignoring a malformed kryos.toml.
        if let Err(e) = kryos_package::Manifest::from_file(&manifest) {
            return Err(format!("failed to load project manifest: {e}"));
        }
        let entry = resolved.join("src").join("main.kry");
        if !entry.is_file() {
            return Err(format!(
                "project `{}` has no src/main.kry entry point",
                resolved.display()
            ));
        }
        resolved = entry;
    }

    let path = resolved.as_path();
    let file: &str = &resolved.to_string_lossy();

    if !path.exists() {
        return Err(format!("file not found: {file}"));
    }

    if !path.is_file() {
        return Err(format!(
            "`{file}` is not a file -- `kryos run` requires a source file"
        ));
    }

    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if ext != "kry" {
        return Err(format!(
            "expected a .kry file, got `.{ext}` -- did you mean `kryos build`?"
        ));
    }

    // Use a temp directory for the output binary so we don't pollute the cwd
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("kryos_run");
    let exe_name = if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    };
    // Per-invocation directory: concurrent `kryos run` of same-named files
    // (and the `<stem>.o` intermediate beside the output) must never collide.
    let run_dir = RunDir::create().map_err(|e| format!("failed to create temp dir: {e}"))?;
    let tmp_output = run_dir.0.join(&exe_name);

    let config = BuildConfig {
        input: file.to_string(),
        output: Some(tmp_output.to_string_lossy().to_string()),
        mode: BuildMode::Debug,
        output_type: OutputType::Binary,
        target: None,
        capabilities: Vec::new(),
        verbose: false,
        skip_ownership: false,
        lto: false,
        debug_info: false,
        use_cache: false,
        // Thread-per-task executor keeps each task's stack; no CPS await-split
        // needed (and the incomplete split miscompiled cross-await locals).
        split_async_awaits: false,
        strict_capabilities: false,
        capability_mode: cap_mode,
    };

    // Compile first, then execute.
    // `run` always uses the fast Cranelift backend (debug mode).
    let compile_start = Instant::now();
    let backend = kryos_codegen_cranelift::CraneliftBackend::new();
    let result = match watch {
        Some(session) => session.compile(path, &config, Some(&backend)),
        None => kryos_driver::compile_file_with_backend(path, &config, Some(&backend)),
    };
    let compile_elapsed = compile_start.elapsed();

    if json {
        super::print_json_diagnostics(&result.diagnostics, &result.source_map, result.success);
    } else {
        for diag in result.diagnostics.iter().take(super::MAX_SHOWN_DIAGNOSTICS) {
            let rendered = render_diagnostic(diag, &result.source_map);
            eprint!("{rendered}");
        }
        if let Some(note) = super::hidden_diagnostics_note(result.diagnostics.len()) {
            eprintln!("{note}");
        }
    }

    if !result.success {
        return Err("compilation failed".to_string());
    }

    match result.output_path {
        Some(ref bin) => {
            let exec_start = Instant::now();
            let status = std::process::Command::new(bin)
                .args(args)
                .status()
                .map_err(|e| format!("failed to execute `{bin}`: {e}"))?;
            let exec_elapsed = exec_start.elapsed();
            kryos_driver::stage_timer::mark("exec");
            kryos_driver::stage_timer::total();
            // Clean up the temp directory produced by `kryos run` (before any
            // process::exit below, which skips destructors).
            drop(run_dir);
            if time {
                let total = total_start.elapsed();
                eprintln!(
                    "\x1b[36mkryos run\x1b[0m  compile: {}ms, exec: {}ms, total: {}ms",
                    compile_elapsed.as_millis(),
                    exec_elapsed.as_millis(),
                    total.as_millis()
                );
            }
            if !status.success() {
                let code = status.code().unwrap_or(1);
                if !exit_with_program {
                    return Err(format!("program exited with code {code}"));
                }
                std::process::exit(code);
            }
            Ok(())
        }
        None => Err("compiler did not produce an executable".to_string()),
    }
}
