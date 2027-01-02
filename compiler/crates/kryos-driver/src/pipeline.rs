//! Compilation pipeline - orchestrates the full source-to-binary flow.
//!
//! The pipeline runs each compiler pass in sequence, collecting diagnostics
//! at every stage and bailing out early if errors are found.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use kryos_capabilities::CapabilityMode;
use kryos_errors::{Diagnostic, SourceMap};
use kryos_lexer::Lexer;
use kryos_mir::MirModule;
use kryos_ownership::analyze_ownership;
use kryos_parser::{parse, parse_with_diagnostics};
use kryos_types::{check_capabilities_qualified, type_check_elaborated_receivers};

use crate::build_cache::{self, CacheContext, CacheKey};
use crate::config::{BuildConfig, BuildMode, OutputType};
use crate::resolve;

/// Raw-memory gate over the user's own code: the ROOT module plus every
/// non-stdlib module in its import graph.
///
/// The root module alone was not enough. An unannotated `pub fn` in an
/// imported user module (or in a package dependency) used `str_to_ptr` +
/// `ptr_byte_at` and passed every mode, which is the escape
/// `tests/security/cap_escape_raw_memory.kry` exists to stop, one `use` away
/// (`tests/security/cap_escape_raw_memory_import.kry`). The stdlib stays
/// trusted: it is built on these primitives, and charging it would make
/// `std::json::parse` demand `ffi` from every caller.
///
/// An imported module's spans belong to its own file, which this
/// `SourceMap` does not hold, so those diagnostics name the module and carry
/// no caret rather than pointing at an unrelated line of the root file.
fn raw_memory_diags(module: &kryos_ast::Module, path: &Path) -> Vec<Diagnostic> {
    let mut diags = kryos_capabilities::check_raw_memory_direct(module);
    for (module_path, imported) in resolve::user_modules_in_import_graph(module, path) {
        for d in kryos_capabilities::check_raw_memory_direct(&imported) {
            let mut moved = Diagnostic::error(format!(
                "{} -- in imported module `{}`",
                d.message,
                module_path.display()
            ));
            moved.code = d.code;
            moved.notes = d.notes;
            diags.push(moved);
        }
    }
    diags
}

/// Gates on the USER's own source, run on the parsed root module and every
/// non-stdlib module it imports before declarations are merged: direct raw
/// memory use (`raw_memory_diags`) and declarations that take a reserved
/// compiler/runtime name (`kryos_types::reserved_name_diagnostics`, E0509).
fn user_module_diags(module: &kryos_ast::Module, path: &Path) -> Vec<Diagnostic> {
    let mut diags = raw_memory_diags(module, path);
    diags.extend(kryos_types::reserved_name_diagnostics(module));
    for (module_path, imported) in resolve::user_modules_in_import_graph(module, path) {
        for d in kryos_types::reserved_name_diagnostics(&imported) {
            let mut moved = Diagnostic::error(format!(
                "{} -- in imported module `{}`",
                d.message,
                module_path.display()
            ));
            moved.code = d.code;
            diags.push(moved);
        }
    }
    diags
}

// ---------------------------------------------------------------------------
// Build-cache helpers (private)
// ---------------------------------------------------------------------------

/// Returns true if this output type produces a single artifact whose final
/// byte contents can be safely cached and restored by copying. Anything else
/// (MIR dump, LLVM IR text) is too small or text-shaped to be worth caching
/// and is intentionally skipped.
fn cacheable_output(t: OutputType) -> bool {
    matches!(t, OutputType::Binary | OutputType::Object | OutputType::Library)
}

fn build_mode_str(m: BuildMode) -> &'static str {
    match m {
        BuildMode::Debug => "debug",
        BuildMode::Release => "release",
    }
}

fn output_type_str(t: OutputType) -> &'static str {
    match t {
        OutputType::Binary => "binary",
        OutputType::Library => "library",
        OutputType::Object => "object",
        OutputType::LlvmIr => "llvm_ir",
        OutputType::Mir => "mir",
    }
}

/// Render the effective target string for caching. We deliberately do *not*
/// call `BuildConfig::effective_target` here because that pulls in
/// `kryos_linker` work the cache doesn't need; a plain host fallback is
/// sufficient and matches what the rest of the driver does when `target` is
/// `None`.
fn cache_target_str(config: &BuildConfig) -> String {
    if let Some(t) = &config.target {
        return t.clone();
    }
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

/// A cache entry this compile may restore an artifact from, or add one to once
/// it has built.
struct CacheEntry {
    key: CacheKey,
    target: String,
    pipeline: String,
    /// Set when the artifact was restored from the cache, so the build that
    /// returns it does not write the same bytes back.
    restored: std::cell::Cell<bool>,
}

impl CacheEntry {
    fn context<'a>(&'a self, config: &BuildConfig) -> CacheContext<'a> {
        CacheContext {
            target_triple: &self.target,
            build_mode: build_mode_str(config.mode),
            output_type: output_type_str(config.output_type),
            compiler_version: env!("CARGO_PKG_VERSION"),
            pipeline: &self.pipeline,
        }
    }
}

/// Everything besides the sources that decides what this build accepts and
/// emits: the capability mode actually enforced (the strict flag upgrades the
/// configured one), the backend and its options, the stdlib directory. A hit
/// for another value of any of these would be an artifact this build did not
/// ask for. The capability check ALSO runs before the cache is consulted, so
/// this is defence in depth, not the guard (B8).
fn pipeline_fingerprint(
    path: &Path,
    config: &BuildConfig,
    backend: Option<&dyn Backend>,
) -> String {
    let cap_mode = if config.strict_capabilities {
        "strict"
    } else {
        match config.capability_mode {
            CapabilityMode::Permissive => "permissive",
            CapabilityMode::Inferred => "inferred",
            CapabilityMode::Strict => "strict",
        }
    };
    let crt = crate::runtime::crt_mode();
    let (rt, native) = match crt {
        Ok(crate::runtime::CrtMode::Static) => {
            crate::runtime::static_crt_libs_in(&crate::runtime::static_crt_dirs())
                .map_or((None, None), |(r, n)| (Some(r), Some(n)))
        }
        _ => (crate::runtime::find_runtime_lib(), crate::runtime::find_stdlib_native_lib()),
    };
    format!(
        "cap={cap_mode}|strict={}|backend={}|lto={}|g={}|skip_own={}|split_async={}|caps={}|stdlib={}|trusted={}|crt={}|rt={}|native={}|export_user_fns={}",
        config.strict_capabilities,
        backend.map(|b| b.name()).unwrap_or("none"),
        config.lto,
        config.debug_info,
        config.skip_ownership,
        config.split_async_awaits,
        config.capabilities.join(","),
        resolve::stdlib_dir_fingerprint(path),
        resolve::trusted_stdlib_dir_canonical(path)
            .map_or_else(|| "none".to_string(), |d| d.to_string_lossy().into_owned()),
        match crt {
            Ok(crate::runtime::CrtMode::Static) => "static",
            Ok(crate::runtime::CrtMode::Dynamic) => "dynamic",
            Err(_) => "invalid",
        },
        lib_fingerprint(rt.as_deref()),
        lib_fingerprint(native.as_deref()),
        std::env::var_os("KRYOS_EXPORT_USER_FNS").is_some(),
    )
}

/// Sink argument text for a manifest: whitespace runs collapsed to one space
/// and trimmed, except inside string literals, whose text is the data the
/// sink receives (`"a  b"` and `"a b"` differ). A string literal is copied
/// whole to its real end, interpolations and the literals nested in them
/// included, and a char literal (`'"'`) is copied as one token.
fn normalize_arg_text(text: &str) -> String {
    let c: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let (mut i, mut pending_space) = (0, false);
    while i < c.len() {
        if c[i].is_whitespace() {
            pending_space = !out.is_empty();
            i += 1;
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        let end = match c[i] {
            '"' => string_end(&c, i),
            '\'' => char_end(&c, i),
            _ => i + 1,
        };
        out.extend(&c[i..end]);
        i = end;
    }
    out
}

/// One past the closing quote of the string literal opening at `i` (or the
/// end of the text): `\x` escapes, `{{` is a brace, `{` opens an
/// interpolation that may hold its own literals.
fn string_end(c: &[char], i: usize) -> usize {
    let mut j = i + 1;
    while j < c.len() {
        match c[j] {
            '\\' => j += 2,
            '"' => return j + 1,
            '{' if c.get(j + 1) == Some(&'{') => j += 2,
            '{' => j = interpolation_end(c, j + 1),
            _ => j += 1,
        }
    }
    c.len()
}

/// One past the `}` closing an interpolation whose body starts at `j`.
fn interpolation_end(c: &[char], mut j: usize) -> usize {
    let mut depth = 1;
    while j < c.len() {
        match c[j] {
            '"' => j = string_end(c, j),
            '\'' => j = char_end(c, j),
            '{' => {
                depth += 1;
                j += 1;
            }
            '}' => {
                depth -= 1;
                j += 1;
                if depth == 0 {
                    return j;
                }
            }
            _ => j += 1,
        }
    }
    c.len()
}

/// One past the closing quote of the char literal opening at `i`.
fn char_end(c: &[char], i: usize) -> usize {
    let body = if c.get(i + 1) == Some(&'\\') { 2 } else { 1 };
    let close = i + 1 + body;
    if c.get(close) == Some(&'\'') { close + 1 } else { (i + 1).min(c.len()) }
}

/// A linked runtime library as a key part: its path, length and
/// modification time, so a rebuilt library is a different key. (Hashing its
/// contents would cost more than most builds it saves.)
fn lib_fingerprint(lib: Option<&Path>) -> String {
    let Some(lib) = lib else { return "none".to_string() };
    let path = fs::canonicalize(lib).unwrap_or_else(|_| lib.to_path_buf());
    let (len, mtime) = fs::metadata(lib)
        .map(|m| {
            let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
            (m.len(), t.map_or(0, |d| d.as_nanos()))
        })
        .unwrap_or((0, 0));
    format!("{}:{len}:{mtime}", path.to_string_lossy())
}

/// The cache entry for this compile, or `None` when the cache is off or the
/// output is not a cacheable artifact. Call AFTER import resolution: the key
/// covers the root source and every module file the compile read.
fn build_cache_entry(
    source: &str,
    path: &Path,
    config: &BuildConfig,
    backend: Option<&dyn Backend>,
) -> Option<CacheEntry> {
    if !config.use_cache || !cacheable_output(config.output_type) {
        return None;
    }
    let target = cache_target_str(config);
    let pipeline = pipeline_fingerprint(path, config, backend);
    let inputs = format!("{source}\0{}", resolve::read_sources_fingerprint());
    let key = {
        let ctx = CacheContext {
            target_triple: &target,
            build_mode: build_mode_str(config.mode),
            output_type: output_type_str(config.output_type),
            compiler_version: env!("CARGO_PKG_VERSION"),
            pipeline: &pipeline,
        };
        CacheKey::new(&inputs, &ctx)
    };
    Some(CacheEntry {
        key,
        target,
        pipeline,
        restored: std::cell::Cell::new(false),
    })
}

/// Restore a cached artifact to the output path. Only ever called once every
/// analysis pass has accepted the program (see `compile_module_impl`). Returns
/// the output path on a hit; any I/O problem is a miss.
fn try_cache_restore(entry: &CacheEntry, config: &BuildConfig) -> Option<std::path::PathBuf> {
    let bytes = build_cache::lookup(&entry.key)?;

    let out_path = config.derive_output_path();
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    if fs::write(&out_path, &bytes).is_err() {
        return None;
    }

    // Restore the executable bit on Unix so cached binaries actually run.
    #[cfg(unix)]
    if config.output_type == OutputType::Binary {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(&out_path) {
            let mut perms = meta.permissions();
            perms.set_mode(perms.mode() | 0o111);
            let _ = fs::set_permissions(&out_path, perms);
        }
    }

    entry.restored.set(true);
    if config.verbose {
        eprintln!(
            "[kryos] cache: hit {} -> {}",
            entry.key.as_filename(),
            out_path.display()
        );
    }
    Some(out_path)
}

/// Best-effort: if the just-built artifact path is readable, capture its bytes
/// into the cache for future runs.
fn try_cache_store(entry: &CacheEntry, config: &BuildConfig, result: &CompileResult) {
    if !result.success || entry.restored.get() {
        return;
    }
    let Some(ref out) = result.output_path else {
        return;
    };
    let Ok(bytes) = fs::read(out) else {
        return;
    };
    build_cache::store(&entry.key, &bytes, &entry.context(config));
    if config.verbose {
        eprintln!(
            "[kryos] cache: stored {} ({} bytes)",
            entry.key.as_filename(),
            bytes.len()
        );
    }
}

// ---------------------------------------------------------------------------
// Backend trait - codegen backends implement this
// ---------------------------------------------------------------------------

/// Trait for codegen backends.
///
/// Backends (`kryos-codegen-cranelift`, `kryos-codegen-llvm`) are not compiled
/// in as direct dependencies. Instead they implement this trait and are provided
/// by the CLI or embedding application at call time.
pub trait Backend {
    /// Compile a MIR module to object code bytes.
    fn compile(&self, module: &MirModule) -> Result<Vec<u8>, BackendError>;

    /// Emit LLVM IR text (only meaningful for the LLVM backend; others
    /// should return `Err(BackendError::unsupported(...))`).
    fn emit_ir(&self, module: &MirModule) -> Result<String, BackendError>;

    /// Human-readable name for this backend (e.g. "cranelift", "llvm").
    fn name(&self) -> &str;

    /// Whether this backend supports incremental per-function emission.
    /// When true, the pipeline will use `begin_module` / `emit_function_inc` /
    /// `finish_module` instead of `compile`, draining the MirFunction Vec one
    /// entry at a time to reduce peak memory.
    fn supports_incremental(&self) -> bool {
        false
    }

    /// Begin an incremental compilation session. The backend should prescan
    /// all functions for cross-function metadata (signatures, string constants,
    /// ARC usage) and write the module preamble to its output sink.
    ///
    /// `functions` is a shared slice used only for prescan - the caller will
    /// drain the Vec and pass each function to `emit_function_inc` afterwards.
    /// Backends use interior mutability (`RefCell`) to store session state.
    fn begin_module(
        &self,
        _header: &kryos_mir::ir::MirModuleHeader,
        _functions: &[kryos_mir::ir::MirFunction],
    ) -> Result<(), BackendError> {
        Err(BackendError::unsupported("incremental"))
    }

    /// Emit a single function. Takes ownership so the MIR for that function
    /// is freed immediately after emission. Backends use interior mutability.
    fn emit_function_inc(&self, _func: kryos_mir::ir::MirFunction) -> Result<(), BackendError> {
        Err(BackendError::unsupported("incremental"))
    }

    /// Finish the incremental session and return compiled object code bytes.
    /// Backends use interior mutability to finalize and clear session state.
    fn finish_module(&self) -> Result<Vec<u8>, BackendError> {
        Err(BackendError::unsupported("incremental"))
    }
}

/// Errors that a codegen backend can produce.
#[derive(Debug, Clone)]
pub struct BackendError {
    pub message: String,
}

impl BackendError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
        }
    }

    pub fn unsupported(feature: &str) -> Self {
        Self {
            message: format!("unsupported: {feature}"),
        }
    }
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "backend error: {}", self.message)
    }
}

impl std::error::Error for BackendError {}

// ---------------------------------------------------------------------------
// CompileResult
// ---------------------------------------------------------------------------

/// The result of running the compilation pipeline.
#[derive(Debug)]
pub struct CompileResult {
    /// All diagnostics accumulated across every compiler pass.
    pub diagnostics: Vec<Diagnostic>,
    /// Source map used during compilation (for rendering diagnostics).
    pub source_map: SourceMap,
    /// Whether the compilation completed without any errors.
    pub success: bool,
    /// Path to the produced artifact, if any.
    pub output_path: Option<String>,
    /// The lowered MIR module, if compilation reached the MIR stage.
    pub mir: Option<MirModule>,
    /// Object code bytes from the codegen backend, if a backend was used.
    pub object_bytes: Option<Vec<u8>>,
    /// LLVM IR text, if `OutputType::LlvmIr` was requested and a backend provided it.
    pub llvm_ir: Option<String>,
}

impl CompileResult {
    /// Create an error result from a single message (used for I/O failures, etc.).
    fn from_error(msg: impl Into<String>) -> Self {
        Self {
            diagnostics: vec![Diagnostic::error(msg)],
            source_map: SourceMap::default(),
            success: false,
            output_path: None,
            mir: None,
            object_bytes: None,
            llvm_ir: None,
        }
    }

    /// Return only the error-level diagnostics.
    pub fn errors(&self) -> Vec<&Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_error()).collect()
    }

    /// Return the count of error-level diagnostics.
    pub fn error_count(&self) -> usize {
        self.diagnostics.iter().filter(|d| d.is_error()).count()
    }
}

// ---------------------------------------------------------------------------
// compile_file
// ---------------------------------------------------------------------------

/// Compile a single `.kry` source file through the full pipeline.
///
/// Runs: lex -> parse -> type check -> ownership -> capabilities -> MIR lower.
/// If a `backend` is provided and the output type requires codegen, it will
/// also invoke the backend. Otherwise, compilation stops after MIR.
///
/// When called without a backend (the common case during early development),
/// the pipeline still validates the source and produces MIR - it just cannot
/// emit object code or LLVM IR.
pub fn compile_file(path: &Path, config: &BuildConfig) -> CompileResult {
    compile_file_with_backend(path, config, None)
}

/// Same as [`compile_file`] but with an explicit backend.
///
/// This is the primary entry point for compiling a `.kry` file. It handles
/// module imports by resolving `use` declarations, parsing imported modules,
/// and merging their declarations into the main module before type checking.
pub fn compile_file_with_backend(
    path: &Path,
    config: &BuildConfig,
    backend: Option<&dyn Backend>,
) -> CompileResult {
    // 1. Read source
    let source = match crate::read_source(path) {
        Ok(s) => s,
        Err(e) => {
            return CompileResult::from_error(format!("failed to read {}: {e}", path.display()));
        }
    };

    // The build cache is NOT consulted here. It used to be: a hit returned
    // the artifact before the lexer ran, so a source built once under
    // `--capabilities-mode=permissive` was handed to every later default or
    // strict build of the same text with no check at all (bypass class B8),
    // and an edited imported module was answered with the stale artifact.
    // `compile_file_impl` looks the cache up only after every analysis pass,
    // the capability checker in THIS build's mode included, has accepted the
    // program.
    compile_file_impl(&source, path, config, backend)
}

/// Internal: compile a file with full import resolution support.
///
/// Unlike `compile_source_impl` (which works on bare strings), this function
/// knows the file path and can resolve `use` declarations to sibling files.
fn compile_file_impl(
    source: &str,
    path: &Path,
    config: &BuildConfig,
    backend: Option<&dyn Backend>,
) -> CompileResult {
    let mut diagnostics: Vec<Diagnostic> = Vec::new();

    // Record every module file this compile reads, for the build-cache key.
    resolve::reset_read_sources();
    let _module_memo = resolve::ModuleMemo::begin();
    crate::stage_timer::start();

    // 2. Source map registration
    let mut source_map = SourceMap::default();
    let file_name = path.to_string_lossy();
    let file_id = source_map.add_file(file_name.to_string(), source.to_string());

    // 3. Lex
    let (tokens, lex_diags) = Lexer::new(source, file_id).tokenize_with_diagnostics();
    diagnostics.extend(lex_diags);
    crate::stage_timer::mark("lex");

    if config.verbose {
        eprintln!("[kryos] lexer: {} tokens from '{file_name}'", tokens.len());
    }

    // If the lexer emitted hard errors (e.g. unterminated string), stop
    // before the parser produces a confusing cascade.
    if diagnostics.iter().any(|d| d.is_error()) {
        return CompileResult {
            diagnostics,
            source_map,
            success: false,
            output_path: None,
            mir: None,
            object_bytes: None,
            llvm_ir: None,
        };
    }

    // 4. Parse
    let (parsed_module, parse_diags) = parse_with_diagnostics(tokens);
    diagnostics.extend(parse_diags);
    crate::stage_timer::mark("parse");
    let mut module = match parsed_module {
        Some(module) => module,
        None => {
            return CompileResult {
                diagnostics,
                source_map,
                success: false,
                output_path: None,
                mir: None,
                object_bytes: None,
                llvm_ir: None,
            };
        }
    };

    // 5. Module import resolution - resolve `use` declarations and merge
    //    imported declarations into the main module's AST.
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut visited = HashSet::new();
    visited.insert(canonical);

    // Raw memory is gated at DIRECT USE IN USER CODE: the root module and
    // every non-stdlib module it imports, each scanned before declarations
    // are merged, so the stdlib stays the trusted computing base. See
    // raw_memory_diags and check_raw_memory_direct for why the requirement
    // must not propagate.
    let t_resolve = std::time::Instant::now();
    let raw_mem_diags = user_module_diags(&module, path);
    kryos_errors::stage::report("resolve.user_scan", t_resolve.elapsed());
    let has_raw_mem_errors = !raw_mem_diags.is_empty();
    diagnostics.extend(raw_mem_diags);
    if has_raw_mem_errors {
        return CompileResult {
            diagnostics,
            source_map,
            success: false,
            output_path: None,
            mir: None,
            object_bytes: None,
            llvm_ir: None,
        };
    }

    let t_part = std::time::Instant::now();
    let mut imported_decls = Vec::new();
    resolve::reset_import_origins();
    if let Err(import_diags) = resolve::resolve_imports(
        &module,
        path,
        &mut visited,
        &mut imported_decls,
        config.verbose,
    ) {
        diagnostics.extend(import_diags);
        return CompileResult {
            diagnostics,
            source_map,
            success: false,
            output_path: None,
            mir: None,
            object_bytes: None,
            llvm_ir: None,
        };
    }
    kryos_errors::stage::report("resolve.imports", t_part.elapsed());

    if config.verbose && !imported_decls.is_empty() {
        eprintln!(
            "[kryos] imports: merged {} declarations from imported modules",
            imported_decls.len()
        );
    }

    // Validate module-qualified calls against import origins BEFORE the
    // merge erases module boundaries: `json::parse(..)` is flat-name sugar
    // and silently bound to whatever `parse` was in scope (wrong module).
    let t_part = std::time::Instant::now();
    let qc = resolve::validate_qualified_calls(&module, &imported_decls);
    kryos_errors::stage::report("resolve.qualified", t_part.elapsed());
    if !qc.is_empty() {
        diagnostics.extend(qc);
        return CompileResult {
            diagnostics,
            source_map,
            success: false,
            output_path: None,
            mir: None,
            object_bytes: None,
            llvm_ir: None,
        };
    }

    let t_part = std::time::Instant::now();
    resolve::isolate_builtin_shadows(&mut module, &mut imported_decls);
    kryos_errors::stage::report("resolve.shadows", t_part.elapsed());

    // Prepend imported declarations so they are visible during type checking.
    // We insert them before the main module's declarations.
    let mut merged_decls = imported_decls;
    merged_decls.append(&mut module.declarations);
    module.declarations = merged_decls;
    crate::stage_timer::mark("resolve");

    // The cache entry covers the root source and every module file read above;
    // it is consulted inside `compile_module_impl`, after the analysis passes,
    // and filled here once the build has succeeded.
    let cache_entry = build_cache_entry(source, path, config, backend);

    // From here on, the pipeline is the same as compile_source_impl but uses
    // the merged module.
    let result = compile_module_impl(
        module,
        diagnostics,
        source_map,
        config,
        backend,
        cache_entry.as_ref(),
        Some(path),
    );
    if let Some(entry) = &cache_entry {
        try_cache_store(entry, config, &result);
    }
    result
}

/// Internal: run the analysis + codegen pipeline on an already-parsed module.
///
/// This is the shared tail of both `compile_source_impl` (no imports) and
/// `compile_file_impl` (with imports merged). `entry` is the file the module
/// was compiled from, when there is one: its project's dependency ceilings
/// apply.
fn compile_module_impl(
    module: kryos_ast::Module,
    mut diagnostics: Vec<Diagnostic>,
    source_map: SourceMap,
    config: &BuildConfig,
    backend: Option<&dyn Backend>,
    cache: Option<&CacheEntry>,
    entry: Option<&Path>,
) -> CompileResult {
    // 4b. Expand @derive(...) annotations into concrete decls (e.g. add @copy
    //     for derive(Copy), synthesise inherent Debug methods, etc.) before
    //     type-checking so the rest of the pipeline sees a fully-elaborated
    //     module.
    let mut module = module;
    kryos_ast::expand_derives(&mut module);

    // 4c. Strip @cfg(...)-gated declarations that don't apply to the
    //     active target / build mode. Has to run before type-check so
    //     stripped functions don't generate stray "missing main" or
    //     "unused type" diagnostics.
    let cfg_ctx = kryos_ast::CfgContext::from_triple(
        config.target.as_deref(),
        matches!(config.mode, BuildMode::Release),
    );
    kryos_ast::strip_cfg(&mut module, &cfg_ctx);

    // 5. Type check (also collect resolved types for un-annotated lambda params
    //    so MIR can type closure params instead of defaulting them to i64).
    //    The elaborating entry point also rewrites the builtin method calls it
    //    accepted (`xs.len()` as `len(xs)`) into the ordinary calls they mean, so
    //    ownership, capabilities and MIR below see exactly the global spelling.
    let (type_diags, lambda_param_types, let_types, receivers) = type_check_elaborated_receivers(&mut module);
    let has_type_errors = type_diags.iter().any(|d| d.is_error());
    diagnostics.extend(type_diags);
    crate::stage_timer::mark("types");

    // 6. Ownership analysis (can be skipped for self-host bootstrap)
    let has_ownership_errors = if config.skip_ownership {
        if config.verbose {
            eprintln!("[kryos] ownership analysis skipped (--skip-ownership)");
        }
        false
    } else {
        let ownership = analyze_ownership(&module);
        let has_errors = ownership.errors.iter().any(|d| d.is_error());
        diagnostics.extend(ownership.errors);

        if config.verbose && !ownership.arc_insertions.is_empty() {
            eprintln!(
                "[kryos] ownership: {} ARC insertions",
                ownership.arc_insertions.len()
            );
        }
        has_errors
    };
    crate::stage_timer::mark("ownership");

    // 7. Capability checking, in the configured mode. `--strict-capabilities`
    //    upgrades whatever the config's default mode is to full Strict.
    let cap_mode = if config.strict_capabilities {
        CapabilityMode::Strict
    } else {
        config.capability_mode
    };
    let mut cap_diags = check_capabilities_qualified(&module, &receivers, cap_mode);
    if let Some(entry) = entry {
        let ceiling = crate::ceilings::dependency_ceiling_diags(&module, &receivers, entry, &cap_diags);
        cap_diags.extend(ceiling);
    }
    let has_cap_errors = cap_diags.iter().any(|d| d.is_error());
    diagnostics.extend(cap_diags);
    crate::stage_timer::mark("capabilities");

    // 8. Bail if any analysis pass produced errors
    if has_type_errors || has_ownership_errors || has_cap_errors {
        return CompileResult {
            diagnostics,
            source_map,
            success: false,
            output_path: None,
            mir: None,
            object_bytes: None,
            llvm_ir: None,
        };
    }

    // 8a. Build-cache fast path. ONLY here: type check, ownership and the
    //     capability checker (in the mode this build asked for) have all
    //     accepted the program, so a cached artifact can speed the build up
    //     but can never change its verdict (B8). A miss falls through to a
    //     fresh build.
    if let Some(entry) = cache {
        if let Some(out_path) = try_cache_restore(entry, config) {
            return CompileResult {
                diagnostics,
                source_map,
                success: true,
                output_path: Some(out_path.to_string_lossy().to_string()),
                mir: None,
                object_bytes: None,
                llvm_ir: None,
            };
        }
    }

    // 9. MIR lowering
    //
    // When the DAP debugger has requested it (debug-line instrumentation),
    // install a resolver built from this compilation's source map so lowering
    // can stamp each statement with its source line. Cleared immediately after
    // lowering so it never leaks into another compilation on this thread.
    let debug_instrument = kryos_mir::debug_lines::debug_instrument_requested();
    if debug_instrument {
        kryos_mir::set_debug_line_resolver(Some(kryos_mir::DebugLineResolver::new(
            source_map.line_starts_snapshot(),
        )));
    }
    // Lowering is infallible by signature (`-> MirModule`, not `-> Result`),
    // but a pathological generic monomorphization (LEDGER items 19/23 --
    // e.g. `fn dup<T>(x: T) -> (T, T)` chained, or a self-recursive generic
    // whose recursive call instantiates a genuinely larger type at every
    // level) is deliberately made to PANIC with the shared
    // `kryos_errors::ResourceLimitExceeded` payload once a bounded resource
    // limit is hit, rather than let the process OOM/hang unresponsive with
    // no diagnostic. Catch exactly that payload here and turn it into an
    // ordinary `error[E0113]` diagnostic; any OTHER panic is a genuine
    // internal-compiler-error and is re-raised unchanged so it still
    // surfaces as a real crash instead of being silently swallowed.
    // V40-1: lower each method call to the receiver the type checker resolved
    // and the capability checker charged. A call span whose resolutions
    // disagree (or did not resolve) is left to lowering's own inference.
    let mut actor_receivers: std::collections::HashMap<(kryos_errors::Span, String, usize), String> =
        std::collections::HashMap::new();
    let mut unsettled: HashSet<(kryos_errors::Span, String, usize)> = HashSet::new();
    for ((_, span, method, nargs), resolved) in &receivers {
        let key = (*span, method.clone(), *nargs);
        match resolved {
            Some(a) if actor_receivers.get(&key).is_none_or(|b| b == a) => {
                actor_receivers.insert(key, a.clone());
            }
            _ => {
                unsettled.insert(key);
            }
        }
    }
    for k in &unsettled {
        actor_receivers.remove(k);
    }
    let mono_result = kryos_errors::ResourceLimitExceeded::catch(std::panic::AssertUnwindSafe(|| {
        kryos_mir::lower_module_with_receivers(&module, &lambda_param_types, &let_types, &actor_receivers)
    }));
    if debug_instrument {
        kryos_mir::set_debug_line_resolver(None);
    }
    let mut mir = match mono_result {
        Ok(mir) => mir,
        Err(limit) => {
            diagnostics
                .push(Diagnostic::error(limit.message).with_code(kryos_errors::codes::E0113));
            return CompileResult {
                diagnostics,
                source_map,
                success: false,
                output_path: None,
                mir: None,
                object_bytes: None,
                llvm_ir: None,
            };
        }
    };

    // 9-pre. The ownership pass (docs/mir-ownership-spec.md section 5): `shared`
    // handles own exactly the references each slot holds, and an overwritten
    // `@copy` value is dropped.
    kryos_mir::ownership::run(&mut mir);

    // 9a. Populate source_file / source_line on each MIR function from AST spans.
    //     This is what drives accurate panic traces ("file.kry:42" instead of
    //     "<unknown>:0") at runtime.
    {
        // Look up the file from the source map. We assume file_id 0 (the
        // primary file) for single-file compilation.
        let (file_name_str, primary_file_id): (String, u32) = source_map
            .get_file(0)
            .map(|f| (f.name.clone(), 0u32))
            .unwrap_or_else(|| (String::new(), 0));
        // Build name -> start-offset map from top-level AST decls.
        let mut span_map: std::collections::HashMap<String, kryos_errors::Span> =
            std::collections::HashMap::new();
        fn collect_decl_spans(
            decls: &[kryos_ast::decl::Decl],
            out: &mut std::collections::HashMap<String, kryos_errors::Span>,
        ) {
            for decl in decls {
                match decl {
                    kryos_ast::decl::Decl::Function { name, span, .. } => {
                        out.entry(name.clone()).or_insert(*span);
                    }
                    kryos_ast::decl::Decl::Impl {
                        target, methods, ..
                    } => {
                        for m in methods {
                            if let kryos_ast::decl::Decl::Function { name, span, .. } = m {
                                // Mirror name mangling used by lowering: `Target::method`.
                                let mangled = format!("{}::{}", target, name);
                                out.entry(mangled).or_insert(*span);
                                out.entry(name.clone()).or_insert(*span);
                            }
                        }
                    }
                    kryos_ast::decl::Decl::Trait { methods, .. } => {
                        collect_decl_spans(methods, out);
                    }
                    kryos_ast::decl::Decl::Extern { items, .. } => {
                        collect_decl_spans(items, out);
                    }
                    _ => {}
                }
            }
        }
        collect_decl_spans(&module.declarations, &mut span_map);

        for f in &mut mir.functions {
            // Try exact name first, then strip generic mangling suffix (`<T>` etc).
            let span = span_map
                .get(&f.name)
                .or_else(|| {
                    f.name
                        .find('<')
                        .and_then(|p| span_map.get(&f.name[..p]))
                })
                .or_else(|| {
                    // Try stripping `_kryos_<n>` mono suffix (generic instantiation).
                    f.name.rfind("__").and_then(|p| span_map.get(&f.name[..p]))
                })
                .copied();
            // A declaration of an imported module is located in that module's
            // own file (its span is not an offset into the root file).
            let (file, line) = match span {
                Some(s) if s.file_id == primary_file_id => {
                    (file_name_str.clone(), source_map.offset_to_line_col(primary_file_id, s.start).0)
                }
                Some(s) => resolve::module_source_line(s.file_id, s.start).unwrap_or_else(|| (file_name_str.clone(), 0)),
                None => (file_name_str.clone(), 0),
            };
            f.source_file = Some(file);
            f.source_line = line;
        }
    }

    drop(module); // AST no longer needed - free 0.5-1GB before codegen

    // 9b. Comptime evaluation: fold constant expressions in comptime blocks.
    kryos_mir::consteval::run_comptime_pass(&mut mir);

    // 9b'. Async lowering analysis: compute AsyncPlan for every `async fn`
    //      and stamp synthesised state-structs into the module. This is the
    //      non-destructive prelude to codegen-time poll-fn synthesis
    //      (kryos_mir::async_lower).
    {
        let report = kryos_mir::async_lower::run(&mir);
        if !report.errors.is_empty() {
            for e in &report.errors {
                diagnostics.push(Diagnostic::error(format!(
                    "async lowering error in `{}`: {}",
                    e.function, e.message
                )));
            }
            return CompileResult {
                diagnostics,
                source_map,
                success: false,
                output_path: None,
                mir: Some(mir),
                object_bytes: None,
                llvm_ir: None,
            };
        }
        let inserted = kryos_mir::async_lower::apply_state_structs(&mut mir, &report);
        kryos_mir::async_lower::stamp_attributes(&mut mir);
        let splits_applied = if config.split_async_awaits {
            kryos_mir::async_lower::apply_split_at_awaits(&mut mir, &report)
        } else {
            0
        };
        if config.verbose {
            eprintln!(
                "[kryos] async lowering: {} plan(s), {} state-struct(s) synthesised, {} fn(s) split at await",
                report.plans.len(),
                inserted,
                splits_applied
            );
        }
    }

    // 9c. Optimization passes (release builds): inlining, constant folding,
    //     dead code elimination, tail call optimization, strength reduction.
    if config.mode == crate::config::BuildMode::Release {
        kryos_mir::optimize::optimize(&mut mir);
    } else {
        // Tail-call optimization is a correctness/robustness concern, not just a
        // perf optimization: without it, deep tail recursion overflows the stack
        // on the JIT/non-release path (`kryos run`) even though `build --release`
        // handles it. Run TCO alone here (the other, compile-speed-sensitive
        // passes stay release-only). The Cranelift backend handles the resulting
        // `Goto(bb0)` loop header via a separate setup block (see translate_function).
        kryos_mir::optimize::dce::remove_unreachable(&mut mir);
        kryos_mir::optimize::tco::optimize_tail_calls(&mut mir);
    }

    if config.verbose {
        eprintln!("[kryos] MIR: {} functions lowered", mir.functions.len());
    }

    // 9d. Check for main() - binary targets require an entry point.
    if config.output_type == OutputType::Binary {
        let has_main = mir.functions.iter().any(|f| f.name == "main");
        if !has_main {
            diagnostics.push(Diagnostic::error(
                "no `main` function found — binary programs require a main() entry point",
            ));
            return CompileResult {
                diagnostics,
                source_map,
                success: false,
                output_path: None,
                mir: Some(mir),
                object_bytes: None,
                llvm_ir: None,
            };
        }
    }

    // 9e. Per-function ownership facts of the final MIR, read by the backends
    // (the optimizer may have moved or deleted drops since `ownership::run`).
    kryos_mir::ownership::record_facts(&mut mir);
    crate::stage_timer::mark("mir");

    // 9f. Static ownership verifier (docs/mir-ownership-spec.md section 6) on
    // the final MIR every backend and the MIR dump consume.
    let verify_mode = kryos_mir::verify_own::verify_mode();
    if verify_mode != kryos_mir::verify_own::VerifyMode::Off {
        let ices = kryos_mir::verify_own::verify_ownership_module(&mir);
        crate::stage_timer::mark("verify_own");
        for ice in &ices {
            eprintln!("kryos: ownership-verify: {ice}");
        }
        if verify_mode == kryos_mir::verify_own::VerifyMode::Deny && !ices.is_empty() {
            diagnostics.push(Diagnostic::error(format!(
                "internal compiler error: ownership: {} unbalanced MIR path(s); first: {} \
                 (a compiler bug, not an error in your program: please report it with the source; \
                 KRYOS_VERIFY_OWNERSHIP=report builds anyway and prints every finding)",
                ices.len(),
                ices[0]
            )));
            return CompileResult {
                diagnostics,
                source_map,
                success: false,
                output_path: None,
                mir: Some(mir),
                object_bytes: None,
                llvm_ir: None,
            };
        }
    }

    // 10. If only MIR dump is requested, we are done
    if config.output_type == OutputType::Mir {
        return CompileResult {
            diagnostics,
            source_map,
            success: true,
            output_path: None,
            mir: Some(mir),
            object_bytes: None,
            llvm_ir: None,
        };
    }

    // 11. Codegen (requires a backend)
    codegen_and_link(mir, diagnostics, source_map, config, backend)
}

/// Compile source code provided as a string.
///
/// This is the core pipeline entry point. `file_name` is used for
/// diagnostic messages (it does not need to correspond to a real file).
pub fn compile_source(source: &str, file_name: &str, config: &BuildConfig) -> CompileResult {
    compile_source_impl(source, file_name, config, None)
}

/// Internal: the full compilation pipeline for string-based compilation (no imports).
fn compile_source_impl(
    source: &str,
    file_name: &str,
    config: &BuildConfig,
    backend: Option<&dyn Backend>,
) -> CompileResult {
    let mut diagnostics: Vec<Diagnostic> = Vec::new();

    // 2. Source map registration
    let mut source_map = SourceMap::default();
    let file_id = source_map.add_file(file_name.to_string(), source.to_string());

    // 3. Lex
    let tokens = Lexer::new(source, file_id).tokenize();

    if config.verbose {
        eprintln!("[kryos] lexer: {} tokens from '{file_name}'", tokens.len());
    }

    // 4. Parse. Keep parser WARNINGS (W0001) as well as errors, as the
    // file-based pipeline does; `parse` drops them on success.
    let (parsed_module, parse_diags) = parse_with_diagnostics(tokens);
    diagnostics.extend(parse_diags);
    let module = match parsed_module {
        Some(module) => module,
        None => {
            return CompileResult {
                diagnostics,
                source_map,
                success: false,
                output_path: None,
                mir: None,
                object_bytes: None,
                llvm_ir: None,
            };
        }
    };

    // Raw memory is gated at direct use here too. This is the entry point the
    // REPL compiles every input through, and it used to skip the gate that
    // every file-based command applies, so a zero-grant `kryos repl` session
    // read any string in the host process (`ptr_byte_at(str_to_ptr(..), 0)`)
    // while `kryos eval` and a file doing the same were rejected with E0505.
    let raw_mem_diags = kryos_capabilities::check_raw_memory_direct(&module);
    if !raw_mem_diags.is_empty() {
        let mut diagnostics = diagnostics;
        diagnostics.extend(raw_mem_diags);
        return CompileResult {
            diagnostics,
            source_map,
            success: false,
            output_path: None,
            mir: None,
            object_bytes: None,
            llvm_ir: None,
        };
    }
    // A program function named like a builtin is renamed here too (no
    // imports on this path), as the file-based pipeline does.
    let mut module = module;
    {
        resolve::reset_import_origins();
        resolve::isolate_builtin_shadows(&mut module, &mut []);
    }

    // Note: compile_source does not support `use` imports (no file path context).
    // For file-based compilation with import support, use compile_file_with_backend.
    compile_module_impl(module, diagnostics, source_map, config, backend, None, None)
}

/// Codegen + linking stage, extracted for reuse.
fn codegen_and_link(
    mir: MirModule,
    mut diagnostics: Vec<Diagnostic>,
    source_map: SourceMap,
    config: &BuildConfig,
    backend: Option<&dyn Backend>,
) -> CompileResult {
    match config.output_type {
        OutputType::LlvmIr => {
            if let Some(be) = backend {
                match be.emit_ir(&mir) {
                    Ok(ir) => CompileResult {
                        diagnostics,
                        source_map,
                        success: true,
                        output_path: None,
                        mir: Some(mir),
                        object_bytes: None,
                        llvm_ir: Some(ir),
                    },
                    Err(e) => {
                        diagnostics.push(Diagnostic::error(format!(
                            "codegen ({}) failed: {}",
                            be.name(),
                            e.message
                        )));
                        CompileResult {
                            diagnostics,
                            source_map,
                            success: false,
                            output_path: None,
                            mir: Some(mir),
                            object_bytes: None,
                            llvm_ir: None,
                        }
                    }
                }
            } else {
                diagnostics.push(Diagnostic::warning(
                    "no codegen backend available; stopping after MIR",
                ));
                CompileResult {
                    diagnostics,
                    source_map,
                    success: true,
                    output_path: None,
                    mir: Some(mir),
                    object_bytes: None,
                    llvm_ir: None,
                }
            }
        }
        OutputType::Binary | OutputType::Library | OutputType::Object => {
            if let Some(be) = backend {
                // Use per-function incremental path when the backend supports it.
                // Each MirFunction is freed immediately after its IR is written,
                // avoiding the peak memory spike of holding all functions + full IR simultaneously.
                let compile_result: Result<Vec<u8>, BackendError> = if be.supports_incremental() {
                    (|| -> Result<Vec<u8>, BackendError> {
                        let (header, functions) = mir.into_header_and_functions();
                        be.begin_module(&header, &functions)?;
                        drop(header);
                        for func in functions {
                            be.emit_function_inc(func)?;
                        }
                        be.finish_module()
                    })()
                } else {
                    be.compile(&mir)
                };
                crate::stage_timer::mark("codegen");
                match compile_result {
                    Ok(bytes) => {
                        let out_path = config.derive_output_path();

                        // WASM backends emit a self-contained `.wasm` module - 
                        // no native linker, no runtime archive, no object file.
                        if be.name() == "wasm" {
                            let stem = out_path
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("out");
                            let wasm_path = out_path
                                .parent()
                                .unwrap_or_else(|| Path::new("."))
                                .join(format!("{stem}.wasm"));
                            if let Err(e) = fs::write(&wasm_path, &bytes) {
                                diagnostics.push(Diagnostic::error(format!(
                                    "failed to write wasm file '{}': {e}",
                                    wasm_path.display()
                                )));
                                return CompileResult {
                                    diagnostics,
                                    source_map,
                                    success: false,
                                    output_path: None,
                                    mir: None,
                                    object_bytes: Some(bytes),
                                    llvm_ir: None,
                                };
                            }
                            return CompileResult {
                                diagnostics,
                                source_map,
                                success: true,
                                output_path: Some(wasm_path.to_string_lossy().to_string()),
                                mir: None,
                                object_bytes: Some(bytes),
                                llvm_ir: None,
                            };
                        }

                        if config.output_type == OutputType::Object {
                            if let Err(e) = fs::write(&out_path, &bytes) {
                                diagnostics.push(Diagnostic::error(format!(
                                    "failed to write object file '{}': {e}",
                                    out_path.display()
                                )));
                                return CompileResult {
                                    diagnostics,
                                    source_map,
                                    success: false,
                                    output_path: None,
                                    mir: None,
                                    object_bytes: Some(bytes),
                                    llvm_ir: None,
                                };
                            }

                            CompileResult {
                                diagnostics,
                                source_map,
                                success: true,
                                output_path: Some(out_path.to_string_lossy().to_string()),
                                mir: None,
                                object_bytes: Some(bytes),
                                llvm_ir: None,
                            }
                        } else {
                            let stem = out_path
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("out");
                            let obj_path = out_path
                                .parent()
                                .unwrap_or_else(|| Path::new("."))
                                .join(format!("{stem}.o"));

                            if let Err(e) = fs::write(&obj_path, &bytes) {
                                diagnostics.push(Diagnostic::error(format!(
                                    "failed to write temp object file '{}': {e}",
                                    obj_path.display()
                                )));
                                return CompileResult {
                                    diagnostics,
                                    source_map,
                                    success: false,
                                    output_path: None,
                                    mir: None,
                                    object_bytes: Some(bytes),
                                    llvm_ir: None,
                                };
                            }

                            let target = if let Some(ref triple) = config.target {
                                match kryos_linker::Target::from_triple(triple) {
                                    Ok(t) => t,
                                    Err(e) => {
                                        let _ = fs::remove_file(&obj_path);
                                        diagnostics.push(Diagnostic::error(format!(
                                            "invalid target triple: {e}"
                                        )));
                                        return CompileResult {
                                            diagnostics,
                                            source_map,
                                            success: false,
                                            output_path: None,
                                            mir: None,
                                            object_bytes: Some(bytes),
                                            llvm_ir: None,
                                        };
                                    }
                                }
                            } else {
                                kryos_linker::Target::host()
                            };

                            // KRYOS_CRT (Windows MSVC): static links the +crt-static runtime
                            // libraries and the /MT C runtime. A bad value, static on another
                            // target, or missing static libraries stop the build here.
                            let is_msvc = target.os == kryos_linker::Os::Windows
                                && target.env == kryos_linker::Env::Msvc;
                            let crt = crate::runtime::crt_mode().and_then(|m| {
                                if m == crate::runtime::CrtMode::Static && !is_msvc {
                                    Err("KRYOS_CRT=static is supported only for Windows MSVC targets".to_string())
                                } else {
                                    Ok(m)
                                }
                            });
                            let static_crt = crt == Ok(crate::runtime::CrtMode::Static);
                            let libs = match crt {
                                Ok(crate::runtime::CrtMode::Static) => {
                                    crate::runtime::static_crt_libs_in(&crate::runtime::static_crt_dirs())
                                        .map(|(r, n)| (Some(r), Some(n)))
                                }
                                Ok(crate::runtime::CrtMode::Dynamic) => Ok((
                                    crate::runtime::find_runtime_lib(),
                                    crate::runtime::find_stdlib_native_lib(),
                                )),
                                Err(e) => Err(e),
                            };
                            let (rt_lib, stdlib_native_lib) = match libs {
                                Ok(l) => l,
                                Err(e) => {
                                    let _ = fs::remove_file(&obj_path);
                                    diagnostics.push(Diagnostic::error(e));
                                    return CompileResult {
                                        diagnostics,
                                        source_map,
                                        success: false,
                                        output_path: None,
                                        mir: None,
                                        object_bytes: Some(bytes),
                                        llvm_ir: None,
                                    };
                                }
                            };
                            if config.verbose {
                                match &rt_lib {
                                    Some(p) => eprintln!("[kryos] runtime lib: {}", p.display()),
                                    None => eprintln!("[kryos] runtime lib: not found (runtime symbols will be unresolved)"),
                                }
                                match &stdlib_native_lib {
                                    Some(p) => {
                                        eprintln!("[kryos] stdlib-native lib: {}", p.display())
                                    }
                                    None => eprintln!("[kryos] stdlib-native lib: not found"),
                                }
                            }

                            // System libraries required by the Rust-based runtime staticlib.
                            let (extra_libs, extra_frameworks) = crate::runtime::system_libs(&target);

                            // The LLVM backend suppresses `-flto=thin` when
                            // targeting Windows/MSVC because link.exe can't
                            // consume bitcode-bearing objects. Keep the
                            // linker's view of `lto` in sync so the linker
                            // doesn't try to invoke clang-as-driver for an
                            // object that's actually native COFF.
                            let effective_lto = config.lto && !is_msvc;

                            let linker_config = kryos_linker::LinkerConfig {
                                target,
                                object_files: vec![obj_path.clone()],
                                runtime_lib: rt_lib,
                                stdlib_native: stdlib_native_lib,
                                output: out_path.clone(),
                                link_type: if config.output_type == OutputType::Library {
                                    kryos_linker::LinkType::SharedLib
                                } else {
                                    kryos_linker::LinkType::Dynamic
                                },
                                extra_libs,
                                extra_lib_dirs: vec![],
                                extra_frameworks,
                                lto: effective_lto,
                                debug_info: config.debug_info,
                                static_crt,
                            };

                            let linked = kryos_linker::link(&linker_config);
                            crate::stage_timer::mark("link");
                            if let Err(e) = linked {
                                let _ = fs::remove_file(&obj_path);
                                diagnostics.push(Diagnostic::error(format!("linking failed: {e}")));
                                return CompileResult {
                                    diagnostics,
                                    source_map,
                                    success: false,
                                    output_path: None,
                                    mir: None,
                                    object_bytes: None,
                                    llvm_ir: None,
                                };
                            }

                            let _ = fs::remove_file(&obj_path);

                            // mir and bytes no longer needed: object written to disk and linked.
                            // Dropping them here avoids holding MIR + binary simultaneously.
                            CompileResult {
                                diagnostics,
                                source_map,
                                success: true,
                                output_path: Some(out_path.to_string_lossy().to_string()),
                                mir: None,
                                object_bytes: None,
                                llvm_ir: None,
                            }
                        }
                    }
                    Err(e) => {
                        diagnostics.push(Diagnostic::error(format!(
                            "codegen ({}) failed: {}",
                            be.name(),
                            e.message
                        )));
                        CompileResult {
                            diagnostics,
                            source_map,
                            success: false,
                            output_path: None,
                            mir: None,
                            object_bytes: None,
                            llvm_ir: None,
                        }
                    }
                }
            } else {
                diagnostics.push(Diagnostic::warning(
                    "no codegen backend available; stopping after MIR",
                ));
                CompileResult {
                    diagnostics,
                    source_map,
                    success: true,
                    output_path: None,
                    mir: Some(mir),
                    object_bytes: None,
                    llvm_ir: None,
                }
            }
        }
        OutputType::Mir => unreachable!("handled above"),
    }
}

// ---------------------------------------------------------------------------
// compile_project
// ---------------------------------------------------------------------------

/// Compile a project directory by reading `kryos.toml` and compiling all
/// `.kry` source files under `src/`.
///
/// Aggregates diagnostics from every file and returns a combined result.
pub fn compile_project(dir: &Path, config: &BuildConfig) -> CompileResult {
    compile_project_with_backend(dir, config, None)
}

/// Same as [`compile_project`] but with an explicit backend.
pub fn compile_project_with_backend(
    dir: &Path,
    config: &BuildConfig,
    backend: Option<&dyn Backend>,
) -> CompileResult {
    let manifest_path = dir.join("kryos.toml");
    let manifest = match kryos_package::Manifest::from_file(&manifest_path) {
        Ok(m) => m,
        Err(e) => {
            return CompileResult::from_error(format!("failed to load project manifest: {e}"));
        }
    };

    if config.verbose {
        eprintln!(
            "[kryos] project: {} v{}",
            manifest.package.name, manifest.package.version
        );
    }

    let src_dir = dir.join("src");
    if !src_dir.is_dir() {
        return CompileResult::from_error(format!(
            "project has no src/ directory: {}",
            src_dir.display()
        ));
    }

    // Compile only the entry point (src/main.kry by convention).
    // compile_file_with_backend already resolves and inlines all `use` imports,
    // so compiling every file independently would produce spurious "no main" errors
    // for every non-entry module.
    let entry_path = src_dir.join("main.kry");

    if config.verbose {
        eprintln!("[kryos] compiling entry: {}", entry_path.display());
    }

    if !entry_path.is_file() {
        return CompileResult::from_error(format!(
            "entry file not found: {}",
            entry_path.display()
        ));
    }

    // Apply output name from manifest if not already overridden by the caller.
    if config.output.is_none() {
        if let Some(ref name) = manifest.build.output {
            let mut config2 = config.clone();
            let out_name = if cfg!(windows) && !name.ends_with(".exe") {
                format!("{name}.exe")
            } else {
                name.clone()
            };
            config2.output = Some(out_name);
            return compile_file_with_backend(&entry_path, &config2, backend);
        }
    }

    compile_file_with_backend(&entry_path, config, backend)
}

// ---------------------------------------------------------------------------
// check_file / check_source
// ---------------------------------------------------------------------------

/// Check a file without producing any output - equivalent to `kryos check`.
///
/// Runs the full analysis pipeline (lex, parse, type check, ownership,
/// capabilities) but skips MIR lowering and codegen.
/// Resolves `use` imports from sibling files.
///
/// Returns `(diagnostics, source_map)` so the caller can render errors.
pub fn check_file(path: &Path) -> (Vec<Diagnostic>, SourceMap) {
    let source = match crate::read_source(path) {
        Ok(s) => s,
        Err(e) => {
            return (
                vec![Diagnostic::error(format!(
                    "failed to read {}: {e}",
                    path.display()
                ))],
                SourceMap::default(),
            );
        }
    };

    let mut diagnostics: Vec<Diagnostic> = Vec::new();

    // Source map
    let mut source_map = SourceMap::default();
    let file_id = source_map.add_file(path.to_string_lossy().to_string(), source.to_string());

    // Lex. Use the diagnostics-carrying variant: plain tokenize() silently
    // dropped lexer errors, so `kryos check` on an unterminated string
    // showed only the parser's misleading "unexpected end of file, expected
    // '}'" cascade while `kryos run` (the compile pipeline) reported the
    // precise "unterminated string literal" at the opening quote.
    let (tokens, lex_diags) = Lexer::new(&source, file_id).tokenize_with_diagnostics();
    diagnostics.extend(lex_diags);
    if diagnostics.iter().any(|d| d.is_error()) {
        return (diagnostics, source_map);
    }

    // Parse
    let mut module = match parse(tokens) {
        Ok(module) => module,
        Err(parse_errors) => return (parse_errors, source_map),
    };

    // Resolve imports
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut visited = HashSet::new();
    visited.insert(canonical);

    // Raw memory is gated at DIRECT USE IN USER CODE: the root module and
    // every non-stdlib module it imports, each scanned before declarations
    // are merged, so the stdlib stays the trusted computing base. See
    // raw_memory_diags and check_raw_memory_direct for why the requirement
    // must not propagate.
    let raw_mem_diags = user_module_diags(&module, path);
    diagnostics.extend(raw_mem_diags);

    let mut imported_decls = Vec::new();
    resolve::reset_import_origins();
    if let Err(import_diags) =
        resolve::resolve_imports(&module, path, &mut visited, &mut imported_decls, false)
    {
        diagnostics.extend(import_diags);
        return (diagnostics, source_map);
    }
    let qc = resolve::validate_qualified_calls(&module, &imported_decls);
    if !qc.is_empty() {
        diagnostics.extend(qc);
        return (diagnostics, source_map);
    }

    resolve::isolate_builtin_shadows(&mut module, &mut imported_decls);

    // Merge imported declarations before the main module's declarations.
    let mut merged_decls = imported_decls;
    merged_decls.append(&mut module.declarations);
    module.declarations = merged_decls;

    // Expand @derive(...) annotations.
    kryos_ast::expand_derives(&mut module);

    // Strip @cfg(...)-gated decls for the host (check_file targets the
    // host in debug mode by default - no BuildConfig is available here).
    kryos_ast::strip_cfg(&mut module, &kryos_ast::CfgContext::for_host(false));

    // Type check (and elaborate builtin method calls: see compile_module_impl)
    let receivers = type_check_elaborated_receivers(&mut module);
    diagnostics.extend(receivers.0);
    let receivers = receivers.3;

    // Ownership
    let ownership = analyze_ownership(&module);
    diagnostics.extend(ownership.errors);

    // Capabilities (non-strict by default; the strict-mode entry point is
    // `check_file_with_options` which carries the flag).
    diagnostics.extend(check_capabilities_qualified(&module, &receivers, CapabilityMode::Permissive));

    (diagnostics, source_map)
}

/// Check a single file with options (e.g. skip_ownership for self-host bootstrap).
///
/// Returns `(diagnostics, source_map)`.
pub fn check_file_with_options(path: &Path, skip_ownership: bool) -> (Vec<Diagnostic>, SourceMap) {
    check_file_with_options_full(path, skip_ownership, CapabilityMode::Permissive)
}

/// Check a single file with the full option set, including the capability
/// enforcement [`CapabilityMode`] (`Permissive` / `Inferred` / `Strict`).
pub fn check_file_with_options_full(
    path: &Path,
    skip_ownership: bool,
    cap_mode: CapabilityMode,
) -> (Vec<Diagnostic>, SourceMap) {
    match check_front_end(path) {
        Ok(front) => check_analyses(front, path, skip_ownership, cap_mode),
        Err(stopped) => stopped,
    }
}

/// [`check_file_with_options_full`] of `source` as the text of `path` (an
/// editor's unsaved buffer); imports resolve relative to `path`.
pub fn check_text_with_options_full(
    source: &str,
    path: &Path,
    skip_ownership: bool,
    cap_mode: CapabilityMode,
) -> (Vec<Diagnostic>, SourceMap) {
    match check_front_end_source(source, path, &kryos_ast::CfgContext::for_host(false)) {
        Ok(front) => check_analyses(front, path, skip_ownership, cap_mode),
        Err(stopped) => stopped,
    }
}

/// Ownership, capabilities and dependency ceilings over a checked front end.
fn check_analyses(
    front: (kryos_ast::Module, kryos_types::MethodReceivers, Vec<Diagnostic>, SourceMap),
    path: &Path,
    skip_ownership: bool,
    cap_mode: CapabilityMode,
) -> (Vec<Diagnostic>, SourceMap) {
    let (module, receivers, mut diagnostics, source_map) = front;

    // Ownership (skip for self-host bootstrap)
    if !skip_ownership {
        let ownership = analyze_ownership(&module);
        diagnostics.extend(ownership.errors);
    }
    crate::stage_timer::mark("ownership");

    // Capabilities in the selected mode (permissive / inferred / strict),
    // then the project's dependency ceilings (every mode).
    let cap_diags = check_capabilities_qualified(&module, &receivers, cap_mode);
    let ceiling = crate::ceilings::dependency_ceiling_diags(&module, &receivers, path, &cap_diags);
    diagnostics.extend(cap_diags);
    diagnostics.extend(ceiling);
    crate::stage_timer::mark("capabilities");
    crate::stage_timer::total();

    (diagnostics, source_map)
}

/// For `kryos manifest --inferred`: every function and impl method declared in
/// `path` with what the inferred capability pass charges its callers (an
/// annotated one's declaration, an unannotated one's inferred set), after
/// resolving the file's imports and type checking it. `Err` carries the
/// errors that stopped the analysis.
#[allow(clippy::type_complexity)]
pub fn inferred_function_capabilities(
    path: &Path,
) -> Result<Vec<(String, bool, Vec<String>)>, Vec<Diagnostic>> {
    let (module, _receivers, diagnostics, _sm) = check_front_end(path).map_err(|(d, _)| d)?;
    if diagnostics.iter().any(|d| d.is_error()) {
        return Err(diagnostics);
    }
    let entries = kryos_capabilities::effective_capabilities_in_file(&module, CapabilityMode::Inferred, 0);
    Ok(entries
        .into_iter()
        .map(|(name, annotated, caps)| {
            let mut names: Vec<String> = caps.iter().map(|c| c.to_string()).collect();
            names.sort();
            (name, annotated, names)
        })
        .collect())
}

/// A gated call site of one [`FileReportEntry`], 1-based line and column.
#[derive(Debug, Clone, PartialEq)]
pub struct SinkEntry {
    pub callee: String,
    pub caps: Vec<String>,
    pub arg: Option<String>,
    /// A non-literal first argument's source text, whitespace runs collapsed
    /// (a raw pointer cast's operand), so a diff sees the sink reach new data.
    pub arg_expr: Option<String>,
    pub line: u32,
    pub col: u32,
}

/// [`inferred_function_capabilities`]'s entry with the declaration's sinks.
#[derive(Debug, Clone, PartialEq)]
pub struct FileReportEntry {
    pub name: String,
    pub annotated: bool,
    pub caps: Vec<String>,
    pub sinks: Vec<SinkEntry>,
}

/// [`inferred_function_capabilities`] with each declaration's gated call
/// sites (`kryos manifest --inferred`). A call into a function another file
/// declares (the stdlib, a dependency, another module of the program) counts
/// as a sink when that function exercises authority.
///
/// A manifest describes what the source can do on any build, so every `@cfg`
/// profile is analysed (debug and release, for each target OS) and the
/// results are merged per name: caps and sinks are the union, `annotated` is
/// true when any profile annotates it. The host's debug profile must check; a
/// profile that does not type-check cannot be built, so it is skipped. A
/// profile that type-checks but fails the (inferred) capability check fails
/// the report: a security review tool never describes code it would reject.
pub fn inferred_file_report(path: &Path) -> Result<Vec<FileReportEntry>, Vec<Diagnostic>> {
    let host = kryos_ast::CfgContext::for_host(false);
    let mut merged = file_report_for(path, &host).map_err(|(_, d)| d)?;
    for os in ["linux", "windows", "macos"] {
        for release in [false, true] {
            if os == host.target_os && release == host.release {
                continue;
            }
            let ctx = kryos_ast::CfgContext { target_os: os.to_string(), release };
            let entries = match file_report_for(path, &ctx) {
                Ok(entries) => entries,
                Err((ReportFailure::Capabilities, d)) => return Err(d),
                Err((ReportFailure::FrontEnd, _)) => continue,
            };
            for e in entries {
                match merged.iter_mut().find(|m| m.name == e.name) {
                    Some(m) => {
                        m.annotated |= e.annotated;
                        for c in e.caps {
                            if !m.caps.contains(&c) {
                                m.caps.push(c);
                            }
                        }
                        for s in e.sinks {
                            let same = |t: &SinkEntry| {
                                t.callee == s.callee
                                    && t.arg == s.arg
                                    && t.arg_expr == s.arg_expr
                                    && t.line == s.line
                                    && t.col == s.col
                            };
                            if !m.sinks.iter().any(same) {
                                m.sinks.push(s);
                            }
                        }
                    }
                    None => merged.push(e),
                }
            }
        }
    }
    for m in &mut merged {
        m.caps.sort();
        m.sinks.sort_by_key(|s| (s.line, s.col));
    }
    Ok(merged)
}

/// Why [`file_report_for`] produced no report for a profile.
enum ReportFailure {
    /// Did not resolve, parse or type-check.
    FrontEnd,
    /// Type-checked, but the inferred capability check rejects it.
    Capabilities,
}

/// [`inferred_file_report`] for one `@cfg` profile.
fn file_report_for(
    path: &Path,
    cfg: &kryos_ast::CfgContext,
) -> Result<Vec<FileReportEntry>, (ReportFailure, Vec<Diagnostic>)> {
    let (module, receivers, diagnostics, sm) =
        check_front_end_cfg(path, cfg).map_err(|(d, _)| (ReportFailure::FrontEnd, d))?;
    if diagnostics.iter().any(|d| d.is_error()) {
        return Err((ReportFailure::FrontEnd, diagnostics));
    }
    let cap_diags = check_capabilities_qualified(&module, &receivers, CapabilityMode::Inferred);
    let ceiling = crate::ceilings::dependency_ceiling_diags(&module, &receivers, path, &cap_diags);
    let rejected: Vec<Diagnostic> = cap_diags.into_iter().chain(ceiling).filter(|d| d.is_error()).collect();
    if !rejected.is_empty() {
        return Err((ReportFailure::Capabilities, rejected));
    }
    let source_text = |span: kryos_errors::Span| {
        let file = sm.get_file(span.file_id)?;
        let text = file.source.get(span.start as usize..span.end as usize)?;
        Some(normalize_arg_text(text))
    };
    let sorted = |caps: &kryos_capabilities::CapabilitySet| {
        let mut names: Vec<String> = caps.iter().map(|c| c.to_string()).collect();
        names.sort();
        names
    };
    let report = kryos_capabilities::file_capability_report(&module, CapabilityMode::Inferred, 0);
    Ok(report
        .into_iter()
        .map(|r| FileReportEntry {
            caps: sorted(&r.caps),
            sinks: r
                .sinks
                .iter()
                .map(|s| {
                    let (line, col) = sm.offset_to_line_col(s.span.file_id, s.span.start);
                    SinkEntry {
                        callee: s.callee.clone(),
                        caps: sorted(&s.caps),
                        arg: s.arg.clone(),
                        arg_expr: s.arg_span.and_then(source_text),
                        line,
                        col,
                    }
                })
                .collect(),
            name: r.name,
            annotated: r.annotated,
        })
        .collect())
}

/// Lex, parse, resolve and merge imports, expand derives, strip cfg and type
/// check `path`: the shared front of every file check. `Err` is the early
/// stop (unreadable file, lex or parse failure, unresolvable import), with
/// what was reported up to it.
#[allow(clippy::type_complexity)]
fn check_front_end(
    path: &Path,
) -> Result<
    (kryos_ast::Module, kryos_types::MethodReceivers, Vec<Diagnostic>, SourceMap),
    (Vec<Diagnostic>, SourceMap),
> {
    check_front_end_cfg(path, &kryos_ast::CfgContext::for_host(false))
}

/// [`check_front_end`] with `@cfg` evaluated against `cfg` instead of the
/// host's debug profile.
#[allow(clippy::type_complexity)]
fn check_front_end_cfg(
    path: &Path,
    cfg: &kryos_ast::CfgContext,
) -> Result<
    (kryos_ast::Module, kryos_types::MethodReceivers, Vec<Diagnostic>, SourceMap),
    (Vec<Diagnostic>, SourceMap),
> {
    let source = match crate::read_source(path) {
        Ok(s) => s,
        Err(e) => {
            return Err((
                vec![Diagnostic::error(format!(
                    "failed to read {}: {e}",
                    path.display()
                ))],
                SourceMap::default(),
            ));
        }
    };
    check_front_end_source(&source, path, cfg)
}

/// [`check_front_end_cfg`] of `source` as the text of `path` (an editor's
/// unsaved buffer): imports resolve relative to `path`, which need not exist.
#[allow(clippy::type_complexity)]
fn check_front_end_source(
    source: &str,
    path: &Path,
    cfg: &kryos_ast::CfgContext,
) -> Result<
    (kryos_ast::Module, kryos_types::MethodReceivers, Vec<Diagnostic>, SourceMap),
    (Vec<Diagnostic>, SourceMap),
> {
    let mut diagnostics: Vec<Diagnostic> = Vec::new();

    // Source map
    let mut source_map = SourceMap::default();
    let file_id = source_map.add_file(path.to_string_lossy().to_string(), source.to_string());
    resolve::reset_read_sources();
    let _module_memo = resolve::ModuleMemo::begin();
    crate::stage_timer::start();

    // Lex (diagnostics-carrying; see check_file_with_options_full note).
    let (tokens, lex_diags) = Lexer::new(source, file_id).tokenize_with_diagnostics();
    diagnostics.extend(lex_diags);
    crate::stage_timer::mark("lex");
    if diagnostics.iter().any(|d| d.is_error()) {
        return Err((diagnostics, source_map));
    }

    // Parse
    let (parsed_module, parse_diags) = parse_with_diagnostics(tokens);
    diagnostics.extend(parse_diags);
    crate::stage_timer::mark("parse");
    let mut module = match parsed_module {
        Some(module) => module,
        None => return Err((diagnostics, source_map)),
    };

    // Resolve imports
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut visited = HashSet::new();
    visited.insert(canonical);

    // Raw memory is gated at DIRECT USE IN USER CODE: the root module and
    // every non-stdlib module it imports, each scanned before declarations
    // are merged, so the stdlib stays the trusted computing base. See
    // raw_memory_diags and check_raw_memory_direct for why the requirement
    // must not propagate.
    let raw_mem_diags = user_module_diags(&module, path);
    diagnostics.extend(raw_mem_diags);

    let mut imported_decls = Vec::new();
    resolve::reset_import_origins();
    if let Err(import_diags) =
        resolve::resolve_imports(&module, path, &mut visited, &mut imported_decls, false)
    {
        diagnostics.extend(import_diags);
        return Err((diagnostics, source_map));
    }
    let qc = resolve::validate_qualified_calls(&module, &imported_decls);
    if !qc.is_empty() {
        diagnostics.extend(qc);
        return Err((diagnostics, source_map));
    }

    resolve::isolate_builtin_shadows(&mut module, &mut imported_decls);

    // Merge imported declarations before the main module's declarations.
    let mut merged_decls = imported_decls;
    merged_decls.append(&mut module.declarations);
    module.declarations = merged_decls;
    crate::stage_timer::mark("resolve");

    // Expand @derive(...) annotations.
    kryos_ast::expand_derives(&mut module);

    // Strip @cfg(...)-gated decls for the requested profile.
    kryos_ast::strip_cfg(&mut module, cfg);

    // Type check (and elaborate builtin method calls: see compile_module_impl)
    let receivers = type_check_elaborated_receivers(&mut module);
    diagnostics.extend(receivers.0);
    let receivers = receivers.3;
    crate::stage_timer::mark("types");

    Ok((module, receivers, diagnostics, source_map))
}

/// Check source code provided as a string, without producing output.
///
/// Returns `(diagnostics, source_map)`.
pub fn check_source(source: &str, file_name: &str) -> (Vec<Diagnostic>, SourceMap) {
    let mut diagnostics: Vec<Diagnostic> = Vec::new();

    // Start from no stdlib-trust marks, like every other entry point: a mark
    // left by an earlier compile on this thread would exempt a same-named
    // user function from the `any`-slot checks (SEC-3).
    resolve::reset_import_origins();

    // Source map
    let mut source_map = SourceMap::default();
    let file_id = source_map.add_file(file_name.to_string(), source.to_string());

    // Lex
    let tokens = Lexer::new(source, file_id).tokenize();

    // Parse
    let (parsed_module, parse_diags) = parse_with_diagnostics(tokens);
    diagnostics.extend(parse_diags);
    let mut module = match parsed_module {
        Some(module) => module,
        None => return (diagnostics, source_map),
    };

    // Expand @derive(...) annotations.
    kryos_ast::expand_derives(&mut module);

    // Strip @cfg(...)-gated decls for the host (debug mode).
    kryos_ast::strip_cfg(&mut module, &kryos_ast::CfgContext::for_host(false));

    // Type check (and elaborate builtin method calls: see compile_module_impl)
    let receivers = type_check_elaborated_receivers(&mut module);
    diagnostics.extend(receivers.0);
    let receivers = receivers.3;

    // Ownership
    let ownership = analyze_ownership(&module);
    diagnostics.extend(ownership.errors);

    // Capabilities (non-strict by default - string-input check has no CLI
    // surface for the flag; use the file/project entry points to opt in).
    diagnostics.extend(check_capabilities_qualified(&module, &receivers, CapabilityMode::Permissive));

    (diagnostics, source_map)
}

/// Check a project directory without producing output.
pub fn check_project(dir: &Path) -> (Vec<Diagnostic>, SourceMap) {
    check_project_with_options(dir, CapabilityMode::Permissive)
}

/// Check a project directory with the given capability [`CapabilityMode`].
pub fn check_project_with_options(
    dir: &Path,
    cap_mode: CapabilityMode,
) -> (Vec<Diagnostic>, SourceMap) {
    let manifest_path = dir.join("kryos.toml");
    let manifest = match kryos_package::Manifest::from_file(&manifest_path) {
        Ok(m) => m,
        Err(e) => {
            return (
                vec![Diagnostic::error(format!(
                    "failed to load project manifest: {e}"
                ))],
                SourceMap::default(),
            );
        }
    };

    // Effective mode: an explicit CLI mode (anything but the Permissive
    // default) wins; otherwise the project's `[capabilities] mode` in
    // kryos.toml applies; otherwise the compiler default (Permissive).
    let cap_mode = if matches!(cap_mode, CapabilityMode::Permissive) {
        manifest
            .capabilities
            .mode
            .as_deref()
            .and_then(CapabilityMode::from_str)
            .unwrap_or(CapabilityMode::Permissive)
    } else {
        cap_mode
    };

    let src_dir = dir.join("src");
    if !src_dir.is_dir() {
        return (
            vec![Diagnostic::error(format!(
                "project has no src/ directory: {}",
                src_dir.display()
            ))],
            SourceMap::default(),
        );
    }

    let source_files = collect_kry_files(&src_dir);
    if source_files.is_empty() {
        return (
            vec![Diagnostic::error(format!(
                "no .kry source files found in {}",
                src_dir.display()
            ))],
            SourceMap::default(),
        );
    }

    let mut all_diagnostics = Vec::new();
    let combined_source_map = SourceMap::default();

    for file_path in &source_files {
        // Honour the capability mode at the per-file pass so each file in the
        // project sees the same deny-by-default policy.
        let (diags, _sm) = check_file_with_options_full(file_path, false, cap_mode);
        all_diagnostics.extend(diags);
    }

    (all_diagnostics, combined_source_map)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Render all diagnostics in a `CompileResult` to a human-readable string.
pub fn render_diagnostics(result: &CompileResult) -> String {
    let mut out = String::new();
    for diag in &result.diagnostics {
        out.push_str(&kryos_errors::render_diagnostic(diag, &result.source_map));
    }
    out
}

/// Recursively collect all `.kry` files under a directory.
fn collect_kry_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(collect_kry_files(&path));
            } else if path.extension().and_then(|e| e.to_str()) == Some("kry") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;

    fn config() -> BuildConfig {
        BuildConfig {
            input: String::new(),
            output: None,
            mode: BuildMode::Release,
            output_type: OutputType::Binary,
            target: None,
            capabilities: Vec::new(),
            verbose: false,
            skip_ownership: false,
            lto: false,
            debug_info: false,
            use_cache: true,
            split_async_awaits: true,
            strict_capabilities: false,
            capability_mode: CapabilityMode::Inferred,
        }
    }

    /// Security review C2: a cached executable embeds the runtime libraries
    /// and was checked against one trusted stdlib, so all three are part of
    /// its key.
    #[test]
    fn the_key_covers_the_trusted_stdlib_and_the_runtime_libs() {
        let fp = pipeline_fingerprint(Path::new("main.kry"), &config(), None);
        for part in ["|trusted=", "|rt=", "|native="] {
            assert!(fp.contains(part), "{part} missing from {fp}");
        }
    }

    #[test]
    fn a_rebuilt_runtime_lib_is_a_different_key() {
        let dir = std::env::temp_dir().join(format!("kryos_libfp_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let lib = dir.join("kryos_rt.lib");
        fs::write(&lib, b"one").unwrap();
        let a = lib_fingerprint(Some(&lib));
        fs::write(&lib, b"three").unwrap();
        assert_ne!(a, lib_fingerprint(Some(&lib)));
        assert_eq!(lib_fingerprint(None), "none");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Re-review L1: spacing is kept inside every string literal, also one
    /// nested in an interpolation, and a `'"'` char literal does not open a
    /// string; outside literals whitespace runs collapse.
    #[test]
    fn arg_text_keeps_every_literal_verbatim() {
        assert_eq!(normalize_arg_text("  key(  \"a  b\"  )  "), "key( \"a  b\" )");
        assert_eq!(normalize_arg_text("\"{ \"A  B\" }\""), "\"{ \"A  B\" }\"");
        assert_ne!(normalize_arg_text("\"{ \"A  B\" }\""), normalize_arg_text("\"{ \"A B\" }\""));
        assert_eq!(normalize_arg_text("pick('\"',   \"a  b\")"), "pick('\"', \"a  b\")");
        assert_eq!(normalize_arg_text("f('x',  \"a\\\"  b\")"), "f('x', \"a\\\"  b\")");
        assert_eq!(normalize_arg_text("\"{{  }}\",   x"), "\"{{  }}\", x");
    }
}
