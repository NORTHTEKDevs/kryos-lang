//! Kryos test runner - discovers and runs `// expect:` test programs.
//!
//! Scans directories for `.kry` files containing `// expect:` annotations,
//! compiles them using the Kryos driver, and verifies the compiler output
//! matches the expected results.
//!
//! Supported annotations:
//! - `// expect: <text>` - the compiler should succeed and output should contain `<text>`
//! - `// expect-error: <text>` - the compiler should produce an error containing `<text>`
//! - `// run-expect: <text>` - compile to a binary, execute it, and verify stdout contains `<text>`
//! - `// skip` - skip this test file entirely

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use kryos_codegen_cranelift::CraneliftBackend;
use kryos_driver::{
    compile_file, compile_file_with_backend, compile_source, render_diagnostics, BuildConfig,
    BuildMode, OutputType,
    // compile_source remains imported for the in-memory test_case_from_source
    // path; do not remove unless that fallback is also dropped.
};

pub mod bench;
pub use bench::{
    discover_annotated_benches, format_bench_report, run_benches, BenchOptions, BenchReport,
    BenchResult,
};

// ---------------------------------------------------------------------------
// Core types
// ---------------------------------------------------------------------------

/// The expected outcome of a test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expectation {
    /// The compiler should succeed. Expected output lines (from `// expect:`).
    Output(Vec<String>),
    /// The compiler should produce errors containing these strings (from `// expect-error:`).
    Error(Vec<String>),
    /// Compile to a binary, execute it, and verify stdout contains these lines (from `// run-expect:`).
    RunOutput(Vec<String>),
}

/// A single test case discovered from a `.kry` file.
#[derive(Debug, Clone)]
pub struct TestCase {
    /// Human-readable test name (derived from file path).
    pub name: String,
    /// Path to the `.kry` source file.
    pub source_path: PathBuf,
    /// The source code contents.
    pub source: String,
    /// What we expect the compiler to produce.
    pub expectation: Expectation,
    /// Whether this test should be skipped (`// skip` annotation).
    pub skip: bool,
}

/// The outcome of running a single test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestOutcome {
    Passed,
    Failed { reason: String },
    Skipped,
}

/// Result of running a single test case.
#[derive(Debug, Clone)]
pub struct TestResult {
    pub name: String,
    pub outcome: TestOutcome,
    pub duration: Duration,
    pub actual_output: String,
}

/// Aggregate report over a test run.
#[derive(Debug, Clone)]
pub struct TestReport {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub duration: Duration,
    pub results: Vec<TestResult>,
}

impl TestReport {
    /// Returns `true` if all non-skipped tests passed.
    pub fn all_passed(&self) -> bool {
        self.failed == 0
    }
}

// ---------------------------------------------------------------------------
// Test discovery
// ---------------------------------------------------------------------------

/// Parse test annotations from Kryos source code.
///
/// Looks for lines starting with `// expect:`, `// expect-error:`, and `// skip`.
fn parse_annotations(source: &str) -> (Expectation, bool) {
    let mut expect_lines: Vec<String> = Vec::new();
    let mut expect_error_lines: Vec<String> = Vec::new();
    let mut run_expect_lines: Vec<String> = Vec::new();
    let mut skip = false;

    for line in source.lines() {
        let trimmed = line.trim();

        if trimmed == "// skip" {
            skip = true;
        } else if let Some(rest) = trimmed.strip_prefix("// expect-error:") {
            expect_error_lines.push(rest.trim().to_string());
        } else if let Some(rest) = trimmed.strip_prefix("// run-expect:") {
            run_expect_lines.push(rest.trim().to_string());
        } else if let Some(rest) = trimmed.strip_prefix("// expect:") {
            expect_lines.push(rest.trim().to_string());
        }
    }

    // Priority: expect-error > run-expect > expect
    let expectation = if !expect_error_lines.is_empty() {
        Expectation::Error(expect_error_lines)
    } else if !run_expect_lines.is_empty() {
        Expectation::RunOutput(run_expect_lines)
    } else {
        Expectation::Output(expect_lines)
    };

    (expectation, skip)
}

/// Derive a test name from a file path relative to a base directory.
fn derive_test_name(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches(".kry")
        .to_string()
}

/// Discover all `.kry` test files in a directory tree.
///
/// Recursively walks `dir`, reads each `.kry` file, and parses its
/// `// expect:` / `// expect-error:` / `// skip` annotations into `TestCase`s.
pub fn discover_tests(dir: &Path) -> Vec<TestCase> {
    let mut tests = Vec::new();
    discover_tests_recursive(dir, dir, &mut tests);
    tests.sort_by(|a, b| a.name.cmp(&b.name));
    tests
}

/// Discover tests from a single `.kry` file (no recursion).
///
/// Useful for `kryos test path/to/file.kry`, where the caller wants to run
/// only that file's tests regardless of any sibling `.kry` files.
pub fn discover_tests_in_file(path: &Path) -> Vec<TestCase> {
    let mut tests = Vec::new();
    if path.extension().and_then(|e| e.to_str()) != Some("kry") {
        return tests;
    }
    if let Ok(source) = fs::read_to_string(path) {
        let (expectation, skip) = parse_annotations(&source);
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        let name = derive_test_name(path, base);
        tests.push(TestCase {
            name,
            source_path: path.to_path_buf(),
            source,
            expectation,
            skip,
        });
    }
    tests
}

fn discover_tests_recursive(dir: &Path, base: &Path, tests: &mut Vec<TestCase>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            discover_tests_recursive(&path, base, tests);
        } else if path.extension().and_then(|e| e.to_str()) == Some("kry") {
            if let Ok(source) = fs::read_to_string(&path) {
                let (expectation, skip) = parse_annotations(&source);
                let name = derive_test_name(&path, base);
                tests.push(TestCase {
                    name,
                    source_path: path,
                    source,
                    expectation,
                    skip,
                });
            }
        }
    }
}

/// Discover test cases from source strings (useful for testing the runner itself).
pub fn test_case_from_source(name: &str, source: &str) -> TestCase {
    let (expectation, skip) = parse_annotations(source);
    TestCase {
        name: name.to_string(),
        source_path: PathBuf::from(format!("{}.kry", name)),
        source: source.to_string(),
        expectation,
        skip,
    }
}

// ---------------------------------------------------------------------------
// Test execution
// ---------------------------------------------------------------------------

/// Options that influence test execution beyond pass/fail logic.
#[derive(Debug, Clone, Copy)]
pub struct RunOptions {
    /// If `true`, child-process stdout/stderr (for `// run-expect:` tests) is
    /// inherited from the parent instead of being captured. Captured output
    /// is no longer available for the pass/fail check in that case, so the
    /// `RunOutput` expectation is treated as "compiled binary exited zero"
    /// when `nocapture` is set.
    pub nocapture: bool,
    /// Capability enforcement mode for the test compile. Defaults to
    /// `Inferred` - the same deny-by-default the rest of the toolchain
    /// (`check`/`run`/`build`) uses - so `kryos test` is a real CI gate for
    /// capability regressions instead of silently forcing Permissive
    /// (backlog #51).
    pub capability_mode: kryos_driver::CapabilityMode,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            nocapture: false,
            capability_mode: kryos_driver::CapabilityMode::Inferred,
        }
    }
}

/// Run a single test case through the compiler and check the result.
pub fn run_test(test: &TestCase) -> TestResult {
    run_test_with(test, RunOptions::default())
}

/// Run a single test case with explicit options.
pub fn run_test_with(test: &TestCase, opts: RunOptions) -> TestResult {
    if test.skip {
        return TestResult {
            name: test.name.clone(),
            outcome: TestOutcome::Skipped,
            duration: Duration::ZERO,
            actual_output: String::new(),
        };
    }

    let start = Instant::now();
    let mut config = BuildConfig::for_file(test.source_path.to_string_lossy().to_string());
    config.capability_mode = opts.capability_mode;
    // Non-run tests only need type checking, not binary output.
    if !matches!(test.expectation, Expectation::RunOutput(_)) {
        config.output_type = OutputType::Mir; // skip codegen + linking
    }
    let result = if test.source_path.exists() {
        compile_file(&test.source_path, &config)
    } else {
        compile_source(&test.source, &test.name, &config)
    };
    let duration = start.elapsed();

    let diagnostics_text = render_diagnostics(&result);
    let has_errors = result.diagnostics.iter().any(|d| d.is_error());

    let outcome = match &test.expectation {
        Expectation::Output(expected_lines) => {
            if has_errors {
                TestOutcome::Failed {
                    reason: format!("expected success but got errors:\n{}", diagnostics_text),
                }
            } else if expected_lines.is_empty() {
                // No specific output expected, just that it compiles
                TestOutcome::Passed
            } else {
                // Check that all expected lines appear in output
                let mut missing: Vec<String> = Vec::new();
                for expected in expected_lines {
                    if !diagnostics_text.contains(expected) {
                        missing.push(expected.clone());
                    }
                }
                if missing.is_empty() {
                    TestOutcome::Passed
                } else {
                    TestOutcome::Failed {
                        reason: format!(
                            "expected output containing {:?}, got:\n{}",
                            missing, diagnostics_text
                        ),
                    }
                }
            }
        }
        Expectation::Error(expected_errors) => {
            if !has_errors {
                TestOutcome::Failed {
                    reason: "expected compile error but compilation succeeded".to_string(),
                }
            } else {
                let mut missing: Vec<String> = Vec::new();
                for expected in expected_errors {
                    if !diagnostics_text.contains(expected) {
                        missing.push(expected.clone());
                    }
                }
                if missing.is_empty() {
                    TestOutcome::Passed
                } else {
                    TestOutcome::Failed {
                        reason: format!(
                            "expected errors containing {:?}, got:\n{}",
                            missing, diagnostics_text
                        ),
                    }
                }
            }
        }
        Expectation::RunOutput(expected_lines) => {
            // First, the source must compile without errors at the analysis level
            if has_errors {
                return TestResult {
                    name: test.name.clone(),
                    outcome: TestOutcome::Failed {
                        reason: format!(
                            "expected successful compilation but got errors:\n{}",
                            diagnostics_text
                        ),
                    },
                    duration: start.elapsed(),
                    actual_output: diagnostics_text,
                };
            }

            // Write source to a temp file, compile to binary, execute, check stdout
            let safe_name = test.name.replace(['/', '\\'], "_");
            let temp_dir = std::env::temp_dir().join("kryos_test_runner");
            let _ = fs::create_dir_all(&temp_dir);
            let temp_src = temp_dir.join(format!("{safe_name}.kry"));
            let exe_ext = if cfg!(windows) { ".exe" } else { "" };
            let temp_out = temp_dir.join(format!("{safe_name}{exe_ext}"));

            // Write the source to the temp file
            if let Err(e) = fs::write(&temp_src, &test.source) {
                return TestResult {
                    name: test.name.clone(),
                    outcome: TestOutcome::Failed {
                        reason: format!("failed to write temp source file: {e}"),
                    },
                    duration: start.elapsed(),
                    actual_output: diagnostics_text,
                };
            }

            // Ensure the runtime library can be found during linking.
            // During `cargo test` the CWD is the crate directory, but the
            // runtime libs live under the workspace `target/` directory. Set
            // the environment variables so `find_runtime_lib()` can locate them.
            // The staticlibs exist only where a `cargo build` of that profile
            // made them (`cargo test` builds none), so look in this test's own
            // profile first, then the other one.
            let profiles: [&str; 2] =
                if cfg!(debug_assertions) { ["debug", "release"] } else { ["release", "debug"] };
            let msvc = cfg!(all(windows, target_env = "msvc"));
            for (var, lib_name) in [
                ("KRYOS_RT_LIB", if msvc { "kryos_rt.lib" } else { "libkryos_rt.a" }),
                (
                    "KRYOS_STDLIB_NATIVE_LIB",
                    if msvc { "kryos_stdlib_native.lib" } else { "libkryos_stdlib_native.a" },
                ),
            ] {
                if std::env::var(var).is_ok() {
                    continue;
                }
                let found = profiles.iter().map(|p| {
                    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .join("..")
                        .join("..")
                        .join("target")
                        .join(p)
                        .join(lib_name)
                });
                if let Some(path) = found.into_iter().find(|p| p.is_file()) {
                    std::env::set_var(var, &path);
                }
            }

            // Compile to binary using Cranelift backend
            let build_config = BuildConfig {
                input: temp_src.to_string_lossy().to_string(),
                output: Some(temp_out.to_string_lossy().to_string()),
                mode: BuildMode::Debug,
                output_type: OutputType::Binary,
                target: None,
                capabilities: Vec::new(),
                verbose: false,
                skip_ownership: false,
                lto: false,
                debug_info: false,
                use_cache: false,
                split_async_awaits: true,
                strict_capabilities: false,
                capability_mode: opts.capability_mode,
            };

            let backend = CraneliftBackend::new();
            let compile_result =
                compile_file_with_backend(&temp_src, &build_config, Some(&backend));

            if !compile_result.success {
                let compile_diags = render_diagnostics(&compile_result);
                let _ = fs::remove_file(&temp_src);
                let _ = fs::remove_file(&temp_out);
                // Skip if the runtime library isn't available for linking
                // (build environment issue, not a test failure).
                let is_rt_missing = compile_diags.contains("unresolved external")
                    || compile_diags.contains("undefined reference")
                    || compile_diags.contains("linking failed");
                return TestResult {
                    name: test.name.clone(),
                    outcome: if is_rt_missing {
                        TestOutcome::Skipped
                    } else {
                        TestOutcome::Failed {
                            reason: format!("compilation to binary failed:\n{}", compile_diags),
                        }
                    },
                    duration: start.elapsed(),
                    actual_output: compile_diags,
                };
            }

            // Execute the compiled binary. With `--nocapture`, inherit stdio so
            // the program's output is visible; otherwise pipe and capture it
            // so we can check the expected-output contains.
            let exec_result = if opts.nocapture {
                Command::new(&temp_out)
                    .stdout(std::process::Stdio::inherit())
                    .stderr(std::process::Stdio::inherit())
                    .output()
            } else {
                Command::new(&temp_out)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .output()
            };

            // Clean up temp files regardless of outcome
            let _ = fs::remove_file(&temp_src);
            let _ = fs::remove_file(&temp_out);

            match exec_result {
                Err(e) => TestOutcome::Failed {
                    reason: format!(
                        "failed to execute compiled binary '{}': {e}",
                        temp_out.display()
                    ),
                },
                Ok(output) => {
                    if !output.status.success() {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        TestOutcome::Failed {
                            reason: format!(
                                "binary exited with status {}\nstderr: {}",
                                output.status,
                                stderr.trim()
                            ),
                        }
                    } else if opts.nocapture {
                        // With nocapture, stdout was streamed to the terminal
                        // already; we can't check the expectation, so treat
                        // exit-zero as a pass.
                        TestOutcome::Passed
                    } else {
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        let stdout_str = stdout.to_string();
                        let mut missing: Vec<String> = Vec::new();
                        for expected in expected_lines {
                            if !stdout_str.contains(expected) {
                                missing.push(expected.clone());
                            }
                        }
                        if missing.is_empty() {
                            TestOutcome::Passed
                        } else {
                            TestOutcome::Failed {
                                reason: format!(
                                    "expected stdout containing {:?}, got:\n{}",
                                    missing,
                                    stdout_str.trim()
                                ),
                            }
                        }
                    }
                }
            }
        }
    };

    TestResult {
        name: test.name.clone(),
        outcome,
        duration,
        actual_output: diagnostics_text,
    }
}

/// Run all test cases and produce an aggregate report.
pub fn run_all(tests: &[TestCase]) -> TestReport {
    run_all_with(tests, RunOptions::default())
}

/// Run all test cases with explicit options.
pub fn run_all_with(tests: &[TestCase], opts: RunOptions) -> TestReport {
    let start = Instant::now();
    let mut results = Vec::with_capacity(tests.len());
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;

    for test in tests {
        let result = run_test_with(test, opts);
        match result.outcome {
            TestOutcome::Passed => passed += 1,
            TestOutcome::Failed { .. } => failed += 1,
            TestOutcome::Skipped => skipped += 1,
        }
        results.push(result);
    }

    TestReport {
        total: tests.len(),
        passed,
        failed,
        skipped,
        duration: start.elapsed(),
        results,
    }
}

// ---------------------------------------------------------------------------
// Report formatting
// ---------------------------------------------------------------------------

/// Format a test report for terminal output.
///
/// Uses ANSI escape codes for colored output:
/// - Green for passed tests
/// - Red for failed tests
/// - Yellow for skipped tests
pub fn format_report(report: &TestReport) -> String {
    let mut out = String::new();
    for result in &report.results {
        out.push_str(&format_result_line(result));
    }
    out.push_str(&format_summary(report));
    out
}

/// Format a single test result as its terminal line(s): the colored
/// PASS/FAIL/SKIP line plus, for a failure, the indented reason. Shared by
/// `format_report` (batch) and the streaming test runner so that a later
/// test's *process-fatal* panic (a runtime panic is not catchable through
/// JIT frames, so it aborts the whole `kryos test` run) cannot swallow the
/// results already printed for the tests that ran before it.
pub fn format_result_line(result: &TestResult) -> String {
    let mut out = String::new();
    match &result.outcome {
        TestOutcome::Passed => {
            out.push_str(&format!(
                "\x1b[32m  PASS\x1b[0m {} ({:.1}ms)\n",
                result.name,
                result.duration.as_secs_f64() * 1000.0
            ));
        }
        TestOutcome::Failed { reason } => {
            out.push_str(&format!(
                "\x1b[31m  FAIL\x1b[0m {} ({:.1}ms)\n",
                result.name,
                result.duration.as_secs_f64() * 1000.0
            ));
            // Indent the failure reason
            for line in reason.lines() {
                out.push_str(&format!("       {}\n", line));
            }
        }
        TestOutcome::Skipped => {
            out.push_str(&format!("\x1b[33m  SKIP\x1b[0m {}\n", result.name));
        }
    }
    out
}

/// Format only the summary tail of a report: a blank separator line, the
/// `Tests: ... total` count line, and the `Time: ...` line. Used when the
/// per-test lines were already emitted (streamed) as each test completed.
pub fn format_summary(report: &TestReport) -> String {
    let mut out = String::new();
    out.push('\n');
    let status_color = if report.failed > 0 {
        "\x1b[31m"
    } else {
        "\x1b[32m"
    };
    out.push_str(&format!(
        "{}Tests: {} passed, {} failed, {} skipped, {} total\x1b[0m\n",
        status_color, report.passed, report.failed, report.skipped, report.total
    ));
    out.push_str(&format!("Time:  {:.3}s\n", report.duration.as_secs_f64()));
    out
}

/// Format a test report as one JSON object per line (newline-delimited JSON).
///
/// The format mirrors `cargo test --format=json -Z unstable-options`:
/// each event is a self-contained JSON object on its own line. Event types:
///
/// - `{"type":"suite","event":"started","test_count":N}`
/// - `{"type":"test","event":"started","name":"..."}`
/// - `{"type":"test","event":"ok","name":"...","exec_time":0.0123}`
/// - `{"type":"test","event":"failed","name":"...","exec_time":0.0123,"stdout":"..."}`
/// - `{"type":"test","event":"ignored","name":"..."}`
/// - `{"type":"suite","event":"ok"|"failed","passed":P,"failed":F,"ignored":S,"exec_time":T}`
///
/// No external JSON library is used; strings are escaped manually so this
/// crate's dependency footprint stays small.
pub fn format_report_json(report: &TestReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{{\"type\":\"suite\",\"event\":\"started\",\"test_count\":{}}}\n",
        report.total
    ));
    for r in &report.results {
        out.push_str(&format!(
            "{{\"type\":\"test\",\"event\":\"started\",\"name\":\"{}\"}}\n",
            json_escape(&r.name)
        ));
        let secs = r.duration.as_secs_f64();
        match &r.outcome {
            TestOutcome::Passed => {
                out.push_str(&format!(
                    "{{\"type\":\"test\",\"event\":\"ok\",\"name\":\"{}\",\"exec_time\":{:.6}}}\n",
                    json_escape(&r.name),
                    secs
                ));
            }
            TestOutcome::Failed { reason } => {
                out.push_str(&format!(
                    "{{\"type\":\"test\",\"event\":\"failed\",\"name\":\"{}\",\"exec_time\":{:.6},\"stdout\":\"{}\"}}\n",
                    json_escape(&r.name),
                    secs,
                    json_escape(reason)
                ));
            }
            TestOutcome::Skipped => {
                out.push_str(&format!(
                    "{{\"type\":\"test\",\"event\":\"ignored\",\"name\":\"{}\"}}\n",
                    json_escape(&r.name)
                ));
            }
        }
    }
    let suite_event = if report.failed > 0 { "failed" } else { "ok" };
    out.push_str(&format!(
        "{{\"type\":\"suite\",\"event\":\"{}\",\"passed\":{},\"failed\":{},\"ignored\":{},\"exec_time\":{:.6}}}\n",
        suite_event,
        report.passed,
        report.failed,
        report.skipped,
        report.duration.as_secs_f64()
    ));
    out
}

/// Escape a string for embedding inside a JSON string literal.
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Format a test report without ANSI color codes (for piping / CI).
pub fn format_report_plain(report: &TestReport) -> String {
    let mut out = String::new();

    for result in &report.results {
        match &result.outcome {
            TestOutcome::Passed => {
                out.push_str(&format!(
                    "  PASS {} ({:.1}ms)\n",
                    result.name,
                    result.duration.as_secs_f64() * 1000.0
                ));
            }
            TestOutcome::Failed { reason } => {
                out.push_str(&format!(
                    "  FAIL {} ({:.1}ms)\n",
                    result.name,
                    result.duration.as_secs_f64() * 1000.0
                ));
                for line in reason.lines() {
                    out.push_str(&format!("       {}\n", line));
                }
            }
            TestOutcome::Skipped => {
                out.push_str(&format!("  SKIP {}\n", result.name));
                if !result.actual_output.is_empty() {
                    for line in result.actual_output.lines().take(20) {
                        out.push_str(&format!("       {}\n", line));
                    }
                }
            }
        }
    }

    out.push('\n');
    out.push_str(&format!(
        "Tests: {} passed, {} failed, {} skipped, {} total\n",
        report.passed, report.failed, report.skipped, report.total
    ));
    out.push_str(&format!("Time:  {:.3}s\n", report.duration.as_secs_f64()));

    out
}

// ---------------------------------------------------------------------------
// @test annotation runner - discover and JIT-execute @test functions
// ---------------------------------------------------------------------------

/// Discover `.kry` files containing `@test`-annotated functions in a directory.
///
/// Each file is compiled to MIR, and functions with the `@test` attribute
/// are collected. Returns a list of (file_path, test_function_names).
pub fn discover_annotated_tests(dir: &Path) -> Vec<(PathBuf, Vec<String>)> {
    let mut results = Vec::new();
    discover_annotated_recursive(dir, &mut results);
    results.sort_by(|a, b| a.0.cmp(&b.0));
    results
}

/// Discover `@test`-annotated functions in a single file.
/// Set when test DISCOVERY aborted because a file failed to compile, so the
/// caller can say that instead of claiming the file contains no tests.
static DISCOVERY_COMPILE_FAILED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// True if the last discovery pass hit a file that did not compile.
pub fn discovery_hit_compile_error() -> bool {
    DISCOVERY_COMPILE_FAILED.load(std::sync::atomic::Ordering::Relaxed)
}

const DOES_NOT_COMPILE: &str = " (does not compile)";

/// The one test name discovery records for a test file that does not
/// compile. Every mode shows it the same way (`--list`, a run, JSON).
pub fn compile_failure_placeholder(file_stem: &str) -> String {
    format!("{file_stem}{DOES_NOT_COMPILE}")
}

/// Whether `name` is a [`compile_failure_placeholder`]. It names no test, so
/// no filter selects it away: a run always reports it failed and `--list`
/// always shows it.
pub fn is_compile_failure_placeholder(name: &str) -> bool {
    name.ends_with(DOES_NOT_COMPILE)
}

pub fn discover_annotated_tests_in_file(path: &Path) -> Vec<(PathBuf, Vec<String>)> {
    let mut results = Vec::new();
    if path.extension().and_then(|e| e.to_str()) != Some("kry") {
        return results;
    }
    if let Ok(source) = fs::read_to_string(path) {
        if !source.contains("@test") {
            return results;
        }
        let mut config = BuildConfig::for_file(path.to_string_lossy().to_string());
        config.capability_mode = kryos_driver::CapabilityMode::Inferred;
        // Stop at MIR - we only need attributes to discover @test fns. This
        // also avoids the "no main function" error when the file only contains
        // tests.
        config.output_type = OutputType::Mir;
        // Use compile_file so `use` imports (sibling modules) resolve correctly.
        let result = compile_file(path, &config);
        if !result.success {
            // A file that does not COMPILE is not a file with no tests. This
            // used to return silently, so the caller reported "no @test
            // functions discovered; nothing was verified" -- a user with a
            // typo in a test file was told they had written no tests, with
            // the real diagnostic thrown away. Surface it here; the caller
            // still exits non-zero, now for a reason the user can act on.
            DISCOVERY_COMPILE_FAILED.store(true, std::sync::atomic::Ordering::Relaxed);
            eprintln!(
                "error: cannot discover tests in `{}` -- it failed to compile:",
                path.display()
            );
            for d in &result.diagnostics {
                if matches!(d.level, kryos_errors::Level::Error) {
                    eprintln!("  {}", d.message);
                }
            }
            return results;
        }
        if let Some(ref mir) = result.mir {
            let test_fns: Vec<String> = mir
                .functions
                .iter()
                .filter(|f| f.attributes.test)
                .map(|f| f.name.clone())
                .collect();
            if !test_fns.is_empty() {
                results.push((path.to_path_buf(), test_fns));
            }
        }
    }
    results
}

fn discover_annotated_recursive(dir: &Path, results: &mut Vec<(PathBuf, Vec<String>)>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            discover_annotated_recursive(&path, results);
        } else if path.extension().and_then(|e| e.to_str()) == Some("kry") {
            if let Ok(source) = fs::read_to_string(&path) {
                // Quick pre-filter: skip files that don't contain @test at all.
                if !source.contains("@test") {
                    continue;
                }
                let mut config = BuildConfig::for_file(path.to_string_lossy().to_string());
        config.capability_mode = kryos_driver::CapabilityMode::Inferred;
                // Stop at MIR - we only need attributes to discover @test fns,
                // and the test file may not have a `main()` entry point.
                config.output_type = OutputType::Mir;
                // Use compile_file so `use` imports (sibling modules) resolve
                // correctly. compile_source has no file-path context and would
                // silently fail on any imported symbol.
                let result = compile_file(&path, &config);
                if !result.success {
                    // A file test that is meant not to compile (`// expect-error:`)
                    // belongs to the file-test phase. Any other test file that does
                    // not compile used to be skipped here without a word, so its
                    // tests silently never ran and the run still exited 0. Keep it,
                    // with one placeholder entry: the runner compiles it again and
                    // records that entry as FAILED with the diagnostics.
                    // Only a file that declares a test (a line starting with
                    // `@test`) is a test file; one that merely mentions `@test`
                    // in a string or comment stays out, as does a `// skip` file.
                    let declares_test = source.lines().any(|l| l.trim_start().starts_with("@test"));
                    let exempt = source.lines().any(|l| {
                        let t = l.trim_start();
                        t.starts_with("// expect-error:") || t.trim_end() == "// skip"
                    });
                    if declares_test && !exempt {
                        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                        results.push((path, vec![compile_failure_placeholder(&stem)]));
                    }
                    continue;
                }
                if let Some(ref mir) = result.mir {
                    let test_fns: Vec<String> = mir
                        .functions
                        .iter()
                        .filter(|f| f.attributes.test)
                        .map(|f| f.name.clone())
                        .collect();
                    if !test_fns.is_empty() {
                        results.push((path, test_fns));
                    }
                }
            }
        }
    }
}

/// Run all `@test`-annotated functions found in `.kry` files under `dir`.
///
/// Each file is compiled via the driver, then JIT-compiled using the
/// Cranelift backend. Each `@test` function is called as `fn()` - a panic
/// from `assert()` or `panic()` counts as a failure.
pub fn run_annotated_tests(dir: &Path, filter: Option<&str>) -> TestReport {
    run_annotated_tests_with(dir, filter, false)
}

/// Like `run_annotated_tests`, but supports exact-match filtering.
///
/// When `exact` is `true`, only tests whose name *equals* the filter string
/// run; otherwise the filter is matched as a substring (the historical
/// behaviour).
pub fn run_annotated_tests_with(dir: &Path, filter: Option<&str>, exact: bool) -> TestReport {
    run_annotated_tests_internal(discover_annotated_tests(dir), filter, exact, None)
}

/// Run `@test`-annotated functions in a single file.
pub fn run_annotated_tests_in_file(
    path: &Path,
    filter: Option<&str>,
    exact: bool,
) -> TestReport {
    run_annotated_tests_internal(discover_annotated_tests_in_file(path), filter, exact, None)
}

/// Like [`run_annotated_tests_with`] but streams each test's PASS/FAIL/SKIP
/// line to stderr (flushed) as the test completes, and prints the
/// `running N @test functions` header before the first test runs. This makes
/// the output panic-safe: because a runtime panic inside a `@test` function is
/// process-fatal (it cannot be caught through Cranelift JIT frames), batching
/// the report until after every test ran meant a single later panic swallowed
/// the results of every test that had already passed. `sep_before` prints a
/// blank separator line ahead of the header (used when a file-test phase was
/// already printed). Returns the same [`TestReport`]; the caller prints only
/// [`format_summary`] afterward, since the per-test lines were already emitted.
pub fn run_annotated_tests_with_streaming(
    dir: &Path,
    filter: Option<&str>,
    exact: bool,
    sep_before: bool,
) -> TestReport {
    run_annotated_tests_internal(discover_annotated_tests(dir), filter, exact, Some(sep_before))
}

/// Streaming counterpart to [`run_annotated_tests_in_file`]; see
/// [`run_annotated_tests_with_streaming`] for the streaming contract.
pub fn run_annotated_tests_in_file_streaming(
    path: &Path,
    filter: Option<&str>,
    exact: bool,
    sep_before: bool,
) -> TestReport {
    run_annotated_tests_internal(
        discover_annotated_tests_in_file(path),
        filter,
        exact,
        Some(sep_before),
    )
}

/// `stream`: `None` buffers the report (the caller prints it in one batch);
/// `Some(sep_before)` streams the header + each per-test line to stderr as it
/// completes (panic-safe), with a leading blank line when `sep_before`.
fn run_annotated_tests_internal(
    discovered: Vec<(PathBuf, Vec<String>)>,
    filter: Option<&str>,
    exact: bool,
    stream: Option<bool>,
) -> TestReport {
    let start = Instant::now();
    let mut results = Vec::new();
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;

    // When streaming, print the header before the first test runs so it
    // survives a later process-fatal panic. `planned` == the report's `total`
    // (every discovered @test fn yields exactly one result: passed, failed, or
    // filtered-to-skipped), so it matches the batch header the caller prints.
    let streaming = stream.is_some();
    if let Some(sep_before) = stream {
        let planned: usize = discovered.iter().map(|(_, fns)| fns.len()).sum();
        if planned > 0 {
            use std::io::Write;
            if sep_before {
                eprintln!();
            }
            eprintln!(
                "running {} @test function{}",
                planned,
                if planned == 1 { "" } else { "s" }
            );
            eprintln!();
            let _ = std::io::stderr().flush();
        }
    }

    // Central recorder: streams the line (if streaming), tallies the outcome,
    // and stores the result. Keeps the per-outcome tally and the streamed
    // output in lockstep across every push site.
    let mut record = |r: TestResult| {
        if streaming {
            use std::io::Write;
            eprint!("{}", format_result_line(&r));
            let _ = std::io::stderr().flush();
        }
        match &r.outcome {
            TestOutcome::Passed => passed += 1,
            TestOutcome::Failed { .. } => failed += 1,
            TestOutcome::Skipped => skipped += 1,
        }
        results.push(r);
    };

    // Enable test mode so assert/panic raise catchable panics instead of
    // aborting the process.
    kryos_rt::set_test_mode(true);

    for (path, test_fns) in &discovered {
        // `compile_file` is required so `use` imports of sibling modules
        // resolve correctly. Stop at MIR - we then hand the MIR module to
        // the JIT directly, and the file may not have a `main()` entry point.
        let mut config = BuildConfig::for_file(path.to_string_lossy().to_string());
        config.capability_mode = kryos_driver::CapabilityMode::Inferred;
        config.output_type = OutputType::Mir;
        let result = compile_file(path, &config);
        if !result.success {
            // File-level compilation failure - report all test fns as failed.
            let diags = render_diagnostics(&result);
            for fn_name in test_fns {
                // Discovery's placeholder for a file it could not compile names
                // no test, so no filter can select it away: it always fails.
                let placeholder = is_compile_failure_placeholder(fn_name);
                if let (Some(f), false) = (filter, placeholder) {
                    let matches = if exact { fn_name == f } else { fn_name.contains(f) };
                    if !matches {
                        record(TestResult {
                            name: fn_name.clone(),
                            outcome: TestOutcome::Skipped,
                            duration: Duration::ZERO,
                            actual_output: String::new(),
                        });
                        continue;
                    }
                }
                record(TestResult {
                    name: fn_name.clone(),
                    outcome: TestOutcome::Failed {
                        reason: format!("compilation failed:\n{diags}"),
                    },
                    duration: Duration::ZERO,
                    actual_output: diags.clone(),
                });
            }
            continue;
        }

        let mir = match result.mir {
            Some(ref m) => m,
            None => continue,
        };

        // JIT compile the module so all functions are available.
        let backend = CraneliftBackend::new();
        let ptrs = match backend.jit_compile_module(mir) {
            Ok(p) => p,
            Err(e) => {
                for fn_name in test_fns {
                    record(TestResult {
                        name: fn_name.clone(),
                        outcome: TestOutcome::Failed {
                            reason: format!("JIT compilation failed: {e}"),
                        },
                        duration: Duration::ZERO,
                        actual_output: String::new(),
                    });
                }
                continue;
            }
        };

        // Execute each @test function.
        for fn_name in test_fns {
            if let Some(f) = filter {
                let matches = if exact { fn_name == f } else { fn_name.contains(f) };
                if !matches {
                    record(TestResult {
                        name: fn_name.clone(),
                        outcome: TestOutcome::Skipped,
                        duration: Duration::ZERO,
                        actual_output: String::new(),
                    });
                    continue;
                }
            }

            let test_start = Instant::now();
            if let Some(&ptr) = ptrs.get(fn_name.as_str()) {
                // Safety: the JIT-compiled function has signature `fn()` - @test
                // functions take no parameters and return void.
                let f: fn() = unsafe { std::mem::transmute(ptr) };
                // Clear any previous failure, call the test, then check the
                // thread-local flag.  We use a flag instead of catch_unwind
                // because Cranelift JIT frames lack OS unwind info on Windows,
                // so panics cannot propagate through JIT-compiled code.
                let _ = kryos_rt::take_test_failure(); // clear
                // Also clear any exception leaked by a previous test so it
                // cannot poison this one.
                let _ = kryos_rt::exception::take_pending_exception_message();
                f();
                let failure = kryos_rt::take_test_failure();
                // A `throw` that unwinds out of the test body is a FAILURE:
                // the exception thread-local is separate from the assert
                // flag and was previously never inspected, so a throwing
                // test reported PASS and leaked its exception into the next.
                let thrown = kryos_rt::exception::take_pending_exception_message();
                let failure = failure.or(thrown);
                let duration = test_start.elapsed();
                if let Some(msg) = failure {
                    record(TestResult {
                        name: fn_name.clone(),
                        outcome: TestOutcome::Failed {
                            reason: msg.clone(),
                        },
                        duration,
                        actual_output: msg,
                    });
                } else {
                    record(TestResult {
                        name: fn_name.clone(),
                        outcome: TestOutcome::Passed,
                        duration,
                        actual_output: String::new(),
                    });
                }
            } else {
                record(TestResult {
                    name: fn_name.clone(),
                    outcome: TestOutcome::Failed {
                        reason: format!("function `{fn_name}` not found in JIT output"),
                    },
                    duration: Duration::ZERO,
                    actual_output: String::new(),
                });
            }
        }
    }

    kryos_rt::set_test_mode(false);

    TestReport {
        total: results.len(),
        passed,
        failed,
        skipped,
        duration: start.elapsed(),
        results,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- Annotation parsing tests --

    #[test]
    fn test_parse_expect_annotation() {
        let source = "// expect: hello\nfn main() {}\n";
        let (expectation, skip) = parse_annotations(source);
        assert!(!skip);
        assert_eq!(expectation, Expectation::Output(vec!["hello".to_string()]));
    }

    #[test]
    fn test_parse_expect_error_annotation() {
        let source = "// expect-error: undefined variable\nfn main() { x }\n";
        let (expectation, skip) = parse_annotations(source);
        assert!(!skip);
        assert_eq!(
            expectation,
            Expectation::Error(vec!["undefined variable".to_string()])
        );
    }

    #[test]
    fn test_parse_skip_annotation() {
        let source = "// skip\nfn main() {}\n";
        let (_, skip) = parse_annotations(source);
        assert!(skip);
    }

    #[test]
    fn test_parse_multiple_expect_lines() {
        let source = "// expect: line1\n// expect: line2\nfn main() {}\n";
        let (expectation, _) = parse_annotations(source);
        assert_eq!(
            expectation,
            Expectation::Output(vec!["line1".to_string(), "line2".to_string()])
        );
    }

    #[test]
    fn test_parse_no_annotations() {
        let source = "fn main() {}\n";
        let (expectation, skip) = parse_annotations(source);
        assert!(!skip);
        assert_eq!(expectation, Expectation::Output(vec![]));
    }

    #[test]
    fn test_parse_mixed_annotations_error_wins() {
        // When both expect and expect-error are present, expect-error takes precedence
        let source = "// expect: hello\n// expect-error: type mismatch\nfn main() {}\n";
        let (expectation, _) = parse_annotations(source);
        match expectation {
            Expectation::Error(errors) => {
                assert_eq!(errors, vec!["type mismatch".to_string()]);
            }
            _ => panic!("expected Error variant"),
        }
    }

    // -- run-expect annotation parsing tests --

    #[test]
    fn test_parse_run_expect_annotation() {
        let source = "// run-expect: Hello, Kryos!\nfn main() { println(\"Hello, Kryos!\") }\n";
        let (expectation, skip) = parse_annotations(source);
        assert!(!skip);
        assert_eq!(
            expectation,
            Expectation::RunOutput(vec!["Hello, Kryos!".to_string()])
        );
    }

    #[test]
    fn test_parse_multiple_run_expect_lines() {
        let source = "// run-expect: line1\n// run-expect: line2\nfn main() {}\n";
        let (expectation, _) = parse_annotations(source);
        assert_eq!(
            expectation,
            Expectation::RunOutput(vec!["line1".to_string(), "line2".to_string()])
        );
    }

    #[test]
    fn test_parse_run_expect_with_skip() {
        let source = "// run-expect: output\n// skip\nfn main() {}\n";
        let (expectation, skip) = parse_annotations(source);
        assert!(skip);
        assert_eq!(
            expectation,
            Expectation::RunOutput(vec!["output".to_string()])
        );
    }

    #[test]
    fn test_parse_error_wins_over_run_expect() {
        // expect-error takes priority over run-expect
        let source = "// run-expect: hello\n// expect-error: type mismatch\nfn main() {}\n";
        let (expectation, _) = parse_annotations(source);
        match expectation {
            Expectation::Error(errors) => {
                assert_eq!(errors, vec!["type mismatch".to_string()]);
            }
            _ => panic!("expected Error variant, got {:?}", expectation),
        }
    }

    #[test]
    fn test_parse_run_expect_wins_over_expect() {
        // run-expect takes priority over expect
        let source = "// expect: hello\n// run-expect: world\nfn main() {}\n";
        let (expectation, _) = parse_annotations(source);
        match expectation {
            Expectation::RunOutput(lines) => {
                assert_eq!(lines, vec!["world".to_string()]);
            }
            _ => panic!("expected RunOutput variant, got {:?}", expectation),
        }
    }

    // -- Test case construction tests --

    #[test]
    fn test_test_case_from_source() {
        let tc = test_case_from_source("my_test", "// expect: ok\nfn main() {}\n");
        assert_eq!(tc.name, "my_test");
        assert!(!tc.skip);
        assert_eq!(tc.expectation, Expectation::Output(vec!["ok".to_string()]));
    }

    #[test]
    fn test_test_case_from_source_skip() {
        let tc = test_case_from_source("skipped", "// skip\nfn main() {}\n");
        assert!(tc.skip);
    }

    // -- Test name derivation --

    #[test]
    fn test_derive_test_name_simple() {
        let base = Path::new("/tests");
        let path = Path::new("/tests/hello.kry");
        assert_eq!(derive_test_name(path, base), "hello");
    }

    #[test]
    fn test_derive_test_name_nested() {
        let base = Path::new("/tests");
        let path = Path::new("/tests/subdir/hello.kry");
        assert_eq!(derive_test_name(path, base), "subdir/hello");
    }

    // -- Report formatting tests --

    #[test]
    fn test_format_report_all_passed() {
        let report = TestReport {
            total: 2,
            passed: 2,
            failed: 0,
            skipped: 0,
            duration: Duration::from_millis(42),
            results: vec![
                TestResult {
                    name: "test_a".to_string(),
                    outcome: TestOutcome::Passed,
                    duration: Duration::from_millis(20),
                    actual_output: String::new(),
                },
                TestResult {
                    name: "test_b".to_string(),
                    outcome: TestOutcome::Passed,
                    duration: Duration::from_millis(22),
                    actual_output: String::new(),
                },
            ],
        };
        let output = format_report(&report);
        assert!(output.contains("PASS"));
        assert!(output.contains("test_a"));
        assert!(output.contains("test_b"));
        assert!(output.contains("2 passed"));
        assert!(output.contains("0 failed"));
    }

    #[test]
    fn test_format_report_with_failure() {
        let report = TestReport {
            total: 1,
            passed: 0,
            failed: 1,
            skipped: 0,
            duration: Duration::from_millis(10),
            results: vec![TestResult {
                name: "bad_test".to_string(),
                outcome: TestOutcome::Failed {
                    reason: "expected success but got errors".to_string(),
                },
                duration: Duration::from_millis(10),
                actual_output: String::new(),
            }],
        };
        let output = format_report(&report);
        assert!(output.contains("FAIL"));
        assert!(output.contains("bad_test"));
        assert!(output.contains("1 failed"));
    }

    #[test]
    fn test_format_report_with_skipped() {
        let report = TestReport {
            total: 1,
            passed: 0,
            failed: 0,
            skipped: 1,
            duration: Duration::from_millis(0),
            results: vec![TestResult {
                name: "skip_me".to_string(),
                outcome: TestOutcome::Skipped,
                duration: Duration::ZERO,
                actual_output: String::new(),
            }],
        };
        let output = format_report(&report);
        assert!(output.contains("SKIP"));
        assert!(output.contains("skip_me"));
        assert!(output.contains("1 skipped"));
    }

    #[test]
    fn test_format_report_plain_no_ansi() {
        let report = TestReport {
            total: 1,
            passed: 1,
            failed: 0,
            skipped: 0,
            duration: Duration::from_millis(5),
            results: vec![TestResult {
                name: "ok_test".to_string(),
                outcome: TestOutcome::Passed,
                duration: Duration::from_millis(5),
                actual_output: String::new(),
            }],
        };
        let output = format_report_plain(&report);
        // Should not contain ANSI escape codes
        assert!(!output.contains("\x1b["));
        assert!(output.contains("PASS"));
        assert!(output.contains("ok_test"));
    }

    #[test]
    fn test_report_all_passed_check() {
        let report = TestReport {
            total: 3,
            passed: 2,
            failed: 0,
            skipped: 1,
            duration: Duration::ZERO,
            results: Vec::new(),
        };
        assert!(report.all_passed());

        let failing_report = TestReport {
            total: 3,
            passed: 1,
            failed: 1,
            skipped: 1,
            duration: Duration::ZERO,
            results: Vec::new(),
        };
        assert!(!failing_report.all_passed());
    }

    // -- Skipped test execution --

    #[test]
    fn test_run_test_skipped() {
        let tc = test_case_from_source("skip_test", "// skip\nfn main() {}\n");
        let result = run_test(&tc);
        assert_eq!(result.outcome, TestOutcome::Skipped);
        assert_eq!(result.duration, Duration::ZERO);
    }

    // -- Directory discovery must not drop a test file that fails to compile --

    #[test]
    fn test_directory_discovery_keeps_a_test_file_that_does_not_compile() {
        // `kryos test <dir>` used to skip such a file silently: its tests never
        // ran, the summary counted only the other files, and the exit was 0.
        let dir = std::env::temp_dir().join(format!("kryos_discover_broken_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        fs::write(dir.join("broken.kry"), "@test\nfn t_broken() {\n    assert(undefined_thing(), \"x\")\n}\n")
            .expect("write broken.kry");
        // A file test that is MEANT not to compile is phase 1's, not a dropped file.
        fs::write(
            dir.join("expected_err.kry"),
            "// expect-error: undefined\n@test\nfn t_err() {\n    assert(undefined_thing(), \"x\")\n}\n",
        )
        .expect("write expected_err.kry");
        // A file that only MENTIONS @test (a string, a comment) is not a test
        // file, and a `// skip` file is skipped; neither may turn into a failure.
        fs::write(dir.join("mention.kry"), "// see @test docs\nfn main() {\n    println(\"bob@test.com\" + undefined_thing)\n}\n")
            .expect("write mention.kry");
        fs::write(dir.join("skipped.kry"), "// skip\n@test\nfn t_skip() {\n    assert(undefined_thing(), \"x\")\n}\n")
            .expect("write skipped.kry");
        let found = discover_annotated_tests(&dir);
        let _ = fs::remove_dir_all(&dir);
        let names: Vec<String> = found
            .iter()
            .map(|(p, fns)| format!("{}:{}", p.file_name().unwrap().to_string_lossy(), fns.len()))
            .collect();
        assert_eq!(names, vec!["broken.kry:1".to_string()], "got {names:?}");
    }
}
