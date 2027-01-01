//! `kryos` - the Kryos programming language compiler CLI.
//!
//! Entry point that parses arguments with `clap` and delegates to
//! the appropriate command module.

#![allow(clippy::too_many_arguments)]

mod commands;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "kryos",
    version,
    about = "The Kryos programming language compiler",
    long_about = "Kryos is a capability-safe, ownership-aware language with\n\
                  Cranelift (debug) and LLVM (release) backends."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Compile a Kryos project or file
    Build {
        /// Source file or project directory
        #[arg(default_value = ".")]
        path: String,

        /// Build in release mode (LLVM backend, optimizations)
        #[arg(long)]
        release: bool,

        /// Override the codegen backend. Values: cranelift, llvm, wasm.
        /// If unset, uses cranelift for debug and llvm for release.
        #[arg(long, value_name = "NAME")]
        backend: Option<String>,

        /// Target triple (e.g. x86_64-unknown-linux-gnu)
        #[arg(long)]
        target: Option<String>,

        /// Output path
        #[arg(short, long)]
        output: Option<String>,

        /// Emit MIR instead of binary
        #[arg(long)]
        emit_mir: bool,

        /// Emit LLVM IR instead of binary
        #[arg(long)]
        emit_llvm: bool,

        /// Print verbose compiler internals
        #[arg(short, long)]
        verbose: bool,

        /// Skip ownership analysis (for self-host bootstrap)
        #[arg(long)]
        skip_ownership: bool,

        /// Enable Link-Time Optimization (cross-module inlining).
        /// Implied by --release. Disable with --no-lto.
        #[arg(long)]
        lto: bool,

        /// Force-disable LTO even in release builds.
        #[arg(long)]
        no_lto: bool,

        /// Emit DWARF debug info for gdb/lldb source-level debugging.
        #[arg(short = 'g', long)]
        debug_info: bool,

        /// Enable the cross-build artifact cache. Every build still parses
        /// and checks the program (including the capability check in this
        /// build's mode); the cache is consulted only after that accepts it,
        /// and a hit reuses the compiled output instead of generating code
        /// again. The key covers the source, every module file read, target,
        /// mode, output type and compiler version. The cache lives under
        /// `$KRYOS_CACHE_DIR` (or `$XDG_CACHE_HOME/kryos`,
        /// `$HOME/.cache/kryos`). Each entry carries an HMAC tag under a
        /// per-user key kept in the config dir (`$KRYOS_CACHE_KEY_FILE`, or
        /// `kryos/cache.key` under `$XDG_CONFIG_HOME`, `%APPDATA%` or
        /// `$HOME/.config`); an entry that does not verify is a miss and is
        /// deleted. Disable with --no-cache.
        #[arg(long)]
        cache: bool,

        /// Force-disable the cross-build artifact cache.
        #[arg(long)]
        no_cache: bool,

        /// Deny capability-gated builtins in unannotated functions.
        /// In strict mode, every function is checked as if it had an explicit
        /// `@capabilities(...)` annotation (the empty set unless declared),
        /// so a missing annotation no longer hides a `file_write` or
        /// `http_get` call. Equivalent to deny-by-default.
        #[arg(long)]
        strict_capabilities: bool,

        /// Capability enforcement mode: `permissive` | `inferred` | `strict`.
        /// Overrides the default (inferred) and `--strict-capabilities`. A
        /// project's `kryos.toml` `[capabilities] mode` is honoured when this
        /// is unset.
        #[arg(long, value_name = "MODE")]
        capabilities_mode: Option<String>,

        /// Diagnostic format: `human` (default, stderr) or `json` (one JSON
        /// object per line on stdout, then a summary line; see
        /// docs/commands.md "Machine-readable diagnostics").
        #[arg(long, value_name = "FORMAT", default_value = "human")]
        message_format: String,

        /// Same as `--message-format=json`.
        #[arg(long)]
        json: bool,
    },

    /// Compile and run a Kryos file
    Run {
        /// Source file (.kry) or project directory to run. Defaults to the
        /// current directory, which must contain a kryos.toml project.
        #[arg(default_value = ".")]
        file: String,

        /// Print compile + exec + total timings after the program exits.
        #[arg(long)]
        time: bool,

        /// Deny capability-gated builtins in unannotated functions.
        /// See `kryos build --help` for the full description.
        #[arg(long)]
        strict_capabilities: bool,

        /// Capability enforcement mode: `permissive` (only annotated functions
        /// enforce), `inferred` (deny-by-default at the boundary; the default),
        /// or `strict` (every function must declare). Overrides
        /// `--strict-capabilities`. Place before the source file.
        #[arg(long, value_name = "MODE")]
        capabilities_mode: Option<String>,

        /// Diagnostic format: `human` (default) or `json` (compile
        /// diagnostics and a summary line as JSON on stdout, before the
        /// program's own output). Place before the source file.
        #[arg(long, value_name = "FORMAT", default_value = "human")]
        message_format: String,

        /// Same as `--message-format=json`. Place before the source file.
        #[arg(long)]
        json: bool,

        /// Arguments to pass to the program
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },

    /// Type-check without compiling
    Check {
        /// Source file or project directory
        #[arg(default_value = ".")]
        path: String,

        /// Skip ownership analysis (for self-host bootstrap)
        #[arg(long)]
        skip_ownership: bool,

        /// Watch the file/directory and re-check on every save.
        #[arg(long)]
        watch: bool,

        /// Deny capability-gated builtins in unannotated functions.
        /// See `kryos build --help` for the full description.
        #[arg(long)]
        strict_capabilities: bool,

        /// Capability enforcement mode: `permissive` (only annotated functions
        /// enforce), `inferred` (deny-by-default at the boundary; helpers are
        /// inferred), or `strict` (every function must declare). Overrides
        /// `--strict-capabilities`. Defaults to `permissive`.
        #[arg(long, value_name = "MODE")]
        capabilities_mode: Option<String>,

        /// Diagnostic format: `human` (default, stderr) or `json` (one JSON
        /// object per line on stdout, then a summary line).
        #[arg(long, value_name = "FORMAT", default_value = "human")]
        message_format: String,

        /// Same as `--message-format=json`.
        #[arg(long)]
        json: bool,

        /// Print the capability row of every function and actor handler
        /// (`fn main = {fs:read}`), sorted, on stdout. The exit code is the
        /// check's own. `KRYOS_ROW_TRACE=1` prints the same report to stderr.
        #[arg(long)]
        dump_cap_types: bool,

        /// After a clean check, prove the `@requires` / `@ensures` /
        /// `@invariant` contracts with Z3 (`KRYOS_Z3`, else `z3` on PATH). A
        /// refuted contract is E0560 (exit 1); one Z3 cannot decide is
        /// W0560 (exit code unaffected).
        #[arg(long)]
        verify: bool,

        /// Z3 time limit per obligation, in milliseconds.
        #[arg(long, value_name = "MS", default_value_t = 5000)]
        verify_timeout: u64,

        /// Print the `--verify` results as one JSON array on stdout
        /// (implies `--verify`).
        #[arg(long)]
        verify_json: bool,
    },

    /// Evaluate a one-liner expression (wraps in fn main and runs)
    Eval {
        /// Expression / statements to evaluate. Multiple tokens are joined
        /// with spaces. Use `;` to separate statements (rewritten to newlines).
        #[arg(trailing_var_arg = true)]
        expr: Vec<String>,

        /// Print the generated source before running.
        #[arg(long, short = 'v')]
        show_source: bool,
    },

    /// Interactive REPL
    Repl {
        /// Capabilities the session may use, comma-separated (e.g.
        /// `--allow fs:read,net:http`). A session starts with none, like an
        /// unannotated `main`; `:allow <cap>` grants more at the prompt.
        #[arg(long, value_delimiter = ',')]
        allow: Vec<String>,
    },

    /// Run tests in the current project
    Test {
        /// Filter test names by substring (positional). If `--exact` is set,
        /// only tests whose name exactly equals this value are run.
        #[arg(value_name = "FILTER")]
        filter_pos: Option<String>,

        /// Filter test names by substring (kept for backwards compatibility;
        /// equivalent to the positional FILTER argument).
        #[arg(long, value_name = "PATTERN")]
        filter: Option<String>,

        /// Match the filter exactly (not as a substring).
        #[arg(long)]
        exact: bool,

        /// Show output captured from passing tests (cargo-test parity).
        #[arg(long = "nocapture")]
        nocapture: bool,

        /// Report format. `pretty` (default) prints a human-readable colored
        /// summary; `json` prints one JSON event per line for CI consumption.
        #[arg(long, value_name = "FORMAT", default_value = "pretty")]
        format: String,

        /// List discovered test names and exit, one per line.
        #[arg(long)]
        list: bool,

        /// Path to a `.kry` file or directory to search for tests. When omitted,
        /// `kryos test` looks for a `tests/` directory and falls back to `.`.
        #[arg(long, value_name = "PATH")]
        path: Option<String>,

        /// Deny capability-gated builtins in unannotated functions (same as
        /// `kryos build --strict-capabilities`).
        #[arg(long)]
        strict_capabilities: bool,

        /// Capability enforcement mode: `permissive`, `inferred`, or `strict`.
        /// Defaults to `inferred` - the same deny-by-default `check`/`run`/
        /// `build` use - so `kryos test` catches capability regressions.
        #[arg(long, value_name = "MODE")]
        capabilities_mode: Option<String>,
    },

    /// Function-level coverage report (runs `kryos test` with profiling)
    Coverage {
        /// Project directory (default: cwd).
        #[arg(value_name = "PATH")]
        path: Option<String>,

        /// Output format: pretty (default) or json.
        #[arg(long, value_name = "FORMAT", default_value = "pretty")]
        format: String,
    },

    /// Multi-package workspace orchestration
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },

    /// Manage user-level Kryos configuration
    Config {
        #[command(subcommand)]
        action: ConfigSubcmd,
    },

    /// Show project metadata + source statistics
    Info {
        /// Project directory (default: cwd).
        #[arg(value_name = "PATH")]
        path: Option<String>,
    },

    /// Print a friendly first-run welcome banner with example workflow
    Welcome,

    /// Print the Kryos syntax cheatsheet to stdout
    Cheat,

    /// Auto-generate a markdown changelog from git tags
    Changelog {
        /// Limit to the latest N tags. Default: all.
        #[arg(long, value_name = "N")]
        last: Option<usize>,

        /// Print only the section for this tag (relative to previous tag).
        #[arg(long, value_name = "TAG")]
        since: Option<String>,
    },

    /// Compare two Kryos source files semantically (added/removed/modified decls)
    Diff {
        /// First source file.
        a: String,
        /// Second source file.
        b: String,
    },

    /// Build a deterministic .tar archive of the current project
    Pack {
        /// Project directory (default: cwd).
        #[arg(value_name = "PATH")]
        path: Option<String>,

        /// Output file path. Default: <name>-<version>.tar in the project root.
        #[arg(short, long, value_name = "FILE")]
        output: Option<String>,
    },

    /// Diagnose toolchain installation
    Doctor {
        /// Verbose output (show full paths and version banners).
        #[arg(long)]
        verbose: bool,
    },

    /// Show the project's dependency tree
    Tree {
        /// Project directory (default: cwd).
        #[arg(value_name = "PATH")]
        path: Option<String>,

        /// Show transitive dependencies via path-resolved sub-manifests.
        #[arg(long)]
        transitive: bool,
    },

    /// Watch a file and auto-rebuild on changes
    Watch {
        /// File to watch.
        file: String,

        /// Poll interval in milliseconds (default 250).
        #[arg(long, value_name = "MS")]
        interval: Option<u64>,

        /// Action on change: "run" (default) or "check".
        #[arg(long, value_name = "ACTION", default_value = "run")]
        run: String,
    },

    /// Remove build artifacts (target/, *.exe, *.pdb, *.o, *.ll, *.wasm, kryos.lock)
    Clean {
        /// Project directory (default: cwd).
        #[arg(value_name = "PATH")]
        path: Option<String>,

        /// Print what would be removed without removing.
        #[arg(long)]
        dry_run: bool,
    },

    /// Run a Kryos program with verbose function-entry/exit tracing
    Trace {
        /// File to execute via the JIT.
        file: String,

        /// Optional args passed to the program (after `--`).
        #[arg(last = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Run a Kryos program with call-count profiling
    Profile {
        /// File to execute.
        file: String,

        /// Optional args passed to the program (after `--`).
        #[arg(last = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Generate a new Kryos project from a template
    New {
        /// Project name (also the directory name).
        name: String,

        /// Template: cli (default), http, lib, agent.
        #[arg(long, value_name = "TEMPLATE", default_value = "cli")]
        template: String,

        /// Parent directory in which to create the project. Default: cwd.
        #[arg(long, value_name = "PATH")]
        path: Option<String>,
    },

    /// Lint Kryos source for stylistic + correctness issues
    Lint {
        /// Path to lint (file or directory). Default: current directory.
        #[arg(value_name = "PATH")]
        path: Option<String>,

        /// Output format: pretty (default) or json.
        #[arg(long, value_name = "FORMAT", default_value = "pretty")]
        format: String,

        /// Only enable these lint codes (comma-separated, e.g. L001,L003).
        #[arg(long, value_delimiter = ',')]
        enable: Vec<String>,

        /// Disable these lint codes (comma-separated).
        #[arg(long, value_delimiter = ',')]
        disable: Vec<String>,

        /// Exit non-zero if any lint diagnostic is emitted (CI mode).
        #[arg(long)]
        strict: bool,
    },

    /// Audit the project: capability usage, extern surface, secret patterns
    Audit {
        /// Path to audit. Default: current directory.
        #[arg(value_name = "PATH")]
        path: Option<String>,

        /// Output format: pretty (default) or json.
        #[arg(long, value_name = "FORMAT", default_value = "pretty")]
        format: String,
    },

    /// Emit a per-function capability manifest for a Kryos source tree
    Manifest {
        /// Source file or project directory. Default: current directory.
        #[arg(value_name = "PATH")]
        path: Option<String>,

        /// Emit the capability manifest (currently the only manifest type).
        #[arg(long)]
        caps: bool,

        /// Output format: json (default) or pretty.
        #[arg(long, value_name = "FORMAT", default_value = "json")]
        format: String,

        /// Include unannotated functions as capabilities=[] in the output.
        #[arg(long)]
        strict: bool,

        /// Write manifest to FILE instead of stdout.
        #[arg(short, long, value_name = "FILE")]
        output: Option<String>,

        /// Exit 1 if any function has one of these capabilities (comma-separated).
        #[arg(long, value_delimiter = ',', value_name = "CAP")]
        deny: Vec<String>,

        /// Type-check each file and list every function with the capabilities
        /// the checker infers for it (unannotated ones included).
        #[arg(long)]
        inferred: bool,
    },

    /// Semantic diff of two capability manifests (changed capabilities,
    /// sinks and public signatures). Exit 1 when authority widened, 2 on bad
    /// input.
    #[command(name = "manifest-diff")]
    ManifestDiff {
        /// Manifest of the base revision (`kryos manifest --caps --inferred`).
        #[arg(value_name = "BASE")]
        base: String,

        /// Manifest of the head revision.
        #[arg(value_name = "HEAD")]
        head: String,

        /// Output format: markdown (default, PR-ready) or json.
        #[arg(long, value_name = "FORMAT", default_value = "markdown")]
        format: String,
    },

    /// Run `@bench`-annotated micro-benchmarks
    Bench {
        /// Filter bench names by substring (positional).
        #[arg(value_name = "FILTER")]
        filter_pos: Option<String>,

        /// Match the filter exactly (not as a substring).
        #[arg(long)]
        exact: bool,

        /// Warmup iterations before each measurement run.
        #[arg(long, value_name = "N")]
        warmup: Option<usize>,

        /// Measurement iterations per bench function.
        #[arg(long, value_name = "N")]
        measure: Option<usize>,

        /// Path to a `.kry` file or directory. Defaults to `benches/`,
        /// falling back to `tests/`, then the current directory.
        #[arg(long, value_name = "PATH")]
        path: Option<String>,
    },

    /// Format source files
    Fmt {
        /// Files to format (default: all .kry files in project)
        files: Vec<String>,

        /// Check formatting without modifying files
        #[arg(long)]
        check: bool,
    },

    /// Generate documentation from source files
    Doc {
        /// Files to generate documentation for (default: all .kry files)
        files: Vec<String>,

        /// Output directory for rendered files (default: stdout)
        #[arg(short, long)]
        output: Option<String>,

        /// Emit HTML instead of markdown
        #[arg(long)]
        html: bool,
    },

    /// Generate docs and serve them over HTTP on 127.0.0.1:8088
    DocServe {
        /// Files to document (default: all .kry files in cwd)
        files: Vec<String>,

        /// Bind address (default 127.0.0.1:8088)
        #[arg(long, value_name = "ADDR")]
        address: Option<String>,
    },

    /// Generate Kryos bindings from C header files
    Bindgen {
        /// C header file to process
        header: String,

        /// Output file (default: stdout)
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Package management
    Pkg {
        #[command(subcommand)]
        action: PkgAction,
    },

    /// Start the language server (LSP)
    Lsp,

    /// Start the source-level debugger (Debug Adapter Protocol over stdio)
    Dap,

    /// Show a long-form explanation for an error code (like `rustc --explain`).
    ///
    /// Pass an error code (e.g. `E0100`) to read its article, or `--list`
    /// to see every code that has an explanation.
    Explain {
        /// Error code (e.g. E0100). Omit to list every code with an explanation.
        #[arg(default_value = "list")]
        code: String,

        /// List all error codes that have a long-form explanation.
        #[arg(long, short)]
        list: bool,
    },

    /// Print detailed version and build information
    Version,
}

#[derive(Subcommand)]
enum ConfigSubcmd {
    /// Get a single config value.
    Get { key: String },
    /// Set a config value.
    Set { key: String, value: String },
    /// Unset a config value.
    Unset { key: String },
    /// List all set config values.
    List,
    /// Print the config file path.
    Path,
}

#[derive(Subcommand)]
enum WorkspaceAction {
    /// List workspace member packages.
    List {
        #[arg(long, value_name = "PATH")]
        root: Option<String>,
    },

    /// Run `kryos check` over every workspace member.
    Check {
        #[arg(long, value_name = "PATH")]
        root: Option<String>,
    },

    /// Run `kryos test` over every workspace member.
    Test {
        #[arg(long, value_name = "PATH")]
        root: Option<String>,
    },
}

#[derive(Subcommand)]
enum PkgAction {
    /// Initialize a new Kryos project
    Init {
        /// Project name (default: current directory name)
        name: Option<String>,
    },

    /// Add a dependency to kryos.toml
    Add {
        /// Dependency specifier (e.g. github:kryos-lang/serde@^1.0.0)
        dependency: String,
    },

    /// Remove a dependency from kryos.toml
    Remove {
        /// Dependency name to remove
        dependency: String,
    },

    /// Update dependencies to latest compatible versions
    Update,

    /// Resolve and fetch all dependencies
    Install,

    /// Regenerate the lock file
    Lock,

    /// Package and publish to the registry
    Publish,

    /// Show the capability badge of a package's latest registry version
    Show {
        /// Package name
        name: String,
    },

    /// Audit capability escalation between the two latest registry versions
    Audit {
        /// Package name
        name: String,
        /// Fail on ANY new capability, not just dangerous ones (ffi/process)
        #[arg(long)]
        strict: bool,
    },

    /// Generate a capability badge (target/caps.json) for a project
    Badge {
        /// Project path (default: current directory)
        path: Option<String>,
    },

    /// Search the registry for packages
    Search {
        /// Search query (substring match)
        query: String,
    },

    /// Show package info from the registry
    Info {
        /// Package name
        name: String,
    },

    /// Sync the registry index
    Sync,

    /// List locked packages with newer versions available
    Outdated,

    /// List first-party / local packages discovered under `packages/` (or a
    /// custom directory).
    ListLocal {
        /// Root directory to scan. Default: `./packages`.
        #[arg(long, value_name = "PATH")]
        root: Option<String>,
    },
}

fn main() {
    // Run the whole CLI on a worker thread with a large stack (the reserve
    // is virtual address space, not committed memory). The compiler phases
    // (parser, checker, capabilities, MIR, codegen) recurse with the nesting
    // of the input program; the parser caps that nesting (E0010), but the
    // default 1 MiB main-thread stack leaves no headroom under the cap.
    let worker = std::thread::Builder::new()
        .name("kryos-main".into())
        .stack_size(256 * 1024 * 1024)
        .spawn(real_main)
        .expect("failed to spawn main worker thread");
    if worker.join().is_err() {
        // A panic inside real_main already printed its message.
        std::process::exit(101);
    }
}

fn real_main() {
    // Install the always-on stack-overflow reporter on THIS thread (the
    // kryos-main worker that runs user code). A JIT'd program with unbounded
    // recursion may never allocate, so the lazy install at kryos_alloc never
    // fires -- it died silently with a bare exit code and no diagnostic.
    kryos_rt::fault::install();
    let cli = Cli::parse();

    let result = match cli.command {
        Commands::Build {
            path,
            release,
            backend,
            target,
            output,
            emit_mir,
            emit_llvm,
            verbose,
            skip_ownership,
            lto,
            no_lto,
            debug_info,
            cache,
            no_cache,
            strict_capabilities,
            capabilities_mode,
            message_format,
            json,
        } => {
            let json = commands::json_requested(&message_format, json);
            // --no-lto wins over both --lto and the release-implied LTO default.
            let effective_lto = if no_lto { false } else { lto };
            // --no-cache wins over --cache and the KRYOS_CACHE env var.
            // Otherwise: explicit --cache flag, or KRYOS_CACHE=1, opts in.
            let env_opt_in = std::env::var("KRYOS_CACHE")
                .map(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
                .unwrap_or(false);
            let effective_cache = if no_cache { false } else { cache || env_opt_in };
            let cap_mode = match capabilities_mode.as_deref() {
                Some(s) => match kryos_driver::CapabilityMode::from_str(s) {
                    Some(m) => Some(m),
                    None => {
                        eprintln!(
                            "error: unknown --capabilities-mode `{s}` (expected permissive | inferred | strict)"
                        );
                        std::process::exit(2);
                    }
                },
                None => None,
            };
            commands::build::execute(
                &path,
                release,
                backend.as_deref(),
                target.as_deref(),
                output.as_deref(),
                emit_mir,
                emit_llvm,
                verbose,
                skip_ownership,
                effective_lto,
                debug_info,
                effective_cache,
                strict_capabilities,
                cap_mode,
                json,
            )
        }

        Commands::Run {
            file,
            args,
            time,
            strict_capabilities,
            capabilities_mode,
            message_format,
            json,
        } => {
            let json = commands::json_requested(&message_format, json);
            // Same resolution as `check`/`build`: explicit --capabilities-mode
            // wins, then --strict-capabilities, else deny-by-default (Inferred).
            let cap_mode = match capabilities_mode.as_deref() {
                Some(s) => match kryos_driver::CapabilityMode::from_str(s) {
                    Some(m) => m,
                    None => {
                        eprintln!(
                            "error: unknown --capabilities-mode `{s}` (expected permissive | inferred | strict)"
                        );
                        std::process::exit(2);
                    }
                },
                None if strict_capabilities => kryos_driver::CapabilityMode::Strict,
                None => kryos_driver::CapabilityMode::Inferred,
            };
            commands::run::execute_with(&file, &args, time, cap_mode, json)
        }

        Commands::Check {
            path,
            skip_ownership,
            watch,
            strict_capabilities,
            capabilities_mode,
            message_format,
            json,
            dump_cap_types,
            verify,
            verify_timeout,
            verify_json,
        } => {
            let json = commands::json_requested(&message_format, json);
            let verify = verify || verify_json;
            // Resolve the enforcement mode: explicit --capabilities-mode wins,
            // then --strict-capabilities, else the default (permissive for now).
            let cap_mode = match capabilities_mode.as_deref() {
                Some(s) => match kryos_driver::CapabilityMode::from_str(s) {
                    Some(m) => m,
                    None => {
                        eprintln!(
                            "error: unknown --capabilities-mode `{s}` (expected permissive | inferred | strict)"
                        );
                        std::process::exit(2);
                    }
                },
                None if strict_capabilities => kryos_driver::CapabilityMode::Strict,
                // Deny-by-default: the bare-compiler default is now Inferred.
                // (A project's kryos.toml `[capabilities] mode` is honoured for
                // `kryos check <dir>`; `--capabilities-mode=permissive` opts out.)
                None => kryos_driver::CapabilityMode::Inferred,
            };
            if watch {
                commands::check::execute_watch(&path, skip_ownership, cap_mode, json)
            } else {
                if dump_cap_types {
                    kryos_driver::request_cap_type_report();
                }
                let result = commands::check::execute_fmt(&path, skip_ownership, cap_mode, json);
                if dump_cap_types {
                    for line in kryos_driver::take_cap_type_report() {
                        println!("{line}");
                    }
                }
                match (verify, result) {
                    (true, Ok(())) => {
                        let opts = commands::verify::VerifyOptions { timeout_ms: verify_timeout, json: verify_json, cap_mode };
                        match commands::verify::execute(&path, &opts) {
                            Ok(true) => std::process::exit(1),
                            Ok(false) => Ok(()),
                            Err(e) => Err(e),
                        }
                    }
                    (_, r) => r,
                }
            }
        }

        Commands::Eval { expr, show_source } => commands::eval_cmd::execute(
            commands::eval_cmd::from_argv(expr, show_source),
        ),

        Commands::Repl { allow } => commands::repl::execute(allow),

        Commands::Test {
            filter_pos,
            filter,
            exact,
            nocapture,
            format,
            list,
            path,
            strict_capabilities,
            capabilities_mode,
        } => {
            // Positional FILTER takes precedence over --filter; otherwise fall back.
            // Special case: if filter_pos points to an existing path on disk and
            // --path was not given, treat it as the path. This lets users run
            // `kryos test path/to/file.kry` or `kryos test path/to/dir/` directly.
            let (chosen_path, chosen_filter) = match (filter_pos, path) {
                (Some(p), None) if std::path::Path::new(&p).exists() => (Some(p), filter),
                (fp, p) => (p, fp.or(filter)),
            };
            // Resolve capability mode: explicit --capabilities-mode wins, then
            // --strict-capabilities, else the toolchain default (inferred).
            let cap_mode = match capabilities_mode.as_deref() {
                Some(m) => match kryos_driver::CapabilityMode::from_str(m) {
                    Some(mode) => mode,
                    None => {
                        eprintln!(
                            "error: unknown --capabilities-mode `{m}` (expected permissive | inferred | strict)"
                        );
                        std::process::exit(2);
                    }
                },
                None if strict_capabilities => kryos_driver::CapabilityMode::Strict,
                None => kryos_driver::CapabilityMode::Inferred,
            };
            match format.as_str() {
                "pretty" | "json" => {
                    let fmt = if format == "json" {
                        commands::test_cmd::OutputFormat::Json
                    } else {
                        commands::test_cmd::OutputFormat::Pretty
                    };
                    commands::test_cmd::execute(commands::test_cmd::TestOptions {
                        filter: chosen_filter,
                        exact,
                        nocapture,
                        format: fmt,
                        list,
                        path: chosen_path,
                        capability_mode: cap_mode,
                    })
                }
                other => Err(format!(
                    "unknown --format value '{}': expected 'pretty' or 'json'",
                    other
                )),
            }
        }

        Commands::Coverage { path, format } => {
            commands::coverage_cmd::execute(commands::coverage_cmd::CoverageOptions {
                path,
                format,
            })
        }

        Commands::Workspace { action } => {
            use commands::workspace_cmd::{WorkspaceAction as A, WorkspaceOptions};
            let (act, root) = match action {
                WorkspaceAction::List { root } => (A::List, root),
                WorkspaceAction::Check { root } => (A::Check, root),
                WorkspaceAction::Test { root } => (A::Test, root),
            };
            commands::workspace_cmd::execute(WorkspaceOptions { action: act, root })
        }

        Commands::Config { action } => {
            use commands::config_cmd::ConfigAction as A;
            let a = match action {
                ConfigSubcmd::Get { key } => A::Get { key },
                ConfigSubcmd::Set { key, value } => A::Set { key, value },
                ConfigSubcmd::Unset { key } => A::Unset { key },
                ConfigSubcmd::List => A::List,
                ConfigSubcmd::Path => A::Path,
            };
            commands::config_cmd::execute(a)
        }

        Commands::Info { path } => {
            commands::info_cmd::execute(commands::info_cmd::InfoOptions { path })
        }

        Commands::Welcome => commands::welcome_cmd::execute(),
        Commands::Cheat => commands::cheat_cmd::execute(),

        Commands::Changelog { last, since } => {
            commands::changelog_cmd::execute(commands::changelog_cmd::ChangelogOptions {
                last,
                since,
            })
        }

        Commands::Pack { path, output } => {
            commands::pack_cmd::execute(commands::pack_cmd::PackOptions { path, output })
        }

        Commands::Diff { a, b } => {
            commands::diff_cmd::execute(commands::diff_cmd::DiffOptions { a, b })
        }

        Commands::Doctor { verbose } => {
            commands::doctor_cmd::execute(commands::doctor_cmd::DoctorOptions { verbose })
        }

        Commands::Tree { path, transitive } => {
            commands::tree_cmd::execute(commands::tree_cmd::TreeOptions { path, transitive })
        }

        Commands::Watch { file, interval, run } => {
            commands::watch_cmd::execute(commands::watch_cmd::WatchOptions {
                file,
                interval_ms: interval,
                run,
            })
        }

        Commands::Clean { path, dry_run } => {
            commands::clean_cmd::execute(commands::clean_cmd::CleanOptions {
                path,
                dry_run,
            })
        }

        Commands::Trace { file, args } => commands::trace_cmd::execute(&file, &args),

        Commands::Profile { file, args } => commands::profile_cmd::execute(&file, &args),

        Commands::New { name, template, path } => {
            commands::new_cmd::execute(commands::new_cmd::NewOptions {
                name,
                template,
                path,
            })
        }

        Commands::Lint { path, format, enable, disable, strict } => {
            commands::lint_cmd::execute(commands::lint_cmd::LintOptions {
                path,
                format,
                enable,
                disable,
                strict,
            })
        }

        Commands::Audit { path, format } => {
            commands::audit_cmd::execute(commands::audit_cmd::AuditOptions {
                path,
                format,
            })
        }

        Commands::Manifest { path, caps: _, format, strict, output, deny, inferred } => {
            commands::manifest_cmd::execute(commands::manifest_cmd::ManifestOptions {
                path,
                format,
                strict,
                output,
                deny,
                inferred,
            })
        }

        Commands::ManifestDiff { base, head, format } => {
            commands::manifest_diff::execute(commands::manifest_diff::ManifestDiffOptions {
                base,
                head,
                format,
            })
        }

        Commands::Bench {
            filter_pos,
            exact,
            warmup,
            measure,
            path,
        } => {
            let (chosen_path, chosen_filter) = match (filter_pos, path) {
                (Some(p), None) if std::path::Path::new(&p).exists() => (Some(p), None),
                (fp, p) => (p, fp),
            };
            commands::bench_cmd::execute(commands::bench_cmd::BenchCliOptions {
                filter: chosen_filter,
                exact,
                warmup,
                measure,
                path: chosen_path,
            })
        }

        Commands::Fmt { files, check } => commands::fmt::execute(&files, check),

        Commands::Doc {
            files,
            output,
            html,
        } => commands::doc::execute(&files, output.as_deref(), html),

        Commands::DocServe { files, address } => {
            commands::doc_serve_cmd::execute(commands::doc_serve_cmd::DocServeOptions {
                files,
                address,
            })
        }

        Commands::Bindgen { header, output } => {
            commands::bindgen::execute(&header, output.as_deref())
        }

        Commands::Pkg { action } => match action {
            PkgAction::Init { name } => commands::pkg::init(name.as_deref()),
            PkgAction::Add { dependency } => commands::pkg::add(&dependency),
            PkgAction::Remove { dependency } => commands::pkg::remove(&dependency),
            PkgAction::Update => commands::pkg::update(),
            PkgAction::Install => commands::pkg::install(),
            PkgAction::Lock => commands::pkg::lock(),
            PkgAction::Publish => commands::pkg::publish(),
            PkgAction::Show { name } => commands::caps_badge::show(&name),
            PkgAction::Audit { name, strict } => commands::caps_badge::audit(&name, strict),
            PkgAction::Badge { path } => commands::caps_badge::badge(path.as_deref()),
            PkgAction::Search { query } => commands::pkg::search(&query),
            PkgAction::Info { name } => commands::pkg::info(&name),
            PkgAction::Sync => commands::pkg::sync(),
            PkgAction::Outdated => commands::pkg::outdated(),
            PkgAction::ListLocal { root } => commands::pkg::list_local(root.as_deref()),
        },

        Commands::Lsp => commands::lsp::execute(),

        Commands::Dap => commands::dap::execute(),

        Commands::Explain { code, list } => {
            if list {
                commands::explain::execute("list")
            } else {
                commands::explain::execute(&code)
            }
        }

        Commands::Version => {
            commands::version::execute();
            Ok(())
        }
    };

    if let Err(e) = result {
        // A JSON stream ends with a summary even when the command failed
        // before compiling (no such file, no kryos.toml).
        commands::finish_json_stream_with_error(&e);
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::Parser;

    /// Verify that clap parsing works for the build command with defaults.
    #[test]
    fn parse_build_default() {
        let cli = Cli::try_parse_from(["kryos", "build"]).unwrap();
        match cli.command {
            super::Commands::Build { path, release, .. } => {
                assert_eq!(path, ".");
                assert!(!release);
            }
            _ => panic!("expected Build command"),
        }
    }

    /// Verify build with all flags.
    #[test]
    fn parse_build_all_flags() {
        let cli = Cli::try_parse_from([
            "kryos",
            "build",
            "src/main.kry",
            "--release",
            "--target",
            "x86_64-unknown-linux-gnu",
            "-o",
            "out/main",
            "--emit-mir",
            "--verbose",
        ])
        .unwrap();
        match cli.command {
            super::Commands::Build {
                path,
                release,
                target,
                output,
                emit_mir,
                emit_llvm,
                verbose,
                ..
            } => {
                assert_eq!(path, "src/main.kry");
                assert!(release);
                assert_eq!(target.as_deref(), Some("x86_64-unknown-linux-gnu"));
                assert_eq!(output.as_deref(), Some("out/main"));
                assert!(emit_mir);
                assert!(!emit_llvm);
                assert!(verbose);
            }
            _ => panic!("expected Build command"),
        }
    }

    #[test]
    fn parse_run() {
        let cli = Cli::try_parse_from(["kryos", "run", "hello.kry", "--", "arg1", "arg2"]).unwrap();
        match cli.command {
            super::Commands::Run { file, args, .. } => {
                assert_eq!(file, "hello.kry");
                assert_eq!(args, vec!["arg1", "arg2"]);
            }
            _ => panic!("expected Run command"),
        }
    }

    #[test]
    fn parse_check() {
        let cli = Cli::try_parse_from(["kryos", "check"]).unwrap();
        match cli.command {
            super::Commands::Check { path, .. } => assert_eq!(path, "."),
            _ => panic!("expected Check command"),
        }
    }

    #[test]
    fn parse_repl() {
        let cli = Cli::try_parse_from(["kryos", "repl"]).unwrap();
        match cli.command {
            super::Commands::Repl { allow } => assert!(allow.is_empty()),
            _ => panic!("expected Repl"),
        }
    }

    #[test]
    fn parse_repl_allow() {
        let cli = Cli::try_parse_from(["kryos", "repl", "--allow", "fs:read,net:http"]).unwrap();
        match cli.command {
            super::Commands::Repl { allow } => assert_eq!(allow, vec!["fs:read", "net:http"]),
            _ => panic!("expected Repl"),
        }
    }

    #[test]
    fn parse_test_with_filter() {
        let cli = Cli::try_parse_from(["kryos", "test", "--filter", "math"]).unwrap();
        match cli.command {
            super::Commands::Test {
                filter_pos,
                filter,
                exact,
                nocapture,
                format,
                list,
                ..
            } => {
                assert_eq!(filter.as_deref(), Some("math"));
                assert!(filter_pos.is_none());
                assert!(!exact);
                assert!(!nocapture);
                assert_eq!(format, "pretty");
                assert!(!list);
            }
            _ => panic!("expected Test command"),
        }
    }

    #[test]
    fn parse_test_positional_filter() {
        let cli = Cli::try_parse_from(["kryos", "test", "math"]).unwrap();
        match cli.command {
            super::Commands::Test { filter_pos, .. } => {
                assert_eq!(filter_pos.as_deref(), Some("math"))
            }
            _ => panic!("expected Test command"),
        }
    }

    #[test]
    fn parse_test_nocapture_exact_json() {
        let cli = Cli::try_parse_from([
            "kryos",
            "test",
            "my_test",
            "--exact",
            "--nocapture",
            "--format",
            "json",
        ])
        .unwrap();
        match cli.command {
            super::Commands::Test {
                filter_pos,
                exact,
                nocapture,
                format,
                ..
            } => {
                assert_eq!(filter_pos.as_deref(), Some("my_test"));
                assert!(exact);
                assert!(nocapture);
                assert_eq!(format, "json");
            }
            _ => panic!("expected Test command"),
        }
    }

    #[test]
    fn parse_test_list() {
        let cli = Cli::try_parse_from(["kryos", "test", "--list"]).unwrap();
        match cli.command {
            super::Commands::Test { list, .. } => assert!(list),
            _ => panic!("expected Test command"),
        }
    }

    #[test]
    fn parse_fmt() {
        let cli = Cli::try_parse_from(["kryos", "fmt", "a.kry", "b.kry"]).unwrap();
        match cli.command {
            super::Commands::Fmt { files, check } => {
                assert_eq!(files, vec!["a.kry", "b.kry"]);
                assert!(!check);
            }
            _ => panic!("expected Fmt command"),
        }
    }

    #[test]
    fn parse_fmt_check() {
        let cli = Cli::try_parse_from(["kryos", "fmt", "--check"]).unwrap();
        match cli.command {
            super::Commands::Fmt { files, check } => {
                assert!(files.is_empty());
                assert!(check);
            }
            _ => panic!("expected Fmt command"),
        }
    }

    #[test]
    fn parse_bindgen() {
        let cli = Cli::try_parse_from(["kryos", "bindgen", "stdio.h", "-o", "stdio.kry"]).unwrap();
        match cli.command {
            super::Commands::Bindgen { header, output } => {
                assert_eq!(header, "stdio.h");
                assert_eq!(output.as_deref(), Some("stdio.kry"));
            }
            _ => panic!("expected Bindgen command"),
        }
    }

    #[test]
    fn parse_pkg_init() {
        let cli = Cli::try_parse_from(["kryos", "pkg", "init", "my-project"]).unwrap();
        match cli.command {
            super::Commands::Pkg {
                action: super::PkgAction::Init { name },
            } => assert_eq!(name.as_deref(), Some("my-project")),
            _ => panic!("expected Pkg Init"),
        }
    }

    #[test]
    fn parse_pkg_add() {
        let cli =
            Cli::try_parse_from(["kryos", "pkg", "add", "github:kryos-lang/serde@^1.0.0"]).unwrap();
        match cli.command {
            super::Commands::Pkg {
                action: super::PkgAction::Add { dependency },
            } => assert_eq!(dependency, "github:kryos-lang/serde@^1.0.0"),
            _ => panic!("expected Pkg Add"),
        }
    }

    #[test]
    fn parse_lsp() {
        let cli = Cli::try_parse_from(["kryos", "lsp"]).unwrap();
        assert!(matches!(cli.command, super::Commands::Lsp));
    }

    #[test]
    fn parse_version() {
        let cli = Cli::try_parse_from(["kryos", "version"]).unwrap();
        assert!(matches!(cli.command, super::Commands::Version));
    }
}
