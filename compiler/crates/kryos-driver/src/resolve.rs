//! Module resolution - resolves `use foo` to a file path on disk.
//!
//! Resolution order for `use foo` when the importing file is `/path/to/main.kry`:
//! 1. `/path/to/foo.kry`         (sibling file)
//! 2. `/path/to/foo/mod.kry`     (directory module)
//!
//! For project builds (when a `src/` directory exists):
//! 3. `<project_root>/src/foo.kry`
//! 4. `<project_root>/src/foo/mod.kry`
//!
//! For stdlib imports (`use std::foo`):
//! 5. `<stdlib_dir>/foo.kry`     (strip `std` prefix, look in stdlib dir)
//! 6. `<stdlib_dir>/foo/mod.kry`

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use kryos_ast::{Block, Decl, Expr, ImportPath, Module, Param, Pattern, Stmt, StringPart};
use kryos_errors::Diagnostic;
use kryos_lexer::Lexer;
use kryos_parser::parse;

/// Diagnostics helper (`kryos doctor`): where the stdlib would resolve for a
/// file in the current working directory. Same order as real imports.
pub fn resolve_stdlib_dir_for_diagnostics() -> Option<PathBuf> {
    find_stdlib_dir(Path::new("."))
}

/// The trusted stdlib directory, canonical; `None` when there is none or it
/// does not resolve. Only this directory is exempt from dependency
/// ceilings: `KRYOS_STDLIB_DIR` or a `stdlib/` beside a project is ordinary
/// code, chosen by whoever lays the project out.
pub fn trusted_stdlib_dir_canonical(importing_file: &Path) -> Option<PathBuf> {
    find_trusted_stdlib_dir(importing_file).and_then(|d| fs::canonicalize(d).ok())
}

/// A note for a raw-memory rejection in `module`, an imported file that
/// sits in the stdlib `use std::` reads from while that stdlib is not the
/// trusted one (a binary built with `CARGO_TARGET_DIR` outside the checkout,
/// or copied away from it). The rejection stands; the note says how the
/// person running the compiler trusts that directory on purpose. No note
/// when the root file itself lies inside that directory: a project laid out
/// under a `stdlib/` folder is never one to suggest trusting.
pub fn untrusted_stdlib_note_for(module: &Path, root_file: &Path) -> Option<String> {
    untrusted_stdlib_note(
        module,
        root_file,
        find_stdlib_dir(root_file).as_deref(),
        find_trusted_stdlib_dir(root_file).as_deref(),
    )
}

fn untrusted_stdlib_note(
    module: &Path,
    root_file: &Path,
    stdlib: Option<&Path>,
    trusted: Option<&Path>,
) -> Option<String> {
    let stdlib = stdlib?;
    if !is_within_trusted(module, stdlib)
        || is_within_trusted(root_file, stdlib)
        || trusted.is_some_and(|t| is_within_trusted(module, t))
    {
        return None;
    }
    let canonical = fs::canonicalize(stdlib).unwrap_or_else(|_| stdlib.to_path_buf());
    let text = canonical.display().to_string();
    let shown = text.strip_prefix(r"\\?\").unwrap_or(&text);
    Some(format!(
        "`{shown}` is the stdlib `use std::` reads from, but it is not trusted with raw memory: this kryos binary has no `stdlib/` beside it and does not run from its source checkout. If this is your toolchain's stdlib, set {TRUSTED_STDLIB_ENV}={shown}"
    ))
}

/// Locate the Kryos stdlib directory.
///
/// Search order:
/// 1. `KRYOS_STDLIB_DIR` environment variable (for testing and overrides).
/// 2. `<exe_dir>/stdlib` or `<exe_dir>/../stdlib` (distribution layouts).
/// 3. Walk up from `CARGO_MANIFEST_DIR` (compile-time) to find `stdlib/`.
/// 4. Walk up from `importing_file` to find `stdlib/`.
fn find_stdlib_dir(importing_file: &Path) -> Option<PathBuf> {
    find_stdlib_dir_impl(importing_file, true)
}

/// The stdlib that is TRUSTED with raw memory (see
/// `user_modules_in_import_graph`): the directory the toolchain itself
/// resolves to, ignoring `KRYOS_STDLIB_DIR`. That variable decides where
/// `use std::..` is read from, which is its job, but it must not also decide
/// which code is exempt from the raw-memory gate -- pointing it at a
/// directory of the user's own modules exempted them, on a default release
/// build. It never stands in for a missing trusted stdlib (see
/// `trusted_stdlib_dir`). The parameter is kept so every call site names
/// the file it asks for; the answer does not depend on it.
fn find_trusted_stdlib_dir(_importing_file: &Path) -> Option<PathBuf> {
    let exe_dir = env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf));
    trusted_stdlib_dir(
        env::var_os(TRUSTED_STDLIB_ENV).map(PathBuf::from),
        exe_dir.as_deref(),
        option_env!("CARGO_MANIFEST_DIR").map(Path::new),
    )
}

/// Names a trusted stdlib directory outright, for a toolchain run outside
/// both its distribution layout and its source checkout. Only the person
/// running the compiler can set it; nothing a dependency ships can.
const TRUSTED_STDLIB_ENV: &str = "KRYOS_TRUSTED_STDLIB_DIR";

/// The pure core of `find_trusted_stdlib_dir`, with the process inputs
/// passed in so a test can reproduce an installed layout.
///
/// Only toolchain-owned locations are trusted, in this order:
/// 1. `KRYOS_TRUSTED_STDLIB_DIR`. When set it is the only answer: a set
///    but missing directory trusts nothing rather than falling through.
/// 2. `<exe_dir>/stdlib` or `<exe_dir>/../stdlib` (release archives).
/// 3. `<workspace>/stdlib` of the source checkout this binary was built
///    from, i.e. two levels above the compile-time manifest dir, and only
///    while that checkout still exists and the running binary lies inside
///    it (the path is a build machine's, not the user's).
///
/// Never `KRYOS_STDLIB_DIR` and never an ancestor of the importing file:
/// both are chosen by whoever lays out the project, so either one would
/// let a package exempt its own code from the raw-memory gate. With no
/// trusted stdlib, nothing is exempt (`use std::..` still reads from
/// `KRYOS_STDLIB_DIR`, gated like user code).
fn trusted_stdlib_dir(
    explicit: Option<PathBuf>,
    exe_dir: Option<&Path>,
    manifest_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = explicit {
        return dir.is_dir().then_some(dir);
    }
    if let Some(exe_dir) = exe_dir {
        for candidate in [exe_dir.join("stdlib"), exe_dir.join("..").join("stdlib")] {
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    let manifest_dir = manifest_dir.filter(|m| m.join("Cargo.toml").is_file())?;
    let checkout = manifest_dir.parent()?.parent()?;
    // The manifest path is embedded at build time; it vouches only for a
    // binary that still runs from inside that checkout.
    if !exe_dir.is_some_and(|e| is_within_trusted(e, checkout)) {
        return None;
    }
    let stdlib = checkout.join("stdlib");
    stdlib.is_dir().then_some(stdlib)
}

/// Whether `path` lies inside `trusted`, judged on resolved paths only: a
/// path that does not resolve is never trusted. Two spellings of one
/// directory (`C:\x` and `\\localhost\C$\x`) canonicalize to different text,
/// so when the text does not match, an ancestor of `path` counts as
/// `trusted` when it is the same directory by file identity (see
/// `file_identity`). Any error is a no.
pub(crate) fn is_within_trusted(path: &Path, trusted: &Path) -> bool {
    let (Ok(p), Ok(t)) = (fs::canonicalize(path), fs::canonicalize(trusted)) else { return false };
    if p.starts_with(&t) {
        return true;
    }
    let Some(t_id) = file_identity(&t) else { return false };
    p.ancestors().any(|a| file_identity(a).is_some_and(|h| h == t_id))
}

/// A file's identity: device and inode on Unix.
#[cfg(not(windows))]
fn file_identity(p: &Path) -> Option<same_file::Handle> {
    same_file::Handle::from_path(p).ok()
}

/// A file's identity on Windows: the path the local mount manager gives the
/// open file, in volume-GUID form (`\\?\Volume{..}\..`). It takes nothing
/// the volume reports about itself: a volume serial and file ids can be
/// forged by an SMB server or a crafted disk image (P0 security audit), and
/// the 64-bit file index is not unique on ReFS (review R2). A file with no
/// local volume (a network path) has no identity, so it is never trusted.
#[cfg(windows)]
fn file_identity(p: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFinalPathNameByHandleW(file: *mut std::ffi::c_void, path: *mut u16, len: u32, flags: u32) -> u32;
    }
    const VOLUME_NAME_GUID: u32 = 0x1;
    // Needed to open a directory; access 0 asks for attributes only.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    let f = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(p)
        .ok()?;
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `f` is open for the whole call and `buf` is writable for
        // the `buf.len()` u16s passed.
        let n = unsafe { GetFinalPathNameByHandleW(f.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, VOLUME_NAME_GUID) } as usize;
        if n == 0 {
            return None;
        }
        if n < buf.len() {
            return Some(PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])));
        }
        // Too small: `n` is the size needed, terminator included.
        buf.resize(n + 1, 0);
    }
}

fn find_stdlib_dir_impl(importing_file: &Path, honor_env: bool) -> Option<PathBuf> {
    // 1. Env var override
    if honor_env {
        if let Ok(dir) = env::var("KRYOS_STDLIB_DIR") {
            let p = PathBuf::from(dir);
            if p.is_dir() {
                return Some(p);
            }
        }
    }

    // 2. Relative to the running executable (distribution layouts).
    //    Release archives ship `stdlib/` next to the binary (`kryos.exe` at
    //    the root) or one level up (`bin/kryos.exe`). Without this, a
    //    downloaded release can only find its own stdlib via the env var --
    //    the compile-time CARGO_MANIFEST_DIR below points at the build
    //    machine's checkout, which does not exist on user machines.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            for candidate in [exe_dir.join("stdlib"), exe_dir.join("..").join("stdlib")] {
                if candidate.is_dir() {
                    return Some(candidate);
                }
            }
        }
    }

    // 3. Walk up from CARGO_MANIFEST_DIR (compile-time constant)
    let manifest_dir = option_env!("CARGO_MANIFEST_DIR");
    if let Some(dir) = manifest_dir {
        let mut ancestor = PathBuf::from(dir);
        loop {
            let stdlib = ancestor.join("stdlib");
            if stdlib.is_dir() {
                return Some(stdlib);
            }
            if !ancestor.pop() {
                break;
            }
        }
    }

    // 4. Walk up from the importing file
    if let Some(parent) = importing_file.parent() {
        let mut ancestor = parent.to_path_buf();
        loop {
            let stdlib = ancestor.join("stdlib");
            if stdlib.is_dir() {
                return Some(stdlib);
            }
            if !ancestor.pop() {
                break;
            }
        }
    }

    None
}

/// Errors that can occur during module resolution.
#[derive(Debug)]
pub enum ResolveError {
    /// The module file could not be found.
    NotFound {
        module_name: String,
        search_paths: Vec<PathBuf>,
    },
    /// A circular import was detected.
    CircularImport {
        module_name: String,
        chain: Vec<String>,
    },
    /// Failed to read a module file.
    ReadError { path: PathBuf, error: String },
    /// Failed to parse a module file.
    ParseError {
        path: PathBuf,
        diagnostics: Vec<Diagnostic>,
    },
    /// A module file matched only because the host filesystem is
    /// case-insensitive (Windows/macOS). The import would fail on a
    /// case-sensitive filesystem (Linux/CI), so reject it for portability.
    CaseMismatch { requested: String, actual: String },
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::NotFound {
                module_name,
                search_paths,
            } => {
                write!(f, "module `{module_name}` not found; searched: ")?;
                for (i, p) in search_paths.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", p.display())?;
                }
                Ok(())
            }
            ResolveError::CircularImport { module_name, chain } => {
                write!(
                    f,
                    "circular import detected for `{module_name}`: {}",
                    chain.join(" -> ")
                )
            }
            ResolveError::ReadError { path, error } => {
                write!(f, "failed to read module '{}': {error}", path.display())
            }
            ResolveError::ParseError { path, .. } => {
                write!(f, "failed to parse module '{}'", path.display())
            }
            ResolveError::CaseMismatch { requested, actual } => {
                write!(
                    f,
                    "module `{requested}` resolved to `{actual}` only because this \
                     filesystem is case-insensitive; the import would fail on \
                     Linux/CI -- use the exact case `{actual}`"
                )
            }
        }
    }
}

/// Resolve a module path (one or more segments) to a file path.
///
/// `segments` contains the path components, e.g. `["ml", "math"]` for `use ml::math`.
/// `importing_file` is the path to the file that contains the `use` statement.
/// Verify that the resolved file's on-disk leaf name matches the requested
/// module's final segment case-sensitively. On a case-insensitive filesystem
/// (Windows/macOS) `is_file()` matches `String.kry` for a `string` request,
/// which would then fail to compile on a case-sensitive filesystem. Returns
/// the real on-disk leaf name when it differs (caller turns it into an error);
/// `None` means the case is fine (or the check could not run -- fail open).
fn resolved_leaf_case_mismatch(resolved: &Path, segments: &[String]) -> Option<String> {
    let last = segments.last()?;
    let canon = std::fs::canonicalize(resolved).ok()?;
    let comps: Vec<String> = canon
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(str::to_string))
        .collect();
    let n = comps.len();
    if n == 0 {
        return None;
    }
    let leaf = &comps[n - 1];
    // `use pkg` reaching a dependency's `src/lib.kry` through its
    // `.kryos/deps/pkg.redirect`: the leaf is named for its role, not the
    // module (only that branch yields `lib.kry` for a request not named lib).
    if leaf == "lib.kry" && segments.len() == 1 && !last.eq_ignore_ascii_case("lib") {
        return None;
    }
    // A directory module resolves to `<name>/mod.kry`; the module leaf is the
    // directory name one component up. A file module is `<name>.kry`.
    let (actual_leaf, requested_ok) = if leaf.eq_ignore_ascii_case("mod.kry") {
        if n < 2 {
            return None;
        }
        (comps[n - 2].clone(), comps[n - 2] == *last)
    } else {
        let stem = leaf.strip_suffix(".kry").unwrap_or(leaf).to_string();
        let ok = stem == *last;
        (stem, ok)
    };
    if requested_ok {
        None
    } else {
        Some(actual_leaf)
    }
}

pub fn resolve_module_path(
    segments: &[String],
    importing_file: &Path,
) -> Result<PathBuf, ResolveError> {
    resolve_module_path_via(segments, importing_file).map(|(p, _)| p)
}

/// [`resolve_module_path`], plus the package name when the path was found
/// through a `.kryos/deps/<name>.redirect` (dependency ceilings key on it).
fn resolve_module_path_via(
    segments: &[String],
    importing_file: &Path,
) -> Result<(PathBuf, Option<String>), ResolveError> {
    let (resolved, via) = resolve_module_path_inner(segments, importing_file)?;
    if let Some(actual) = resolved_leaf_case_mismatch(&resolved, segments) {
        return Err(ResolveError::CaseMismatch {
            requested: segments.join("::"),
            actual,
        });
    }
    Ok((resolved, via))
}

fn resolve_module_path_inner(
    segments: &[String],
    importing_file: &Path,
) -> Result<(PathBuf, Option<String>), ResolveError> {
    let module_name = segments.join("::");
    let parent = importing_file.parent().unwrap_or_else(|| Path::new("."));

    let mut search_paths = Vec::new();

    // Build relative path from segments: ["ml", "math"] -> ml/math
    let relative: PathBuf = segments.iter().collect();

    // 1. Sibling file: /path/to/ml/math.kry
    let sibling = parent.join(&relative).with_extension("kry");
    search_paths.push(sibling.clone());
    if sibling.is_file() {
        return Ok((sibling, None));
    }

    // 2. Directory module: /path/to/ml/math/mod.kry
    let dir_mod = parent.join(&relative).join("mod.kry");
    search_paths.push(dir_mod.clone());
    if dir_mod.is_file() {
        return Ok((dir_mod, None));
    }

    // 3. Project src/ directory: walk up to find a parent with src/
    let mut ancestor = parent.to_path_buf();
    loop {
        let src_dir = ancestor.join("src");
        if src_dir.is_dir() {
            let src_sibling = src_dir.join(&relative).with_extension("kry");
            search_paths.push(src_sibling.clone());
            if src_sibling.is_file() {
                return Ok((src_sibling, None));
            }

            let src_dir_mod = src_dir.join(&relative).join("mod.kry");
            search_paths.push(src_dir_mod.clone());
            if src_dir_mod.is_file() {
                return Ok((src_dir_mod, None));
            }
            break;
        }
        if !ancestor.pop() {
            break;
        }
    }

    // 4. Package dep redirect: walk up to find a parent containing
    //    `.kryos/deps/<first_segment>.redirect`. The redirect file contains
    //    `path = "<dir>"` pointing at the dep's project root. We then look
    //    inside `<dir>/src/` for the remaining segments (or `<dir>/src/<name>.kry`
    //    when only the package name was used).
    if !segments.is_empty() {
        let pkg = &segments[0];
        let mut ancestor = parent.to_path_buf();
        loop {
            let redirect = ancestor.join(".kryos").join("deps").join(format!("{pkg}.redirect"));
            if redirect.is_file() {
                if let Some(dep_root) = redirect_dep_root(&redirect, &ancestor) {
                    let dep_src = dep_root.join("src");
                    // `use pkg` → src/lib.kry or src/<pkg>.kry
                    if segments.len() == 1 {
                        let lib = dep_src.join("lib.kry");
                        search_paths.push(lib.clone());
                        if lib.is_file() { return Ok((lib, Some(pkg.clone()))); }
                        let named = dep_src.join(format!("{pkg}.kry"));
                        search_paths.push(named.clone());
                        if named.is_file() { return Ok((named, Some(pkg.clone()))); }
                    } else {
                        // `use pkg::a::b` → src/a/b.kry or src/a/b/mod.kry
                        let sub: PathBuf = segments[1..].iter().collect();
                        let f = dep_src.join(&sub).with_extension("kry");
                        search_paths.push(f.clone());
                        if f.is_file() { return Ok((f, Some(pkg.clone()))); }
                        let d = dep_src.join(&sub).join("mod.kry");
                        search_paths.push(d.clone());
                        if d.is_file() { return Ok((d, Some(pkg.clone()))); }
                    }
                }
                break;
            }
            if !ancestor.pop() { break; }
        }
    }

    // 5. Stdlib fallback: if the first segment is "std" and there are 2+ segments,
    //    strip the "std" prefix and look in the stdlib directory.
    if segments.len() >= 2 && segments[0] == "std" {
        if let Some(stdlib_dir) = find_stdlib_dir(importing_file) {
            let stdlib_relative: PathBuf = segments[1..].iter().collect();

            let stdlib_file = stdlib_dir.join(&stdlib_relative).with_extension("kry");
            search_paths.push(stdlib_file.clone());
            if stdlib_file.is_file() {
                return Ok((stdlib_file, None));
            }

            let stdlib_mod = stdlib_dir.join(&stdlib_relative).join("mod.kry");
            search_paths.push(stdlib_mod.clone());
            if stdlib_mod.is_file() {
                return Ok((stdlib_mod, None));
            }
        }
    }

    MISSING_SOURCES.with(|m| m.borrow_mut().extend(search_paths.iter().cloned()));
    Err(ResolveError::NotFound {
        module_name,
        search_paths,
    })
}

/// Extract import declarations from a module's AST.
///
/// Returns the full `ImportPath` (segments, alias, selective items) for each import.
pub fn extract_imports(module: &Module) -> Vec<(ImportPath, kryos_errors::Span)> {
    module
        .declarations
        .iter()
        .filter_map(|decl| {
            if let Decl::Import { path, span, .. } = decl {
                Some((path.clone(), *span))
            } else {
                None
            }
        })
        .collect()
}

thread_local! {
    /// Every module file the current compile read (the stdlib's included):
    /// canonical path -> hash of its text. The build cache keys on this, so an
    /// edit to an imported module (or a different stdlib directory) can never be
    /// answered with an artifact built from the old text (B8).
    static READ_SOURCES: RefCell<std::collections::BTreeMap<String, String>> =
        const { RefCell::new(std::collections::BTreeMap::new()) };
    /// Every path an import that was not found was looked for at: creating
    /// one of them changes what the program compiles to.
    static MISSING_SOURCES: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// Forget the module files recorded so far. Call at the start of a compile.
pub fn reset_read_sources() {
    READ_SOURCES.with(|r| r.borrow_mut().clear());
    MISSING_SOURCES.with(|m| m.borrow_mut().clear());
    MODULE_LINES.with(|m| m.borrow_mut().clear());
    MODULE_READS.with(|n| n.set(0));
    IMPORTS_RESOLVED.with(|r| r.set(false));
    MODULE_MEMO.with(|m| {
        if let Some(m) = m.borrow_mut().as_mut() {
            m.clear();
        }
    });
}

thread_local! {
    static IMPORTS_RESOLVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the compile since the last [`reset_read_sources`] got as far as
/// resolving its root's imports. When it did not (the root failed to lex or
/// parse), the read record is empty without saying the program imports
/// nothing, so a session must not evict on it (v1.6 E3).
pub fn imports_resolved() -> bool {
    IMPORTS_RESOLVED.with(|r| r.get())
}

/// What one compile read: see [`take_read_set`].
#[derive(Default)]
pub(crate) struct ReadSet {
    sources: std::collections::BTreeMap<String, String>,
    missing: Vec<PathBuf>,
    lines: std::collections::BTreeMap<u32, (String, String)>,
}

impl ReadSet {
    pub(crate) fn extend(&mut self, other: ReadSet) {
        self.sources.extend(other.sources);
        for p in other.missing {
            if !self.missing.contains(&p) {
                self.missing.push(p);
            }
        }
        self.lines.extend(other.lines);
    }
}

/// Take the record of what the compile so far read, leaving it empty. A
/// command that runs several compiles (`check` of a project) takes each one's
/// and [`restore_read_set`]s the union, so `kryos watch` and a session see
/// every file any of them read.
pub(crate) fn take_read_set() -> ReadSet {
    ReadSet {
        sources: READ_SOURCES.with(|r| std::mem::take(&mut *r.borrow_mut())),
        missing: MISSING_SOURCES.with(|m| std::mem::take(&mut *m.borrow_mut())),
        lines: MODULE_LINES.with(|m| std::mem::take(&mut *m.borrow_mut())),
    }
}

/// Merge `set` into the current record (see [`take_read_set`]).
pub(crate) fn restore_read_set(set: ReadSet) {
    let mut cur = take_read_set();
    cur.extend(set);
    READ_SOURCES.with(|r| *r.borrow_mut() = cur.sources);
    MISSING_SOURCES.with(|m| *m.borrow_mut() = cur.missing);
    MODULE_LINES.with(|m| *m.borrow_mut() = cur.lines);
}

thread_local! {
    static MODULE_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many module files were read from disk since the last
/// [`reset_read_sources`].
pub fn module_reads() -> u64 {
    MODULE_READS.with(|n| n.get())
}

thread_local! {
    /// file id -> (path as imported, text) for every module file read since
    /// the last [`reset_read_sources`].
    static MODULE_LINES: RefCell<std::collections::BTreeMap<u32, (String, String)>> =
        const { RefCell::new(std::collections::BTreeMap::new()) };
}

fn record_module_lines(file_id: u32, path: &Path, source: &str) {
    MODULE_LINES.with(|m| {
        m.borrow_mut()
            .insert(file_id, (path.to_string_lossy().to_string(), source.to_string()));
    });
}

/// Register every module file this compile read in `sm` at its own file id,
/// so a diagnostic span inside an imported module resolves to its file,
/// line and column like one in the root file.
pub fn register_module_sources(sm: &mut kryos_errors::SourceMap) {
    MODULE_LINES.with(|m| {
        for (id, (path, source)) in m.borrow().iter() {
            if sm.get_file(*id).is_none() {
                sm.add_file_at(*id, path.clone(), source.clone());
            }
        }
    });
}

/// The paths imports that were not found were searched at since the last
/// [`reset_read_sources`]: `kryos watch` polls them for creation.
pub fn missing_source_paths() -> Vec<PathBuf> {
    MISSING_SOURCES.with(|m| m.borrow().clone())
}

/// Record the module at `canonical` (already canonical: see
/// `parse_module_file`) as read by this compile, with the hash of its text.
fn record_read_source(canonical: &Path, source: &str) {
    // SHA-256, not a 64-bit hash: this text enters the build-cache key, and a
    // module's author must not be able to collide it with another build's.
    let hash = kryos_package::sha256::sha256_hex(source.as_bytes());
    READ_SOURCES.with(|r| {
        r.borrow_mut().insert(canonical.to_string_lossy().to_string(), hash);
    });
}

/// Every module file read since the last [`reset_read_sources`] (canonical
/// paths, the stdlib's included): what `kryos watch` polls for changes.
pub fn read_source_paths() -> Vec<std::path::PathBuf> {
    READ_SOURCES.with(|r| r.borrow().keys().map(std::path::PathBuf::from).collect())
}

/// Path and content hash of every module file read since the last
/// [`reset_read_sources`], in path order, each field length-prefixed (a
/// path may hold `=` or a newline): a stable, unambiguous text for the
/// build-cache key.
pub fn read_sources_fingerprint() -> String {
    READ_SOURCES.with(|r| {
        let entries: Vec<String> =
            r.borrow().iter().map(|(p, h)| crate::build_cache::frame(&[p, h])).collect();
        let refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        crate::build_cache::frame(&refs)
    })
}

/// The stdlib directory `use std::..` resolves against for `importing_file`,
/// as the build cache records it ("none" when no stdlib is found).
pub fn stdlib_dir_fingerprint(importing_file: &Path) -> String {
    find_stdlib_dir(importing_file)
        .map(|d| fs::canonicalize(&d).unwrap_or(d).to_string_lossy().to_string())
        .unwrap_or_else(|| "none".to_string())
}

/// Imported module file ids, one per canonical path for the whole process:
/// a `CompileSession` reuses a module's AST (and so the ids in its spans) on
/// whatever thread compiles next, so an id must never mean a different file
/// on another thread.
static MODULE_FILE_IDS: std::sync::LazyLock<std::sync::Mutex<HashMap<PathBuf, u32>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn module_file_ids() -> std::sync::MutexGuard<'static, HashMap<PathBuf, u32>> {
    MODULE_FILE_IDS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// File ids of imported modules start here, clear of the ids a compilation's own `SourceMap`
/// hands out (0 for the file being compiled) and of the checker's export tags (the top bits).
pub const MODULE_FILE_ID_BASE: u32 = 1 << 20;

/// Every imported module file read in this process, canonical path and file id.
pub fn module_file_paths() -> Vec<(PathBuf, u32)> {
    module_file_ids().iter().map(|(p, id)| (p.clone(), *id)).collect()
}

/// One `use` the last [`resolve_imports`] followed: the importing file, the
/// imported file (both canonical) and the package whose
/// `.kryos/deps/<name>.redirect` it went through, if any.
#[derive(Debug, Clone)]
pub struct ImportEdge {
    pub importer: PathBuf,
    pub imported: PathBuf,
    pub via_package: Option<String>,
}

thread_local! {
    static IMPORT_EDGES: RefCell<Vec<ImportEdge>> = const { RefCell::new(Vec::new()) };
}

/// The import graph of the last [`resolve_imports`] on this thread, every
/// edge (a file imported twice has two).
pub fn import_edges() -> Vec<ImportEdge> {
    IMPORT_EDGES.with(|e| e.borrow().clone())
}

/// The dependency root a `.kryos/deps/<name>.redirect` names (its
/// `path = "<dir>"` line), relative paths taken from `project_root`.
pub fn redirect_dep_root(redirect: &Path, project_root: &Path) -> Option<PathBuf> {
    let content = crate::read_source(redirect).ok()?;
    let line = content.lines().map(str::trim).find(|l| l.starts_with("path"))?;
    let rest = line["path".len()..].trim_start_matches(|c: char| c.is_whitespace() || c == '=');
    let dep_path = rest.trim().trim_matches('"');
    Some(if Path::new(dep_path).is_absolute() {
        PathBuf::from(dep_path)
    } else {
        project_root.join(dep_path)
    })
}

/// The file id of the module at `canonical` (already canonical).
fn module_file_id(canonical: &Path) -> u32 {
    let key = canonical.to_path_buf();
    let mut m = module_file_ids();
    let next = MODULE_FILE_ID_BASE + m.len() as u32;
    *m.entry(key).or_insert(next)
}

/// A warm `CompileSession`'s parsed modules: canonical path -> (the whole
/// text, AST). An entry is reused only while the file's text is byte-for-byte
/// the same (compared in full, never by a hash that could collide).
pub type ParseCache = HashMap<PathBuf, (std::sync::Arc<str>, std::sync::Arc<Module>)>;

thread_local! {
    static PARSE_CACHE: RefCell<Option<ParseCache>> = const { RefCell::new(None) };
    static MODULE_PARSES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The modules this compile already read, by the path they were read at:
    /// the import passes each walk the import graph, and every walk after the
    /// first reuses the first read instead of reading and parsing again. Live
    /// only inside a [`ModuleMemo`]; [`reset_read_sources`] empties it, so a
    /// hit never skips recording a read for the current compile.
    static MODULE_MEMO: RefCell<Option<HashMap<PathBuf, std::sync::Arc<Module>>>> = const { RefCell::new(None) };
}

/// One compile's module memo (see `MODULE_MEMO`): active from
/// [`ModuleMemo::begin`] until the guard drops, also on a panic. Outside one,
/// every import pass reads its modules from disk.
pub struct ModuleMemo {
    outer_active: bool,
}

impl ModuleMemo {
    /// Start a memo for the compile that follows. A compile entered from
    /// inside another gets its own; when it ends the outer compile's memo
    /// comes back EMPTY, since the inner compile reset the read record the
    /// outer memo's hits relied on.
    #[must_use]
    pub fn begin() -> Self {
        let outer_active = MODULE_MEMO.with(|m| m.borrow_mut().replace(HashMap::new()).is_some());
        ModuleMemo { outer_active }
    }
}

impl Drop for ModuleMemo {
    fn drop(&mut self) {
        let restored = self.outer_active.then(HashMap::new);
        MODULE_MEMO.with(|m| *m.borrow_mut() = restored);
    }
}

/// Use `cache` for the module parses on this thread until [`take_parse_cache`].
pub fn install_parse_cache(cache: ParseCache) {
    PARSE_CACHE.with(|c| *c.borrow_mut() = Some(cache));
    MODULE_PARSES.with(|n| n.set(0));
}

/// Remove the installed cache, with how many modules were parsed (cache
/// misses) since [`install_parse_cache`].
pub fn take_parse_cache() -> (ParseCache, u64) {
    let cache = PARSE_CACHE.with(|c| c.borrow_mut().take()).unwrap_or_default();
    (cache, MODULE_PARSES.with(|n| n.get()))
}

/// Parse the module file at `canonical` (the one canonical path its importer
/// computed, and decided stdlib trust from) and return its AST. The read,
/// the parse-cache key, the read record and the file id all use that same
/// path: canonicalizing again for any of them would let a symlink or
/// junction swapped in between pair one file's text with another's
/// identity. `shown` is the path as imported, for messages and traces.
fn parse_module_file(canonical: &Path, shown: &Path) -> Result<std::sync::Arc<Module>, ResolveError> {
    let memo = MODULE_MEMO.with(|m| m.borrow().as_ref().and_then(|m| m.get(canonical).cloned()));
    if let Some(module) = memo {
        return Ok(module);
    }
    let module = read_and_parse_module(canonical, shown)?;
    MODULE_MEMO.with(|m| {
        if let Some(m) = m.borrow_mut().as_mut() {
            m.insert(canonical.to_path_buf(), module.clone());
        }
    });
    Ok(module)
}

fn read_and_parse_module(canonical: &Path, shown: &Path) -> Result<std::sync::Arc<Module>, ResolveError> {
    let source = crate::read_source(canonical).map_err(|e| ResolveError::ReadError {
        path: shown.to_path_buf(),
        error: e.to_string(),
    })?;
    MODULE_READS.with(|n| n.set(n.get() + 1));
    record_read_source(canonical, &source);
    let key = canonical.to_path_buf();
    // Every module gets its own file id in its source positions: the checker exports types to the
    // MIR keyed by span, and two modules lexed with one id shared spans (a user `let` took the type
    // of a stdlib `let` at the same offsets). The id is stable per path within a process.
    let file_id = module_file_id(canonical);
    record_module_lines(file_id, shown, &source);

    let cached = PARSE_CACHE.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|cache| cache.get(&key))
            .filter(|(text, _)| **text == *source)
            .map(|(_, m)| m.clone())
    });
    if let Some(module) = cached {
        return Ok(module);
    }

    let tokens = Lexer::new(&source, file_id).tokenize();

    let module = std::sync::Arc::new(parse(tokens).map_err(|diags| ResolveError::ParseError {
        path: shown.to_path_buf(),
        diagnostics: diags,
    })?);
    MODULE_PARSES.with(|n| n.set(n.get() + 1));
    PARSE_CACHE.with(|c| {
        if let Some(cache) = c.borrow_mut().as_mut() {
            cache.insert(key, (std::sync::Arc::from(source.as_str()), module.clone()));
        }
    });

    Ok(module)
}

/// Recursively resolve all imports for a module, returning the merged set of
/// all declarations from imported modules.
///
/// `importing_file` is the canonical path of the file being compiled.
/// `visited` tracks which files are already being compiled (cycle detection).
/// `resolved_decls` accumulates declarations from all imported modules.
use std::cell::RefCell;

thread_local! {
    /// fn-name -> module last-segment it was imported from, recorded during
    /// the current resolve pass. Used to validate module-qualified calls:
    /// `json::parse(..)` is pure sugar for the flat name `parse`, so without
    /// this check it silently bound to WHATEVER `parse` was in scope (e.g.
    /// std::csv's) -- a wrong-binding with no diagnostic.
    static IMPORT_ORIGINS: RefCell<std::collections::HashMap<String, String>> =
        RefCell::new(std::collections::HashMap::new());
}

/// What one imported module file contributed to the merged declaration list,
/// kept so `isolate_builtin_shadows` can tell which declarations belong to
/// which module once the module boundaries are flattened.
struct ModuleRecord {
    tag: String,
    from_stdlib: bool,
    /// `[start, end)` in the resolved declaration list: this module's own
    /// declarations (its nested imports were pushed before `start`).
    start: usize,
    end: usize,
    /// Every top-level name the module declares itself.
    own_names: HashSet<String>,
    /// Its `use` lines: (canonical path of the imported file, selected items;
    /// empty = a bare `use`, every name).
    imports: Vec<(PathBuf, Vec<String>)>,
}

thread_local! {
    static MODULE_RECORDS: RefCell<Vec<ModuleRecord>> = const { RefCell::new(Vec::new()) };
    /// canonical module path -> every top-level name that module declares.
    static MODULE_DEFS: RefCell<HashMap<PathBuf, HashSet<String>>> = RefCell::new(HashMap::new());
    /// The root module's `use` lines, in `ModuleRecord::imports` form.
    static ROOT_IMPORTS: RefCell<Vec<(PathBuf, Vec<String>)>> = const { RefCell::new(Vec::new()) };
}

/// Reset the per-compile import-origin table. Call before a fresh resolve.
pub fn reset_import_origins() {
    IMPORT_ORIGINS.with(|o| o.borrow_mut().clear());
    MODULE_RECORDS.with(|r| r.borrow_mut().clear());
    MODULE_DEFS.with(|d| d.borrow_mut().clear());
    ROOT_IMPORTS.with(|r| r.borrow_mut().clear());
    kryos_types::reset_stdlib_fns();
}

/// Tell the type checker which merged functions are the stdlib's own.
fn mark_stdlib_decl(decl: &Decl, from_stdlib: bool) {
    if from_stdlib {
        // The file a stdlib declaration came from: code in it (functions AND
        // impl blocks) may touch the fields of the stdlib's `@opaque` handles.
        kryos_types::mark_stdlib_file(decl.span().file_id);
    }
    if let (true, Decl::Function { name, .. }) = (from_stdlib, decl) {
        kryos_types::mark_stdlib_fn(name);
    }
}

fn record_origin(fn_name: &str, module_last: &str) {
    IMPORT_ORIGINS.with(|o| {
        o.borrow_mut()
            .insert(fn_name.to_string(), module_last.to_string());
    });
}

/// Collect the names of every STRUCT/ENUM/TRAIT/ACTOR/type-alias declared in
/// a decl list. These are legitimate `Name::method(..)` static-call
/// receivers regardless of case -- Kryos does not require CamelCase type
/// names, so a lowercase type (`struct os { .. }`, `struct set { .. }`)
/// sharing a name with a real stdlib module is a valid, ordinary program.
fn collect_local_type_names(decls: &[Decl], out: &mut HashSet<String>) {
    for decl in decls {
        match decl {
            Decl::Struct { name, .. }
            | Decl::Enum { name, .. }
            | Decl::Trait { name, .. }
            | Decl::Actor { name, .. }
            | Decl::TypeAlias { name, .. } => {
                out.insert(name.clone());
            }
            _ => {}
        }
    }
}

/// Validate every module-qualified call (`mod::fn(..)`) in the ROOT module
/// against the recorded import origins. Returns diagnostics for calls whose
/// qualifier names an imported module but whose function either was not
/// imported from it or came from a DIFFERENT module (the silent-misbinding
/// case). Method calls on values are unaffected: the check only fires when
/// the receiver identifier exactly matches an imported module's last segment.
/// `imported_decls` is the already-resolved import closure (structs/enums/
/// traits/actors from imported modules) so a qualifier naming an IMPORTED
/// type is also recognized as a static-call receiver, not just a root-module
/// one.
/// Validate the root module against its imports before the merge erases module
/// boundaries: module-qualified calls (below) and, G4 round 37, module-level
/// `let`s. A root `let TAU` and the `TAU` of a module imported whole were
/// silently merged into one global (the module computed with the program's
/// value); a module's unselected globals are renamed private to it, so what
/// remains is a real collision.
pub fn validate_qualified_calls(module: &Module, imported_decls: &[Decl]) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let imported_globals: HashMap<&str, &Decl> = imported_decls
        .iter()
        .filter_map(|d| match d {
            Decl::Const { name, .. } => Some((name.as_str(), d)),
            _ => None,
        })
        .collect();
    for d in &module.declarations {
        if let Decl::Const { name, span, .. } = d {
            if imported_globals.get(name.as_str()).is_some_and(|other| !same_literal_const(d, other)) {
                out.push(
                    Diagnostic::error(format!(
                        "module-level `{name}` is also declared by an imported module"
                    ))
                    .with_code(kryos_errors::codes::E0205)
                    .with_label(*span, "declared here")
                    .with_note(
                        "two module-level values cannot share a name: rename this one, or import the module's \
                         names selectively (`use m::{f}`) so its own globals stay private to it"
                            .to_string(),
                    ),
                );
            }
        }
    }
    out.extend(validate_qualified_calls_inner(module, imported_decls));
    out
}

/// Two immutable module-level `let`s that are the same literal constant
/// (`let REG_RAX = 0` in two modules): one inlined value, so merging them
/// changes nothing.
fn same_literal_const(a: &Decl, b: &Decl) -> bool {
    let (
        Decl::Const { ty: ta, value: va, mutable: false, .. },
        Decl::Const { ty: tb, value: vb, mutable: false, .. },
    ) = (a, b)
    else {
        return false;
    };
    let same_ty = match (ta, tb) {
        (None, None) => true,
        (Some(kryos_ast::TypeExpr::Simple { name: x, .. }), Some(kryos_ast::TypeExpr::Simple { name: y, .. })) => x == y,
        _ => false,
    };
    let lit = |e: &Expr| -> Option<String> {
        match e {
            Expr::IntLiteral { value, .. } => Some(format!("i{value}")),
            Expr::FloatLiteral { value, .. } => Some(format!("f{}", value.to_bits())),
            Expr::BoolLiteral { value, .. } => Some(format!("b{value}")),
            Expr::StringLiteral { value, .. } => Some(format!("s{value}")),
            _ => None,
        }
    };
    same_ty && lit(va).is_some() && lit(va) == lit(vb)
}

fn validate_qualified_calls_inner(module: &Module, imported_decls: &[Decl]) -> Vec<Diagnostic> {
    let mut diags = Vec::new();
    let (origins, mut modules): (std::collections::HashMap<String, String>, std::collections::HashSet<String>) =
        IMPORT_ORIGINS.with(|o| {
            let m = o.borrow();
            let mods = m.values().cloned().collect();
            (m.clone(), mods)
        });
    // Treat every real stdlib module as a module qualifier even if nothing was
    // imported from it, so `csv::parse` (csv is a real module the caller did not
    // import) is validated against `parse`'s actual origin instead of silently
    // binding to whatever `parse` is in scope. Without this, only qualifiers
    // naming an already-imported-from module were checked.
    if let Some(dir) = resolve_stdlib_dir_for_diagnostics() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|x| x.to_str()) == Some("kry") {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        modules.insert(stem.to_string());
                    }
                }
            }
        }
    }
    if modules.is_empty() {
        return diags;
    }
    // A qualifier matching a locally-declared or imported TYPE name always
    // wins over a same-named stdlib module: `struct os { .. }` then
    // `os::make(..)` is an ordinary static method call, not a broken import
    // of `std::os`. Without this, ANY program defining a lowercase type
    // whose name happens to match one of the 66 stdlib module file stems
    // (`os`, `set`, `stack`, `string`, `net`, `test`, `json`, `path`, ...)
    // had its static constructor calls rejected with a false
    // "not imported" / wrong-origin error -- confirmed live, this is not
    // a CamelCase-only convention the language enforces.
    let mut local_type_names: HashSet<String> = HashSet::new();
    collect_local_type_names(&module.declarations, &mut local_type_names);
    collect_local_type_names(imported_decls, &mut local_type_names);
    let mut calls: Vec<(String, String, kryos_errors::Span)> = Vec::new();
    for decl in &module.declarations {
        collect_qualified_calls_in_decl(decl, &mut calls);
    }
    for (recv, method, span) in calls {
        if local_type_names.contains(&recv) {
            continue; // a real type's static method call, not a module qualifier
        }
        if !modules.contains(&recv) {
            continue; // not a module qualifier (a value/static-type receiver)
        }
        match origins.get(&method) {
            Some(origin) if origin == &recv => {}
            Some(origin) => {
                diags.push(
                    Diagnostic::error(format!(
                        "`{recv}::{method}` refers to `{method}` imported from `{origin}`, not `{recv}`"
                    ))
                    .with_code(kryos_errors::codes::E0201)
                    .with_label(span, "qualified call here")
                    .with_note(format!(
                        "`{method}` in scope came from `{origin}`; import `{method}` from `{recv}` instead (and drop the conflicting import) -- Kryos has no import aliasing"
                    )),
                );
            }
            None => {
                diags.push(
                    Diagnostic::error(format!(
                        "`{recv}::{method}` is not imported: add `{method}` to the `use` list for `{recv}`"
                    ))
                    .with_code(kryos_errors::codes::E0202)
                    .with_label(span, "qualified call here"),
                );
            }
        }
    }
    diags
}

fn collect_qualified_calls_in_decl(d: &Decl, out: &mut Vec<(String, String, kryos_errors::Span)>) {
    match d {
        Decl::Function { body: Some(b), .. } => collect_qualified_calls_in_block(b, out),
        Decl::Impl { methods, .. } => {
            for m in methods {
                collect_qualified_calls_in_decl(m, out);
            }
        }
        _ => {}
    }
}

fn collect_qualified_calls_in_block(b: &Block, out: &mut Vec<(String, String, kryos_errors::Span)>) {
    for st in &b.stmts {
        collect_qualified_calls_in_stmt(st, out);
    }
}

fn collect_qualified_calls_in_stmt(s: &Stmt, out: &mut Vec<(String, String, kryos_errors::Span)>) {
    match s {
        Stmt::Let { value: Some(e), .. } => collect_qualified_calls_in_expr(e, out),
        Stmt::Assign { target, value, .. } => {
            collect_qualified_calls_in_expr(target, out);
            collect_qualified_calls_in_expr(value, out);
        }
        Stmt::Expr { expr, .. } => collect_qualified_calls_in_expr(expr, out),
        Stmt::Return { value: Some(e), .. } => collect_qualified_calls_in_expr(e, out),
        Stmt::Throw { expr, .. } => collect_qualified_calls_in_expr(expr, out),
        Stmt::Spawn { expr, .. } => collect_qualified_calls_in_expr(expr, out),
        Stmt::If { condition, then_block, elif_clauses, else_block, .. } => {
            collect_qualified_calls_in_expr(condition, out);
            collect_qualified_calls_in_block(then_block, out);
            for (c, b) in elif_clauses {
                collect_qualified_calls_in_expr(c, out);
                collect_qualified_calls_in_block(b, out);
            }
            if let Some(b) = else_block {
                collect_qualified_calls_in_block(b, out);
            }
        }
        Stmt::While { condition, body, .. } => {
            collect_qualified_calls_in_expr(condition, out);
            collect_qualified_calls_in_block(body, out);
        }
        Stmt::For { iterable, body, .. } => {
            collect_qualified_calls_in_expr(iterable, out);
            collect_qualified_calls_in_block(body, out);
        }
        Stmt::TryCatch { try_block, catch_block, .. } => {
            collect_qualified_calls_in_block(try_block, out);
            collect_qualified_calls_in_block(catch_block, out);
        }
        _ => {}
    }
}

fn collect_qualified_calls_in_expr(e: &Expr, out: &mut Vec<(String, String, kryos_errors::Span)>) {
    match e {
        Expr::MethodCall { object, args, .. } => {
            // Dot-form receivers are NOT validated as module qualifiers: a
            // local variable named like a module (`let re = compile(..);
            // re.drop()`) is common and indistinguishable here. Only the
            // unambiguous `::` spelling (StaticMethodCall) is validated.
            collect_qualified_calls_in_expr(object, out);
            for a in args {
                collect_qualified_calls_in_expr(a, out);
            }
        }
        // `mod::fn(..)` parses as StaticMethodCall (the `::` spelling).
        Expr::StaticMethodCall { type_name, method, args, span, .. } => {
            out.push((type_name.clone(), method.clone(), *span));
            for a in args {
                collect_qualified_calls_in_expr(a, out);
            }
        }
        Expr::FnCall { callee, args, .. } => {
            collect_qualified_calls_in_expr(callee, out);
            for a in args {
                collect_qualified_calls_in_expr(a, out);
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            collect_qualified_calls_in_expr(left, out);
            collect_qualified_calls_in_expr(right, out);
        }
        Expr::UnaryOp { operand, .. } => collect_qualified_calls_in_expr(operand, out),
        Expr::FieldAccess { object, .. } => collect_qualified_calls_in_expr(object, out),
        Expr::IndexAccess { object, index, .. } => {
            collect_qualified_calls_in_expr(object, out);
            collect_qualified_calls_in_expr(index, out);
        }
        Expr::IfExpr { condition, then_branch, else_branch, .. } => {
            collect_qualified_calls_in_expr(condition, out);
            collect_qualified_calls_in_block(then_branch, out);
            if let Some(b) = else_branch {
                collect_qualified_calls_in_block(b, out);
            }
        }
        _ => {}
    }
}

/// Union of selected names per (canonical) module path across the ENTIRE
/// import graph. `None` = at least one importer uses a bare `use m` (import
/// everything) -> every function stays under its bare name.
///
/// Needed because module resolution is first-import-wins (the `visited` set
/// dedups), but OTHER importers' bodies legitimately reference names THEY
/// selected: `test.kry` importing `transcript::{total_calls}` plus
/// `replay::{replay}` (where replay.kry imports `transcript::{turn_is_call}`)
/// must keep BOTH `total_calls` and `turn_is_call` under bare names, whichever
/// import happens to process `transcript` first.
type SelectionUnions = HashMap<PathBuf, Option<HashSet<String>>>;

fn collect_selection_unions(
    module: &Module,
    importing_file: &Path,
    visited: &mut HashSet<PathBuf>,
    unions: &mut SelectionUnions,
) {
    for (import_path, _span) in extract_imports(module) {
        let Ok(module_path) = resolve_module_path(&import_path.segments, importing_file) else {
            continue; // resolution errors surface in the main pass
        };
        let canonical = fs::canonicalize(&module_path).unwrap_or_else(|_| module_path.clone());
        let entry = unions
            .entry(canonical.clone())
            .or_insert_with(|| Some(HashSet::new()));
        if import_path.items.is_empty() {
            *entry = None;
        } else if let Some(set) = entry.as_mut() {
            for item in &import_path.items {
                set.insert(item.clone());
            }
        }
        if visited.insert(canonical.clone()) {
            if let Ok(imported_module) = parse_module_file(&canonical, &module_path) {
                collect_selection_unions(&imported_module, &module_path, visited, unions);
            }
        }
    }
}

/// Every module in `module`'s import graph that is NOT the stdlib, parsed.
///
/// The stdlib is the trusted computing base for the raw-memory gate (it is
/// built on those primitives); a user module and a package dependency are
/// not, so the gate has to see them. Resolution and parse errors are skipped
/// here and surface in the real import pass.
pub fn user_modules_in_import_graph(
    module: &Module,
    importing_file: &Path,
) -> Vec<(PathBuf, std::sync::Arc<Module>)> {
    let stdlib = find_trusted_stdlib_dir(importing_file);
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    collect_user_modules(
        module,
        importing_file,
        stdlib.as_deref(),
        &mut visited,
        &mut out,
    );
    out
}

fn collect_user_modules(
    module: &Module,
    importing_file: &Path,
    stdlib: Option<&Path>,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<(PathBuf, std::sync::Arc<Module>)>,
) {
    for (import_path, _span) in extract_imports(module) {
        let Ok(module_path) = resolve_module_path(&import_path.segments, importing_file) else {
            continue;
        };
        let canonical = fs::canonicalize(&module_path).unwrap_or_else(|_| module_path.clone());
        if !visited.insert(canonical.clone()) {
            continue;
        }
        // Judged on the path that is read below, not a second resolution.
        if stdlib.is_some_and(|s| is_within_trusted(&canonical, s)) {
            continue; // trusted, and it never imports user code
        }
        let Ok(imported) = parse_module_file(&canonical, &module_path) else {
            continue;
        };
        collect_user_modules(&imported, &module_path, stdlib, visited, out);
        out.push((module_path, imported));
    }
}

pub fn resolve_imports(
    module: &Module,
    importing_file: &Path,
    visited: &mut HashSet<PathBuf>,
    resolved_decls: &mut Vec<Decl>,
    verbose: bool,
) -> Result<(), Vec<Diagnostic>> {
    IMPORTS_RESOLVED.with(|r| r.set(true));
    // A stdlib module compiled or checked directly is the stdlib's own code.
    let root_from_stdlib = find_trusted_stdlib_dir(importing_file)
        .is_some_and(|d| is_within_trusted(importing_file, &d));
    for decl in &module.declarations {
        mark_stdlib_decl(decl, root_from_stdlib);
    }
    IMPORT_EDGES.with(|e| e.borrow_mut().clear());
    let root_imports: Vec<(PathBuf, Vec<String>)> = extract_imports(module)
        .into_iter()
        .filter_map(|(ip, _)| {
            let p = resolve_module_path(&ip.segments, importing_file).ok()?;
            let c = fs::canonicalize(&p).unwrap_or(p);
            Some((c, ip.items.clone()))
        })
        .collect();
    ROOT_IMPORTS.with(|r| *r.borrow_mut() = root_imports);
    // Pre-scan the whole import graph for per-module selection unions before
    // any module is resolved (see SelectionUnions).
    let mut unions: SelectionUnions = HashMap::new();
    let mut scan_visited: HashSet<PathBuf> = HashSet::new();
    collect_selection_unions(module, importing_file, &mut scan_visited, &mut unions);
    resolve_imports_inner(
        module,
        importing_file,
        visited,
        resolved_decls,
        verbose,
        &unions,
        Some(module),
    )
}

fn resolve_imports_inner(
    module: &Module,
    importing_file: &Path,
    visited: &mut HashSet<PathBuf>,
    resolved_decls: &mut Vec<Decl>,
    verbose: bool,
    unions: &SelectionUnions,
    root: Option<&Module>,
) -> Result<(), Vec<Diagnostic>> {
    let imports = extract_imports(module);

    for (import_path, span) in imports {
        let module_name = import_path.segments.join("::");

        // Resolve the module path segments to a file path.
        let (module_path, via_package) = match resolve_module_path_via(&import_path.segments, importing_file) {
            Ok(p) => p,
            Err(e) => {
                return Err(vec![
                    Diagnostic::error(e.to_string()).with_label(span, "imported here")
                ]);
            }
        };

        // Canonicalize to detect cycles reliably.
        let canonical = match fs::canonicalize(&module_path) {
            Ok(c) => c,
            Err(_) => module_path.clone(),
        };

        // Every edge, including one to a module already read through another
        // importer: dependency ceilings need all of a file's importers.
        IMPORT_EDGES.with(|e| {
            e.borrow_mut().push(ImportEdge {
                importer: fs::canonicalize(importing_file).unwrap_or_else(|_| importing_file.to_path_buf()),
                imported: canonical.clone(),
                via_package,
            })
        });

        // Cycle detection.
        if visited.contains(&canonical) {
            // Already processed this module - skip (not an error, just already imported).
            continue;
        }
        visited.insert(canonical.clone());

        if verbose {
            eprintln!(
                "[kryos] import: resolved `{module_name}` -> '{}'",
                module_path.display()
            );
        }

        let from_stdlib = find_trusted_stdlib_dir(importing_file)
            .is_some_and(|d| is_within_trusted(&canonical, &d));

        // Parse the imported module.
        let imported_module = match parse_module_file(&canonical, &module_path) {
            Ok(m) => m,
            Err(ResolveError::ParseError { diagnostics, .. }) => {
                let mut diags = diagnostics;
                diags.insert(
                    0,
                    Diagnostic::error(format!(
                        "errors in imported module `{module_name}` ({})",
                        module_path.display()
                    ))
                    .with_code(kryos_errors::codes::E0200)
                    .with_label(span, "imported here"),
                );
                return Err(diags);
            }
            Err(e) => {
                return Err(vec![Diagnostic::error(e.to_string())
                    .with_code(kryos_errors::codes::E0200)
                    .with_label(span, "imported here")]);
            }
        };

        // Recursively resolve imports within the imported module.
        resolve_imports_inner(
            &imported_module,
            &module_path,
            visited,
            resolved_decls,
            verbose,
            unions,
            None,
        )?;

        let record_own_names: HashSet<String> = imported_module
            .declarations
            .iter()
            .filter_map(decl_name_of)
            .collect();
        let record_imports: Vec<(PathBuf, Vec<String>)> = extract_imports(&imported_module)
            .into_iter()
            .filter_map(|(ip, _)| {
                let p = resolve_module_path(&ip.segments, &module_path).ok()?;
                let c = fs::canonicalize(&p).unwrap_or(p);
                Some((c, ip.items.clone()))
            })
            .collect();
        MODULE_DEFS.with(|d| {
            d.borrow_mut()
                .insert(canonical.clone(), record_own_names.clone());
        });
        let record_start = resolved_decls.len();

        // Collect non-import declarations from the imported module.
        // When selective import is used (`use foo::{a, b}`), include:
        //   1. All non-Function decls (types, traits, impls, constants,
        //      externs) - these are cheap and often referenced silently
        //      by selected functions' parameter / return types.
        //   2. Functions whose names are in the transitive closure of
        //      `import_path.items` over identifier / FnCall references.
        //      So `use math::{clamp}` pulls in `clamp` + (transitively)
        //      `min` and `max` because clamp() calls them.
        // Empty `items` (`use foo`) means "import everything".
        let selected: HashSet<String> = import_path
            .items
            .iter()
            .cloned()
            .collect();

        // Validate every selected name against the module's exportable
        // declarations. Without this, `use std::datetime::{from_unix}`
        // for a name the module does not define succeeded silently and the
        // failure surfaced later as a misleading "undefined variable
        // `from_unix`" at the CALL site instead of at the import.
        if !selected.is_empty() {
            let mut exported: HashSet<String> = imported_module
                .declarations
                .iter()
                .filter_map(decl_name_of)
                .collect();
            // Enum VARIANTS are importable by name (`use std::result::{Ok,
            // Err}` is the documented pattern). Extern items are NOT: they are
            // the raw primitives behind `pub fn` wrappers, so importing one
            // directly bypasses the wrapper's invariants (a visibility gap).
            // Track them separately so we can give a clear "private/internal"
            // error rather than silently allowing the import.
            let mut extern_item_names: HashSet<String> = HashSet::new();
            for decl in &imported_module.declarations {
                match decl {
                    Decl::Enum { variants, .. } => {
                        for v in variants {
                            exported.insert(v.name.clone());
                        }
                    }
                    Decl::Extern { items, .. } => {
                        for item in items {
                            if let Some(n) = decl_name_of(item) {
                                extern_item_names.insert(n);
                            }
                        }
                    }
                    _ => {}
                }
            }
            let mut missing: Vec<Diagnostic> = Vec::new();
            for name in &selected {
                // Underscore-prefixed names are the stdlib's private-helper
                // convention; extern items are backing primitives. Neither is
                // public API -- reject a direct import even though the symbol
                // exists in the module, so internal helpers stay encapsulated.
                if name.starts_with('_') || extern_item_names.contains(name) {
                    missing.push(
                        Diagnostic::error(format!(
                            "`{name}` is a private/internal member of module `{module_name}` and cannot be imported"
                        ))
                        .with_code(kryos_errors::codes::E0203)
                        .with_label(span, "imported here")
                        .with_note(
                            "only public (non-underscore) functions, types, constants, and enum variants are importable",
                        ),
                    );
                    continue;
                }
                if !exported.contains(name) {
                    // Suggest a close match to catch typos.
                    let suggestion = exported
                        .iter()
                        .filter(|e| {
                            let a = e.to_lowercase();
                            let b = name.to_lowercase();
                            a.contains(&b) || b.contains(&a)
                        })
                        .min_by_key(|e| e.len());
                    let mut d = Diagnostic::error(format!(
                        "module `{module_name}` has no export `{name}`"
                    ))
                    .with_code(kryos_errors::codes::E0204)
                    .with_label(span, "imported here");
                    if let Some(sug) = suggestion {
                        d = d.with_note(format!("did you mean `{sug}`?"));
                    }
                    missing.push(d);
                }
            }
            if !missing.is_empty() {
                return Err(missing);
            }
        }

        // Resolution is first-import-wins (the `visited` set), so the shape
        // this module resolves with must satisfy EVERY importer in the
        // program, not just this one: use the program-wide selection union.
        // None = some importer does a bare `use m` -> include everything bare.
        let effective_selected: Option<HashSet<String>> =
            match unions.get(&canonical) {
                Some(None) => None,
                Some(Some(u)) => Some(u.clone()),
                // Not in the pre-scan (path resolution raced/failed there):
                // fall back to this import's own selection.
                None => {
                    if selected.is_empty() {
                        None
                    } else {
                        Some(selected.clone())
                    }
                }
            };

        if effective_selected.is_none() {
            for decl in imported_module.declarations.iter().cloned() {
                // An imported module's `main` is an ENTRY POINT, not an
                // export: pulling it in alongside the importer's own main
                // produced "Duplicate definition of _kryos_main" (a runnable
                // library like examples/mylib.kry ships a main() so it can be
                // run directly, and `use mylib` re-imported it).
                if let Decl::Function { ref name, .. } = decl {
                    if name == "main" {
                        continue;
                    }
                    if let Some(last) = import_path.segments.last() {
                        record_origin(name, last);
                    }
                }
                if !matches!(decl, Decl::Import { .. }) {
                    mark_stdlib_decl(&decl, from_stdlib);
                    resolved_decls.push(decl);
                }
            }
        } else {
            // Build name → Decl-index for fast lookup during the closure.
            let fn_by_name: HashMap<String, usize> = imported_module
                .declarations
                .iter()
                .enumerate()
                .filter_map(|(i, d)| match d {
                    Decl::Function { name, .. } => Some((name.clone(), i)),
                    _ => None,
                })
                .collect();

            // Transitive closure of identifier references over selected
            // function bodies. Seeded with the program-wide selection UNION
            // (every name any importer selected). New names that resolve to
            // functions in this module get added; missing names (builtins,
            // types, helpers from other modules) are ignored - the
            // type-checker will resolve / diagnose them later.
            let union_selected = effective_selected.unwrap_or_default();
            let selected_names: HashSet<String> = union_selected.clone();
            let mut needed: HashSet<String> = union_selected.clone();
            let mut worklist: Vec<String> = union_selected.into_iter().collect();
            // Impl blocks (and actors/consts) are ALWAYS included below, so
            // every module-local function their bodies reference must come
            // along too. Without this, `use m::{SomeStruct}` imported the
            // struct's methods but not the helper fns they call -- consumers
            // got "undefined variable `cost_add`" from inside Budget.charge
            // unless they imported the helper themselves.
            for decl in imported_module.declarations.iter() {
                if !matches!(decl, Decl::Function { .. } | Decl::Import { .. }) {
                    let mut refs: HashSet<String> = HashSet::new();
                    collect_idents_in_decl(decl, &mut refs);
                    for r in refs {
                        if !needed.contains(&r) {
                            needed.insert(r.clone());
                            worklist.push(r);
                        }
                    }
                }
            }
            while let Some(name) = worklist.pop() {
                if let Some(&idx) = fn_by_name.get(&name) {
                    let mut refs: HashSet<String> = HashSet::new();
                    collect_idents_in_decl(&imported_module.declarations[idx], &mut refs);
                    for r in refs {
                        if !needed.contains(&r) {
                            needed.insert(r.clone());
                            worklist.push(r);
                        }
                    }
                }
            }

            // Mangle every included-but-NOT-selected function to a
            // module-private name and rewrite references inside this
            // module's declarations. Without this, a transitively-pulled
            // helper kept its bare name and falsely collided with a
            // same-named function from another imported module (`use
            // std::string::{split_lines}` + `use std::re` failed on
            // std::string's internal `split` vs std::re's exported one).
            let module_tag = import_path
                .segments
                .last()
                .cloned()
                .unwrap_or_default();
            let mut rename_map: HashMap<String, String> = fn_by_name
                .keys()
                .filter(|n| {
                    needed.contains(*n) && !selected_names.contains(*n) && *n != "main"
                })
                .map(|n| (n.clone(), format!("__kry_pm_{module_tag}_{n}")))
                .collect();
            // G4 round 37: a module-level `let` the importer did not select is
            // module-private too. Kept bare, it merged with the importer's own
            // global of that name (a program's `let TAU = 1.0` replaced
            // `std::math`'s, so `sin` computed with the wrong constant).
            for d in imported_module.declarations.iter() {
                if let Decl::Const { name, .. } = d {
                    if !selected_names.contains(name) {
                        rename_map.insert(name.clone(), format!("__kry_pm_{module_tag}_{name}"));
                    }
                }
            }

            for mut decl in imported_module.declarations.iter().cloned() {
                let fn_name: Option<String> = match &decl {
                    Decl::Import { .. } => continue,
                    Decl::Function { name, .. } => Some(name.clone()),
                    // Always include types, constants, externs, impls,
                    // traits, actors, type aliases. Selecting `{a, b}`
                    // shouldn't hide the struct definitions they need.
                    _ => None,
                };
                if let Some(name) = fn_name {
                    if name == "main" || !needed.contains(&name) {
                        continue;
                    }
                    if !rename_map.is_empty() {
                        rename_idents_in_decl(&mut decl, &rename_map);
                    }
                    // Origin tracking only for the names the user can SEE;
                    // mangled helpers are module-internal.
                    if selected_names.contains(&name) {
                        if let Some(last) = import_path.segments.last() {
                            record_origin(&name, last);
                        }
                    }
                    mark_stdlib_decl(&decl, from_stdlib);
                    resolved_decls.push(decl);
                } else {
                    if !rename_map.is_empty() {
                        rename_idents_in_decl(&mut decl, &rename_map);
                    }
                    // A struct / impl import marks its stdlib file too: with
                    // only `use std::string::{StringBuilder}` no function of
                    // the module was pushed, the file stayed unmarked, and its
                    // `@opaque` structs were forgeable (1.4.1 verifier round 5).
                    mark_stdlib_decl(&decl, from_stdlib);
                    resolved_decls.push(decl);
                }
            }
        }
        MODULE_RECORDS.with(|r| {
            r.borrow_mut().push(ModuleRecord {
                tag: import_path.segments.last().cloned().unwrap_or_default(),
                from_stdlib,
                start: record_start,
                end: resolved_decls.len(),
                own_names: record_own_names,
                imports: record_imports,
            })
        });
    }

    // Selective imports always drag in a module's types; two modules that
    // each declare an UNREFERENCED `struct Item` must not collide. Only the
    // root level sees every consumer, so only it prunes; nested levels leave
    // type duplicates for the root's final check.
    if let Some(root_module) = root {
        prune_dead_duplicate_types(root_module, resolved_decls);
    }

    // Check for duplicate declarations across imported modules.
    // When two imports define the same name, emit a clear error rather
    // than letting codegen crash with an opaque "duplicate definition".
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut dup_errors: Vec<Diagnostic> = Vec::new();
    for (idx, decl) in resolved_decls.iter().enumerate() {
        if let Some(name) = decl_name_of(decl) {
            if let Some(&prev_idx) = seen.get(&name) {
                if root.is_none() && is_type_decl(decl) && is_type_decl(&resolved_decls[prev_idx]) {
                    continue;
                }
                // Skip duplicate Decl::Const - constants from the same module
                // can appear multiple times when re-exported through different
                // selective imports. Only flag non-const duplicates, or const
                // duplicates that are truly conflicting (different values).
                // G4 round 37: only the SAME declaration pulled in twice; two
                // different module-level `let`s of one name were silently merged
                // (one module's value replaced the other's).
                if matches!(decl, Decl::Const { .. })
                    && (*decl == resolved_decls[prev_idx] || same_literal_const(decl, &resolved_decls[prev_idx]))
                {
                    continue;
                }
                let kind = decl_kind_name(decl);
                dup_errors.push(
                    Diagnostic::error(format!(
                        "duplicate {kind} `{name}` imported from multiple modules"
                    ))
                    .with_code(kryos_errors::codes::E0205)
                    .with_note(format!(
                        "a {kind} named `{name}` was already imported; \
                         Kryos has no import aliasing -- import disjoint names selectively so only one is in scope"
                    )),
                );
            } else {
                seen.insert(name, idx);
            }
        }
    }
    if !dup_errors.is_empty() {
        return Err(dup_errors);
    }

    Ok(())
}

fn is_type_decl(decl: &Decl) -> bool {
    matches!(
        decl,
        Decl::Struct { .. }
            | Decl::Enum { .. }
            | Decl::Trait { .. }
            | Decl::Actor { .. }
            | Decl::TypeAlias { .. }
    )
}

/// Drop type declarations that would be reported as duplicates (E0205) when
/// NOTHING in the program mentions the name. Selective import (`use m::{f}`)
/// includes every type of `m` so selected functions' signatures resolve; two
/// modules that each declare an `Item` nobody uses then collided although
/// neither `Item` was imported or referenced. A name is dead only when no
/// declaration outside its own group (the same-named types plus impls
/// targeting the name) mentions it, in the root module or any import; a
/// mention anywhere keeps the duplicate error, since which `Item` is meant
/// cannot be told. Only programs that would otherwise be rejected change.
fn prune_dead_duplicate_types(root: &Module, resolved: &mut Vec<Decl>) {
    let mut count: HashMap<String, usize> = HashMap::new();
    for d in resolved.iter() {
        if is_type_decl(d) {
            if let Some(n) = decl_name_of(d) {
                *count.entry(n).or_insert(0) += 1;
            }
        }
    }
    let dup_names: Vec<String> = count
        .into_iter()
        .filter(|(_, c)| *c > 1)
        .map(|(n, _)| n)
        .collect();
    if dup_names.is_empty() {
        return;
    }
    let in_group = |d: &Decl, name: &str| -> bool {
        (is_type_decl(d) && decl_name_of(d).as_deref() == Some(name))
            || matches!(d, Decl::Impl { target, .. } if target == name)
    };
    let root_dbg: Vec<String> = root.declarations.iter().map(|d| format!("{d:?}")).collect();
    let mut dbg: Vec<Option<String>> = vec![None; resolved.len()];
    let mut remove: HashSet<usize> = HashSet::new();
    for name in &dup_names {
        let quoted = format!("\"{name}\"");
        let qualified = format!("::{name}\"");
        let mentions = |s: &str| s.contains(&quoted) || s.contains(&qualified);
        let mut used = root_dbg.iter().any(|s| mentions(s));
        if !used {
            for (i, d) in resolved.iter().enumerate() {
                if in_group(d, name) {
                    continue;
                }
                let s = dbg[i].get_or_insert_with(|| format!("{d:?}"));
                if mentions(s) {
                    used = true;
                    break;
                }
            }
        }
        if !used {
            for (i, d) in resolved.iter().enumerate() {
                if in_group(d, name) {
                    remove.insert(i);
                }
            }
        }
    }
    if remove.is_empty() {
        return;
    }
    let shift = |pos: usize| pos - remove.iter().filter(|&&r| r < pos).count();
    MODULE_RECORDS.with(|r| {
        for rec in r.borrow_mut().iter_mut() {
            rec.start = shift(rec.start);
            rec.end = shift(rec.end);
        }
    });
    let mut i = 0;
    resolved.retain(|_| {
        let keep = !remove.contains(&i);
        i += 1;
        keep
    });
}

/// Return a human-readable kind name for a declaration (for error messages).
fn decl_kind_name(decl: &Decl) -> &'static str {
    match decl {
        Decl::Function { .. } => "function",
        Decl::Struct { .. } => "struct",
        Decl::Enum { .. } => "enum",
        Decl::Trait { .. } => "trait",
        Decl::TypeAlias { .. } => "type alias",
        Decl::Actor { .. } => "actor",
        Decl::Const { .. } => "constant",
        Decl::Import { .. } => "import",
        Decl::Extern { .. } => "extern block",
        Decl::Impl { .. } => "impl block",
    }
}

/// Extract the name of a declaration, if it has one.
fn decl_name_of(decl: &Decl) -> Option<String> {
    match decl {
        Decl::Function { name, .. } => Some(name.clone()),
        Decl::Struct { name, .. } => Some(name.clone()),
        Decl::Enum { name, .. } => Some(name.clone()),
        Decl::Trait { name, .. } => Some(name.clone()),
        Decl::TypeAlias { name, .. } => Some(name.clone()),
        Decl::Actor { name, .. } => Some(name.clone()),
        Decl::Const { name, .. } => Some(name.clone()),
        _ => None,
    }
}

// ─── Builtin-shadow isolation ──────────────────────────────────────────────

/// Imported modules share ONE flat namespace once merged, so a function named
/// like a builtin (`use std::trie::{contains}`, or a user `fn contains`)
/// silently captured every OTHER module's call to that builtin: `use
/// std::os::{name}` then type-failed on std::os's own `contains(ostype,
/// "linux")`, reported at an offset of the wrong file. A module that calls a
/// name it neither declares nor imports means the builtin; so the shadowing
/// function is renamed (with every reference that does mean it) and those
/// modules keep reaching the builtin. Run after `resolve_imports` and
/// `validate_qualified_calls`, before the declarations are merged.
///
/// G4 round 7: a function named like a builtin is ALWAYS renamed, together
/// with every reference in the modules that see it (declare or import it),
/// even when no module means the builtin. The checker already binds such a
/// call to the program's function, but MIR lowering and both backends
/// special-case builtin names (`for x in range(..)` as a counter loop, the map
/// `keys`, Cranelift's `int`/`min`/`println`, ...) and ran the builtin with
/// the program function's types: an integer became a handle. Under its new
/// name no stage can mistake it for the builtin.
pub fn isolate_builtin_shadows(root: &mut Module, imported: &mut [Decl]) {
    kryos_types::reset_shadowed_builtins();
    let recs: Vec<ModuleRecord> = MODULE_RECORDS.with(|r| std::mem::take(&mut *r.borrow_mut()));
    let root_imports: Vec<(PathBuf, Vec<String>)> =
        ROOT_IMPORTS.with(|r| std::mem::take(&mut *r.borrow_mut()));
    let visible_names = |own: &HashSet<String>, imports: &[(PathBuf, Vec<String>)]| -> HashSet<String> {
        let mut visible = own.clone();
        MODULE_DEFS.with(|defs| {
            let defs = defs.borrow();
            for (path, items) in imports {
                if items.is_empty() {
                    if let Some(names) = defs.get(path) {
                        visible.extend(names.iter().cloned());
                    }
                } else {
                    visible.extend(items.iter().cloned());
                }
            }
        });
        visible
    };
    let root_own: HashSet<String> = root.declarations.iter().filter_map(decl_name_of).collect();
    let root_visible = visible_names(&root_own, &root_imports);
    let rec_visible: Vec<HashSet<String>> =
        recs.iter().map(|r| visible_names(&r.own_names, &r.imports)).collect();
    let mut builtins: HashSet<String> = kryos_types::builtin_function_names().into_iter().collect();
    builtins.extend(BACKEND_SPECIAL_NAMES.iter().map(|s| s.to_string()));
    // name -> (definitions, index in `imported` when imported).
    let mut fn_defs: HashMap<String, (usize, Option<usize>)> = HashMap::new();
    for (i, d) in imported.iter().enumerate() {
        if let Decl::Function { name, .. } = d {
            let e = fn_defs.entry(name.clone()).or_insert((0, Some(i)));
            e.0 += 1;
        }
    }
    for d in &root.declarations {
        if let Decl::Function { name, .. } = d {
            let e = fn_defs.entry(name.clone()).or_insert((0, None));
            e.0 += 1;
        }
    }
    // name -> indexes of the modules that mean the BUILTIN of that name.
    let mut builtin_users: HashMap<String, Vec<usize>> = HashMap::new();
    for (ri, rec) in recs.iter().enumerate() {
        let visible = &rec_visible[ri];
        let range = &imported[rec.start.min(imported.len())..rec.end.min(imported.len())];
        let mut idents: HashSet<String> = HashSet::new();
        for d in range {
            collect_idents_in_decl(d, &mut idents);
        }
        for (name, (count, _)) in &fn_defs {
            if *count != 1 || visible.contains(name) || !idents.contains(name) {
                continue;
            }
            // An unshadowed reference (a local of that name is not one)?
            let probe: HashMap<String, String> =
                HashMap::from([(name.clone(), "__kry_probe".to_string())]);
            let hit = range.iter().any(|d| {
                let mut c = d.clone();
                rename_idents_in_decl(&mut c, &probe);
                c != *d
            });
            if hit {
                builtin_users.entry(name.clone()).or_default().push(ri);
            }
        }
    }
    let mut names: Vec<String> = builtin_users.keys().cloned().collect();
    for (name, (count, _)) in &fn_defs {
        if *count == 1 && builtins.contains(name) && !builtin_users.contains_key(name) {
            names.push(name.clone());
        }
    }
    names.sort();
    names.dedup();
    let no_users: Vec<usize> = Vec::new();
    for name in names {
        let users = builtin_users.get(&name).unwrap_or(&no_users);
        let is_builtin = builtins.contains(&name);
        let new = format!("{}{name}", kryos_errors::SHADOW_PREFIX);
        let mut map: HashMap<String, String> = HashMap::from([(name.clone(), new.clone())]);
        if let Some((_, Some(di))) = fn_defs.get(&name) {
            if let Some(owner) = recs.iter().find(|r| (r.start..r.end).contains(di)) {
                map.insert(format!("{}::{}", owner.tag, name), new.clone());
                if owner.from_stdlib {
                    kryos_types::mark_stdlib_fn(&new);
                }
            }
        }
        if kryos_types::is_stdlib_fn(&name) {
            kryos_types::mark_stdlib_fn(&new);
        }
        for (i, d) in imported.iter_mut().enumerate() {
            let owner = recs.iter().position(|r| (r.start..r.end).contains(&i));
            let skip = match owner {
                // A builtin's name means the program's function only where
                // that function is visible; elsewhere it is the builtin.
                Some(ri) if is_builtin => !rec_visible[ri].contains(&name),
                Some(ri) => users.contains(&ri),
                None => is_builtin,
            };
            if !skip {
                rename_idents_in_decl(d, &map);
            }
        }
        if !is_builtin || root_visible.contains(&name) {
            if is_builtin {
                kryos_types::mark_shadowed_builtin(&name);
            }
            for d in root.declarations.iter_mut() {
                rename_idents_in_decl(d, &map);
            }
        }
    }
}

/// Names MIR lowering or a backend special-cases beyond the type checker's
/// builtin table (the checker table is the main source; these are kept here
/// so a program function of such a name is renamed too).
const BACKEND_SPECIAL_NAMES: &[&str] = &[
    "range", "int", "float", "type_of", "typeof", "min", "max", "sleep", "sleep_ms", "println", "print",
    "eprintln", "coop_spawn", "coop_yield", "coop_run", "coop_reset", "coop_record", "coop_order",
    "len", "to_string", "keys", "map_keys", "map_has", "map_delete", "contains", "replace", "char_from",
];

// ─── Identifier collection (selective-import transitive closure) ───────────

/// Collect every identifier name appearing inside a decl's body. Used by
/// selective-import resolution: a function selected via `use foo::{bar}`
/// transitively pulls in any other in-module function whose name appears
/// in its body. Conservative - we collect ALL identifier names, including
/// local variables. Non-function names get filtered out at the call site.
fn collect_idents_in_decl(d: &Decl, out: &mut HashSet<String>) {
    match d {
        Decl::Function { body: Some(b), .. } => collect_idents_in_block(b, out),
        Decl::Impl { methods, .. } | Decl::Trait { methods, .. } => {
            for m in methods {
                collect_idents_in_decl(m, out);
            }
        }
        Decl::Const { value, .. } => collect_idents_in_expr(value, out),
        _ => {}
    }
}

fn collect_idents_in_block(b: &Block, out: &mut HashSet<String>) {
    for stmt in &b.stmts {
        collect_idents_in_stmt(stmt, out);
    }
}

fn collect_idents_in_stmt(s: &Stmt, out: &mut HashSet<String>) {
    match s {
        Stmt::Let { value, .. } => {
            if let Some(v) = value {
                collect_idents_in_expr(v, out);
            }
        }
        Stmt::Assign { target, value, .. } => {
            collect_idents_in_expr(target, out);
            collect_idents_in_expr(value, out);
        }
        Stmt::Return { value: Some(v), .. } => collect_idents_in_expr(v, out),
        Stmt::Return { value: None, .. } => {}
        Stmt::If {
            condition,
            then_block,
            elif_clauses,
            else_block,
            ..
        } => {
            collect_idents_in_expr(condition, out);
            collect_idents_in_block(then_block, out);
            for (c, b) in elif_clauses {
                collect_idents_in_expr(c, out);
                collect_idents_in_block(b, out);
            }
            if let Some(b) = else_block {
                collect_idents_in_block(b, out);
            }
        }
        Stmt::For {
            iterable, body, ..
        } => {
            collect_idents_in_expr(iterable, out);
            collect_idents_in_block(body, out);
        }
        Stmt::While {
            condition, body, ..
        } => {
            collect_idents_in_expr(condition, out);
            collect_idents_in_block(body, out);
        }
        Stmt::Expr { expr, .. }
        | Stmt::Spawn { expr, .. }
        | Stmt::Throw { expr, .. } => collect_idents_in_expr(expr, out),
        Stmt::Select {
            branches, timeout, ..
        } => {
            for br in branches {
                collect_idents_in_expr(&br.channel, out);
                collect_idents_in_block(&br.body, out);
            }
            if let Some(t) = timeout {
                collect_idents_in_expr(&t.duration_ms, out);
                collect_idents_in_block(&t.body, out);
            }
        }
        Stmt::TryCatch {
            try_block,
            catch_block,
            ..
        } => {
            collect_idents_in_block(try_block, out);
            collect_idents_in_block(catch_block, out);
        }
        Stmt::DenyBlock { body, .. } => collect_idents_in_block(body, out),
        Stmt::Break { .. } | Stmt::Continue { .. } => {}
    }
}

fn collect_idents_in_expr(e: &Expr, out: &mut HashSet<String>) {
    match e {
        Expr::Identifier { name, .. } => {
            out.insert(name.clone());
        }
        Expr::FieldAccess { object, .. } => collect_idents_in_expr(object, out),
        Expr::IndexAccess { object, index, .. } => {
            collect_idents_in_expr(object, out);
            collect_idents_in_expr(index, out);
        }
        Expr::BinaryOp { left, right, .. } => {
            collect_idents_in_expr(left, out);
            collect_idents_in_expr(right, out);
        }
        Expr::UnaryOp { operand, .. } => collect_idents_in_expr(operand, out),
        Expr::FnCall { callee, args, .. } => {
            collect_idents_in_expr(callee, out);
            for a in args {
                collect_idents_in_expr(a, out);
            }
        }
        Expr::MethodCall { object, args, .. } => {
            collect_idents_in_expr(object, out);
            for a in args {
                collect_idents_in_expr(a, out);
            }
        }
        Expr::StaticMethodCall { type_name, args, .. } => {
            out.insert(type_name.clone());
            for a in args {
                collect_idents_in_expr(a, out);
            }
        }
        Expr::ArrayLiteral { elements, .. }
        | Expr::TupleLiteral { elements, .. } => {
            for el in elements {
                collect_idents_in_expr(el, out);
            }
        }
        Expr::MapLiteral { entries, .. } => {
            for (k, v) in entries {
                collect_idents_in_expr(k, out);
                collect_idents_in_expr(v, out);
            }
        }
        Expr::StructLiteral { name, fields, .. } => {
            out.insert(name.clone());
            for (_, v) in fields {
                collect_idents_in_expr(v, out);
            }
        }
        Expr::Lambda { body, .. } => collect_idents_in_expr(body, out),
        // Control-flow / wrapper expressions: recurse into sub-expressions so a
        // selectively-imported fn that references a module-local helper ONLY
        // inside (e.g.) a match arm, if-expression, pipe, cast, or interpolation
        // still drags that helper into the import closure. Previously the
        // catch-all `_ => {}` skipped these -> silent E0102 on valid selective
        // imports (match/Result/Option helpers are pervasive in the stdlib).
        Expr::IfExpr { condition, then_branch, else_branch, .. } => {
            collect_idents_in_expr(condition, out);
            collect_idents_in_block(then_branch, out);
            if let Some(eb) = else_branch {
                collect_idents_in_block(eb, out);
            }
        }
        Expr::MatchExpr { subject, arms, .. } => {
            collect_idents_in_expr(subject, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_idents_in_expr(g, out);
                }
                collect_idents_in_expr(&arm.body, out);
            }
        }
        Expr::RangeExpr { start, end, .. } => {
            if let Some(s) = start {
                collect_idents_in_expr(s, out);
            }
            if let Some(en) = end {
                collect_idents_in_expr(en, out);
            }
        }
        Expr::PipeExpr { left, right, .. } => {
            collect_idents_in_expr(left, out);
            collect_idents_in_expr(right, out);
        }
        Expr::Borrow { inner, .. }
        | Expr::Deref { inner, .. }
        | Expr::SharedExpr { inner, .. }
        | Expr::MoveExpr { inner, .. }
        | Expr::WeakExpr { inner, .. } => collect_idents_in_expr(inner, out),
        Expr::Cast { expr, .. } => collect_idents_in_expr(expr, out),
        Expr::Await { value, .. } => collect_idents_in_expr(value, out),
        Expr::Block { block, .. }
        | Expr::ComptimeBlock { body: block, .. }
        | Expr::QuantumBlock { body: block, .. } => collect_idents_in_block(block, out),
        Expr::InterpolatedString { parts, .. } => {
            for p in parts {
                if let StringPart::Expr(pe) = p {
                    collect_idents_in_expr(pe, out);
                }
            }
        }
        // True leaves (int/float/string/bool literals, etc.) contribute no idents.
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Module-private renaming for selective imports.
//
// A selective import (`use m::{a}`) drags in every module-local helper `a`
// transitively references. Those helpers kept their BARE names, so a helper
// that happened to share a name with a function from another imported module
// produced a false "duplicate function imported from multiple modules" error
// -- `use std::string::{split_lines}` (whose body calls std::string's
// internal `split`) plus `use std::re` (which exports `split`) could not
// coexist, even though the user imported disjoint names exactly as the error
// message advises. Mangling non-selected helpers to `__kry_pm_<module>_<name>`
// and rewriting references inside THAT module's included declarations keeps
// them callable while leaving the bare name free for whichever module the
// user actually imported it from.
//
// The walkers mirror collect_idents_* exactly: only `Expr::Identifier` is
// renamed (function call callees and function-as-value references); field
// names, method names, type names, and struct-literal names are never touched.
// ---------------------------------------------------------------------------

/// Names a pattern binds (payload/tuple/struct-field binders, plain idents).
fn collect_bound_in_pattern(p: &Pattern, out: &mut HashSet<String>) {
    match p {
        Pattern::Ident { name, .. } => {
            out.insert(name.clone());
        }
        Pattern::Tuple { elements, .. } => {
            for e in elements {
                collect_bound_in_pattern(e, out);
            }
        }
        Pattern::Struct { fields, .. } => {
            for (_, sub) in fields {
                collect_bound_in_pattern(sub, out);
            }
        }
        Pattern::Enum { fields, .. } => {
            for sub in fields {
                collect_bound_in_pattern(sub, out);
            }
        }
        Pattern::Or { patterns, .. } => {
            for sub in patterns {
                collect_bound_in_pattern(sub, out);
            }
        }
        _ => {}
    }
}


/// Rename with the shadow-aware map, LEXICALLY SCOPED: a helper reference is
/// renamed unless a local binding shadows that name AT THAT POINT. A
/// function-wide exclusion (the old approach) was too coarse -- a body that
/// binds a local named after a helper it ALSO calls in a different scope
/// (`fn pow` has `let mut exp` in its fast-path if-block AND calls the sibling
/// `exp()` in its general path) had the call left un-renamed while the helper
/// itself was mangled -> "undefined variable `exp`". Scope tracking renames
/// the general-path call (where the local is out of scope) and leaves the
/// fast-path local alone.
fn rename_in_fn_body(params: &[Param], body: &mut Block, map: &HashMap<String, String>) {
    let shadowed: HashSet<String> = params.iter().map(|p| p.name.clone()).collect();
    rename_block_scoped(body, map, &shadowed);
}

fn rename_block_scoped(b: &mut Block, map: &HashMap<String, String>, shadowed: &HashSet<String>) {
    // A `let` binding shadows the helper for the REMAINDER of THIS block, so
    // accumulate bindings statement-by-statement (nested blocks get their own
    // scope via the recursive calls in rename_stmt_scoped).
    let mut cur = shadowed.clone();
    for stmt in &mut b.stmts {
        rename_stmt_scoped(stmt, map, &cur);
        if let Stmt::Let { name, pattern, .. } = stmt {
            cur.insert(name.clone());
            if let Some(p) = pattern {
                collect_bound_in_pattern(p, &mut cur);
            }
        }
    }
}

fn rename_stmt_scoped(s: &mut Stmt, map: &HashMap<String, String>, shadowed: &HashSet<String>) {
    match s {
        Stmt::Let { value, .. } => {
            if let Some(v) = value {
                rename_expr_scoped(v, map, shadowed);
            }
        }
        Stmt::Assign { target, value, .. } => {
            rename_expr_scoped(target, map, shadowed);
            rename_expr_scoped(value, map, shadowed);
        }
        Stmt::Return { value: Some(v), .. } => rename_expr_scoped(v, map, shadowed),
        Stmt::Return { value: None, .. } => {}
        Stmt::If {
            condition,
            then_block,
            elif_clauses,
            else_block,
            ..
        } => {
            rename_expr_scoped(condition, map, shadowed);
            rename_block_scoped(then_block, map, shadowed);
            for (c, b) in elif_clauses {
                rename_expr_scoped(c, map, shadowed);
                rename_block_scoped(b, map, shadowed);
            }
            if let Some(b) = else_block {
                rename_block_scoped(b, map, shadowed);
            }
        }
        Stmt::For {
            pattern,
            iterable,
            body,
            ..
        } => {
            rename_expr_scoped(iterable, map, shadowed);
            let mut body_shadow = shadowed.clone();
            collect_bound_in_pattern(pattern, &mut body_shadow);
            rename_block_scoped(body, map, &body_shadow);
        }
        Stmt::While {
            condition, body, ..
        } => {
            rename_expr_scoped(condition, map, shadowed);
            rename_block_scoped(body, map, shadowed);
        }
        Stmt::Expr { expr, .. } | Stmt::Spawn { expr, .. } | Stmt::Throw { expr, .. } => {
            rename_expr_scoped(expr, map, shadowed)
        }
        Stmt::Select {
            branches, timeout, ..
        } => {
            for br in branches {
                rename_expr_scoped(&mut br.channel, map, shadowed);
                rename_block_scoped(&mut br.body, map, shadowed);
            }
            if let Some(t) = timeout {
                rename_expr_scoped(&mut t.duration_ms, map, shadowed);
                rename_block_scoped(&mut t.body, map, shadowed);
            }
        }
        Stmt::TryCatch {
            try_block,
            catch_name,
            catch_block,
            ..
        } => {
            rename_block_scoped(try_block, map, shadowed);
            let mut catch_shadow = shadowed.clone();
            catch_shadow.insert(catch_name.clone());
            rename_block_scoped(catch_block, map, &catch_shadow);
        }
        Stmt::DenyBlock { body, .. } => rename_block_scoped(body, map, shadowed),
        Stmt::Break { .. } | Stmt::Continue { .. } => {}
    }
}

fn rename_expr_scoped(e: &mut Expr, map: &HashMap<String, String>, shadowed: &HashSet<String>) {
    match e {
        Expr::Identifier { name, .. }
            if !shadowed.contains(name.as_str()) => {
                if let Some(new) = map.get(name) {
                    *name = new.clone();
                }
            }
        Expr::FieldAccess { object, .. } => rename_expr_scoped(object, map, shadowed),
        Expr::IndexAccess { object, index, .. } => {
            rename_expr_scoped(object, map, shadowed);
            rename_expr_scoped(index, map, shadowed);
        }
        Expr::BinaryOp { left, right, .. } => {
            rename_expr_scoped(left, map, shadowed);
            rename_expr_scoped(right, map, shadowed);
        }
        Expr::UnaryOp { operand, .. } => rename_expr_scoped(operand, map, shadowed),
        Expr::FnCall { callee, args, .. } => {
            rename_expr_scoped(callee, map, shadowed);
            for a in args {
                rename_expr_scoped(a, map, shadowed);
            }
        }
        Expr::MethodCall { object, args, .. } => {
            rename_expr_scoped(object, map, shadowed);
            for a in args {
                rename_expr_scoped(a, map, shadowed);
            }
        }
        Expr::StaticMethodCall {
            type_name,
            method,
            args,
            ..
        } => {
            // A module-qualified call (`trie::contains(..)`) names the module
            // function through the key `module::name`; plain helper maps never
            // carry one, so only `isolate_builtin_shadows` triggers this.
            if let Some(new) = map.get(&format!("{type_name}::{method}")) {
                *method = new.clone();
            }
            for a in args {
                rename_expr_scoped(a, map, shadowed);
            }
        }
        Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
            for el in elements {
                rename_expr_scoped(el, map, shadowed);
            }
        }
        Expr::MapLiteral { entries, .. } => {
            for (k, v) in entries {
                rename_expr_scoped(k, map, shadowed);
                rename_expr_scoped(v, map, shadowed);
            }
        }
        Expr::StructLiteral { fields, .. } => {
            for (_, v) in fields {
                rename_expr_scoped(v, map, shadowed);
            }
        }
        Expr::Lambda { params, body, .. } => {
            let mut body_shadow = shadowed.clone();
            for p in params.iter() {
                body_shadow.insert(p.name.clone());
            }
            rename_expr_scoped(body, map, &body_shadow);
        }
        Expr::IfExpr {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            rename_expr_scoped(condition, map, shadowed);
            rename_block_scoped(then_branch, map, shadowed);
            if let Some(eb) = else_branch {
                rename_block_scoped(eb, map, shadowed);
            }
        }
        Expr::MatchExpr { subject, arms, .. } => {
            rename_expr_scoped(subject, map, shadowed);
            for arm in arms {
                let mut arm_shadow = shadowed.clone();
                collect_bound_in_pattern(&arm.pattern, &mut arm_shadow);
                if let Some(g) = &mut arm.guard {
                    rename_expr_scoped(g, map, &arm_shadow);
                }
                rename_expr_scoped(&mut arm.body, map, &arm_shadow);
            }
        }
        Expr::RangeExpr { start, end, .. } => {
            if let Some(s) = start {
                rename_expr_scoped(s, map, shadowed);
            }
            if let Some(en) = end {
                rename_expr_scoped(en, map, shadowed);
            }
        }
        Expr::PipeExpr { left, right, .. } => {
            rename_expr_scoped(left, map, shadowed);
            rename_expr_scoped(right, map, shadowed);
        }
        Expr::Borrow { inner, .. }
        | Expr::Deref { inner, .. }
        | Expr::SharedExpr { inner, .. }
        | Expr::MoveExpr { inner, .. }
        | Expr::WeakExpr { inner, .. } => rename_expr_scoped(inner, map, shadowed),
        Expr::Cast { expr, .. } => rename_expr_scoped(expr, map, shadowed),
        Expr::Await { value, .. } => rename_expr_scoped(value, map, shadowed),
        Expr::Block { block, .. }
        | Expr::ComptimeBlock { body: block, .. }
        | Expr::QuantumBlock { body: block, .. } => rename_block_scoped(block, map, shadowed),
        Expr::InterpolatedString { parts, .. } => {
            for p in parts {
                if let StringPart::Expr(pe) = p {
                    rename_expr_scoped(pe, map, shadowed);
                }
            }
        }
        _ => {}
    }
}

fn rename_idents_in_decl(d: &mut Decl, map: &HashMap<String, String>) {
    match d {
        Decl::Function {
            name, params, body, ..
        } => {
            if let Some(new) = map.get(name) {
                *name = new.clone();
            }
            if let Some(b) = body {
                rename_in_fn_body(params, b, map);
            }
        }
        Decl::Impl { methods, .. } | Decl::Trait { methods, .. } => {
            for m in methods {
                // Method NAMES are never in the map (only top-level module
                // functions are mangled); this renames helper calls in bodies.
                if let Decl::Function {
                    params,
                    body: Some(b),
                    ..
                } = m
                {
                    rename_in_fn_body(params, b, map);
                }
            }
        }
        Decl::Const { name, value, .. } => {
            if let Some(new) = map.get(name) {
                *name = new.clone();
            }
            rename_expr_scoped(value, map, &HashSet::new())
        }
        Decl::Actor { handlers, .. } => {
            for h in handlers {
                rename_in_fn_body(&h.params, &mut h.body, map);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod trusted_stdlib_tests {
    use super::{file_identity, is_within_trusted, trusted_stdlib_dir, untrusted_stdlib_note, TRUSTED_STDLIB_ENV};
    use std::fs;
    use std::path::{Path, PathBuf};

    /// A fresh directory tree under the system temp dir, per test.
    fn root(name: &str) -> PathBuf {
        let r = std::env::temp_dir().join(format!("kryos_trust_{}_{name}", std::process::id()));
        let _ = fs::remove_dir_all(&r);
        fs::create_dir_all(&r).unwrap();
        r
    }

    fn mkdirs(p: &Path) -> PathBuf {
        fs::create_dir_all(p).unwrap();
        p.to_path_buf()
    }

    /// P0 security audit: a path served over the network (here the
    /// `\\localhost\C$\..` admin share) is never trusted, even when it is
    /// the stdlib directory: the file identity such a path reports comes from
    /// the server, which can report any value. This withdraws carryover A8's
    /// UNC case (fail closed). Skips where the admin share is not reachable.
    #[cfg(windows)]
    #[test]
    fn a_stdlib_reached_over_the_network_is_never_trusted() {
        let r = fs::canonicalize(root("unc")).unwrap();
        let trusted = mkdirs(&r.join("stdlib").join("std"));
        let other = mkdirs(&r.join("other"));
        fs::write(trusted.join("m.kry"), "").unwrap();
        fs::write(other.join("m.kry"), "").unwrap();
        let unc = |p: &Path| -> PathBuf {
            let t = p.display().to_string();
            let t = t.strip_prefix(r"\\?\").unwrap_or(&t);
            let (drive, rest) = t.split_at(1);
            PathBuf::from(format!(r"\\localhost\{drive}${}", &rest[1..]))
        };
        if !unc(&r).is_dir() {
            eprintln!("skipped: admin share not reachable");
            return;
        }
        let stdlib = r.join("stdlib");
        assert!(!is_within_trusted(&unc(&trusted.join("m.kry")), &stdlib));
        assert!(!is_within_trusted(&trusted.join("m.kry"), &unc(&stdlib)));
        assert_eq!(file_identity(&unc(&trusted)), None, "a network path has no local identity");
        assert!(is_within_trusted(&trusted.join("m.kry"), &stdlib));
        assert!(!is_within_trusted(&unc(&other.join("m.kry")), &stdlib));
        assert!(!is_within_trusted(&unc(&r.join("missing.kry")), &stdlib));
    }

    /// Review R2 + P0 security audit: on Windows the identity is the path
    /// the local mount manager gives the open file, in volume-GUID form
    /// (`\\?\Volume{..}\..`). Nothing a volume reports about itself (serial,
    /// file ids: both forgeable by an SMB server or a crafted disk image)
    /// goes into it. One directory under two spellings is one identity;
    /// another directory, or a path that does not open, is not.
    #[cfg(windows)]
    #[test]
    fn windows_identity_is_the_volume_guid_path() {
        let r = root("fileid");
        let a = mkdirs(&r.join("a"));
        let b = mkdirs(&r.join("b"));
        let id_a = file_identity(&a).expect("a directory has an identity");
        assert!(id_a.to_string_lossy().starts_with(r"\\?\Volume{"), "not a volume GUID path: {}", id_a.display());
        assert_eq!(file_identity(&fs::canonicalize(&a).unwrap()).as_ref(), Some(&id_a));
        assert_eq!(file_identity(&b.join("..").join("a")).as_ref(), Some(&id_a));
        assert_ne!(file_identity(&b).as_ref(), Some(&id_a));
        assert_eq!(file_identity(&r.join("missing")), None);
        fs::write(a.join("f"), "").unwrap();
        assert!(file_identity(&a.join("f")).is_some_and(|f| f != id_a));
    }

    /// A same-named directory elsewhere is never the trusted one.
    #[test]
    fn a_same_named_directory_elsewhere_is_not_trusted() {
        let r = root("samename");
        let a = mkdirs(&r.join("a").join("stdlib"));
        let b = mkdirs(&r.join("b").join("stdlib"));
        fs::write(b.join("m.kry"), "").unwrap();
        assert!(!is_within_trusted(&b.join("m.kry"), &a));
        assert!(is_within_trusted(&b.join("m.kry"), &b));
    }

    /// A toolchain source checkout: `<ws>/crates/kryos-driver/Cargo.toml`.
    fn manifest(ws: &Path) -> PathBuf {
        let m = mkdirs(&ws.join("crates").join("kryos-driver"));
        fs::write(m.join("Cargo.toml"), "[package]\n").unwrap();
        m
    }

    /// An installed binary with no stdlib beside it, run on a project whose
    /// dependency ships its own `stdlib/`: nothing is trusted. (The
    /// importing file and `KRYOS_STDLIB_DIR` were inputs here until SEC-2;
    /// the old lookup returned the dependency's folder.)
    #[test]
    fn a_dependency_stdlib_folder_is_never_trusted() {
        let r = root("dep");
        mkdirs(&r.join("dep").join("stdlib"));
        mkdirs(&r.join("dep").join("src"));
        let exe = mkdirs(&r.join("tool").join("bin"));
        assert_eq!(trusted_stdlib_dir(None, Some(&exe), None), None);
    }

    #[test]
    fn the_exe_lookup_does_not_walk_above_its_two_layouts() {
        let r = root("exe_up");
        mkdirs(&r.join("stdlib"));
        let exe = mkdirs(&r.join("a").join("b").join("bin"));
        assert_eq!(trusted_stdlib_dir(None, Some(&exe), None), None);
    }

    #[test]
    fn the_manifest_lookup_does_not_walk_above_the_workspace() {
        let r = root("above");
        mkdirs(&r.join("stdlib"));
        let m = manifest(&r.join("ws"));
        assert_eq!(trusted_stdlib_dir(None, None, Some(&m)), None);
    }

    #[test]
    fn the_manifest_lookup_needs_a_real_checkout() {
        let r = root("gone");
        mkdirs(&r.join("ws").join("stdlib"));
        let m = r.join("ws").join("crates").join("kryos-driver"); // no Cargo.toml
        assert_eq!(trusted_stdlib_dir(None, None, Some(&m)), None);
    }

    #[test]
    fn the_toolchain_checkout_stdlib_is_trusted() {
        let r = root("ws");
        let std_dir = mkdirs(&r.join("ws").join("stdlib"));
        let m = manifest(&r.join("ws"));
        let exe = mkdirs(&r.join("ws").join("target").join("release"));
        let got = trusted_stdlib_dir(None, Some(&exe), Some(&m));
        assert_eq!(got.map(|p| fs::canonicalize(p).unwrap()), Some(fs::canonicalize(std_dir).unwrap()));
    }

    /// The manifest dir is a path embedded at build time (a CI runner's
    /// `D:\a\..` for a release binary). A binary running from anywhere else
    /// must not trust whatever someone places at that path.
    #[test]
    fn the_embedded_checkout_is_trusted_only_for_an_exe_inside_it() {
        let r = root("planted");
        mkdirs(&r.join("ws").join("stdlib"));
        let m = manifest(&r.join("ws"));
        let exe = mkdirs(&r.join("installed").join("bin"));
        assert_eq!(trusted_stdlib_dir(None, Some(&exe), Some(&m)), None);
        assert_eq!(trusted_stdlib_dir(None, None, Some(&m)), None);
    }

    /// A path that does not resolve is never inside the trusted dir, even
    /// when its spelling starts with it (`stdlib/../x` does, lexically).
    #[test]
    fn trust_needs_both_paths_to_resolve() {
        let r = root("canon");
        let trusted = fs::canonicalize(mkdirs(&r.join("stdlib"))).unwrap();
        fs::write(trusted.join("a.kry"), "").unwrap();
        assert!(is_within_trusted(&trusted.join("a.kry"), &trusted));
        assert!(!is_within_trusted(&trusted.join("..").join("evil.kry"), &trusted));
        assert!(!is_within_trusted(&trusted.join("a.kry"), &r.join("missing")));
    }

    #[test]
    fn exe_relative_layouts_are_trusted() {
        let r = root("exe");
        let flat = mkdirs(&r.join("flat"));
        let flat_std = mkdirs(&flat.join("stdlib"));
        let got = trusted_stdlib_dir(None, Some(&flat), None);
        assert_eq!(got, Some(flat_std));
        let bin = mkdirs(&r.join("dist").join("bin"));
        mkdirs(&r.join("dist").join("stdlib"));
        let got = trusted_stdlib_dir(None, Some(&bin), None).unwrap();
        assert_eq!(fs::canonicalize(got).unwrap(), fs::canonicalize(r.join("dist").join("stdlib")).unwrap());
    }

    #[test]
    fn the_explicit_trusted_dir_wins_and_a_missing_one_fails_closed() {
        let r = root("explicit");
        let explicit = mkdirs(&r.join("trusted"));
        let exe = mkdirs(&r.join("bin"));
        let exe_std = mkdirs(&exe.join("stdlib"));
        let got = trusted_stdlib_dir(Some(explicit.clone()), Some(&exe), None);
        assert_eq!(got, Some(explicit));
        let missing = r.join("nope");
        let got = trusted_stdlib_dir(Some(missing), Some(&exe), None);
        assert_eq!(got, None, "a set but missing trusted dir must not fall back to {}", exe_std.display());
    }

    /// A binary built or installed outside the checkout reads `use std::`
    /// from a stdlib it does not trust: the rejection names the variable
    /// that trusts it (re-review 4).
    #[test]
    fn an_untrusted_stdlib_module_gets_a_note_naming_the_variable() {
        let r = root("note");
        let std_dir = mkdirs(&r.join("stdlib"));
        let module = std_dir.join("string.kry");
        fs::write(&module, "").unwrap();
        let main = mkdirs(&r.join("app")).join("main.kry");
        fs::write(&main, "").unwrap();
        let note = untrusted_stdlib_note(&module, &main, Some(&std_dir), None).expect("a note");
        assert!(note.contains(TRUSTED_STDLIB_ENV), "{note}");
        assert!(note.contains(&std_dir.display().to_string()), "{note}");
        assert!(!note.contains(r"\\?\"), "no verbatim prefix in a path a person copies: {note}");
    }

    /// No note for a user module, for a trusted stdlib, or for a project
    /// laid out INSIDE the stdlib folder: telling someone to trust a folder
    /// their own project sits in would invite trusting a planted `stdlib/`.
    #[test]
    fn no_note_for_user_modules_or_a_trusted_stdlib() {
        let r = root("nonote");
        let std_dir = mkdirs(&r.join("stdlib"));
        let module = std_dir.join("string.kry");
        fs::write(&module, "").unwrap();
        let main = mkdirs(&r.join("app")).join("main.kry");
        fs::write(&main, "").unwrap();
        let user = mkdirs(&r.join("proj")).join("peek.kry");
        fs::write(&user, "").unwrap();
        let planted_main = mkdirs(&std_dir.join("proj")).join("main.kry");
        fs::write(&planted_main, "").unwrap();
        let planted_peek = std_dir.join("proj").join("peek.kry");
        fs::write(&planted_peek, "").unwrap();
        assert_eq!(untrusted_stdlib_note(&user, &main, Some(&std_dir), None), None);
        assert_eq!(untrusted_stdlib_note(&module, &main, Some(&std_dir), Some(&std_dir)), None);
        assert_eq!(untrusted_stdlib_note(&module, &main, None, None), None);
        assert_eq!(untrusted_stdlib_note(&planted_peek, &planted_main, Some(&std_dir), None), None);
    }
}

