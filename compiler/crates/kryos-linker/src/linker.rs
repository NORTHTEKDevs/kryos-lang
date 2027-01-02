//! Linker invocation - constructs and runs system linker commands to produce
//! final executables, shared libraries, or WASM binaries.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::target::{Arch, Env, Os, Target};

/// How to link the output binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkType {
    /// Produce a fully static executable.
    Static,
    /// Produce a dynamically linked executable (default).
    Dynamic,
    /// Produce a shared library (.so / .dylib / .dll).
    SharedLib,
}

/// Configuration for a single link invocation.
#[derive(Debug, Clone)]
pub struct LinkerConfig {
    /// Target triple for the output.
    pub target: Target,
    /// Object files (.o) produced by codegen.
    pub object_files: Vec<PathBuf>,
    /// Path to the Kryos runtime library (libkryos_rt.a).
    ///
    /// NOTE: `kryos-stdlib-native` is built as a `staticlib` that depends on
    /// `kryos-rt` (also a `staticlib`), so cargo bundles a full copy of
    /// every `kryos-rt` compiled object - including all of its
    /// `#[no_mangle] extern "C"` runtime symbols (`kryos_coop_*`,
    /// `kryos_sleep`, `kryos_array_*`, ...) - directly into
    /// `libkryos_stdlib_native.a` / `kryos_stdlib_native.lib`. That makes
    /// `stdlib_native` a strict superset of `runtime_lib`'s public C ABI.
    /// See `push_runtime_libs` below: when both are present, only
    /// `stdlib_native` is emitted on the link line to avoid duplicate-symbol
    /// link errors (MSVC LNK2005 et al.) from linking the same runtime
    /// symbols twice.
    pub runtime_lib: Option<PathBuf>,
    /// Path to the Kryos native stdlib library (libkryos_stdlib_native.a).
    pub stdlib_native: Option<PathBuf>,
    /// Output binary path.
    pub output: PathBuf,
    /// Link type (static, dynamic, or shared lib).
    pub link_type: LinkType,
    /// Extra library names to link (-l flags).
    pub extra_libs: Vec<String>,
    /// Extra library search directories (-L flags).
    pub extra_lib_dirs: Vec<PathBuf>,
    /// macOS frameworks to link (`-framework X`, two tokens each). Empty on
    /// other platforms. Needed because native-tls (postgres feature) pulls
    /// in Security.framework + CoreFoundation on Darwin.
    pub extra_frameworks: Vec<String>,
    /// Enable Link-Time Optimization. Passes `-flto=thin` to the link
    /// driver so cross-module inlining of runtime helpers takes effect.
    /// Default: false.
    pub lto: bool,
    /// Emit/preserve debug info at link time (passes `-g` to the link
    /// driver). Required when the per-object clang invocation embedded
    /// DWARF and LTO is enabled - otherwise the link step would strip
    /// our `!llvm.dbg.cu` compile unit during cross-module merge.
    pub debug_info: bool,
    /// Windows MSVC only: link the static C runtime (/MT: libcmt,
    /// libvcruntime, libucrt) instead of the DLL CRT, so the program imports
    /// no vcruntime / ucrtbase / api-ms-win-crt DLL (KRYOS_CRT=static). The
    /// runtime libraries must then be built with `+crt-static` too.
    /// Default: false (the DLL CRT, as in 1.5.0).
    pub static_crt: bool,
}

impl Default for LinkerConfig {
    fn default() -> Self {
        Self {
            target: Target::host(),
            object_files: Vec::new(),
            runtime_lib: None,
            stdlib_native: None,
            output: PathBuf::from("a.out"),
            link_type: LinkType::Dynamic,
            extra_libs: Vec::new(),
            extra_lib_dirs: Vec::new(),
            extra_frameworks: Vec::new(),
            lto: false,
            debug_info: false,
            static_crt: false,
        }
    }
}

/// Errors that can occur during linking.
#[derive(Debug)]
pub enum LinkError {
    /// The system linker could not be found.
    LinkerNotFound(String),
    /// The linker process failed to start.
    SpawnFailed {
        linker: String,
        error: std::io::Error,
    },
    /// The linker exited with a non-zero status.
    LinkFailed {
        linker: String,
        exit_code: Option<i32>,
        stderr: String,
    },
    /// No object files were provided.
    NoObjectFiles,
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::LinkerNotFound(msg) => write!(f, "linker not found: {msg}"),
            LinkError::SpawnFailed { linker, error } => {
                write!(f, "failed to spawn linker '{linker}': {error}")
            }
            LinkError::LinkFailed {
                linker,
                exit_code,
                stderr,
            } => {
                write!(
                    f,
                    "linker '{linker}' failed (exit code: {})\n{stderr}",
                    exit_code.map_or("unknown".to_string(), |c| c.to_string())
                )
            }
            LinkError::NoObjectFiles => write!(f, "no object files provided to linker"),
        }
    }
}

impl std::error::Error for LinkError {}

/// Run the system linker with the given configuration.
pub fn link(config: &LinkerConfig) -> Result<(), LinkError> {
    if config.object_files.is_empty() {
        let _ = ();
        return Err(LinkError::NoObjectFiles);
    }

    // When LTO is enabled and the object files contain LLVM bitcode rather
    // than native machine code, the linker must be clang (which knows how to
    // invoke LLVM's gold/lld plugin). Plain gcc/cc will fail with
    // "file format not recognized".
    //
    // The clang-driver path is Unix-only: it builds a Unix-style command line
    // (`-o`, `-l`, `-L`). On Windows/MSVC the link command is MSVC-syntax
    // (`/OUT:`, `/LIBPATH:`, `kernel32.lib`), which clang cannot parse - and
    // anyway link.exe has its own LTO via `/LTCG` on native COFF objects, so
    // codegen does not emit bitcode-bearing objects when targeting MSVC.
    // For Windows/MSVC always go straight to `find_system_linker` (link.exe).
    let is_msvc = config.target.os == Os::Windows && config.target.env == Env::Msvc;
    let linker_path = if config.lto && !is_msvc {
        find_clang_linker(&config.target)
            .or_else(|_| find_system_linker(&config.target))
            .map_err(LinkError::LinkerNotFound)?
    } else {
        find_system_linker(&config.target).map_err(LinkError::LinkerNotFound)?
    };

    let mut cmd = build_command(&linker_path, config);

    let output = cmd.output().map_err(|e| LinkError::SpawnFailed {
        linker: linker_path.display().to_string(),
        error: e,
    })?;

    if output.status.success() {
        Ok(())
    } else {
        // MSVC link.exe writes errors to stdout, not stderr
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let combined = if stderr.is_empty() {
            stdout
        } else {
            format!("{stderr}\n{stdout}")
        };
        Err(LinkError::LinkFailed {
            linker: linker_path.display().to_string(),
            exit_code: output.status.code(),
            stderr: combined,
        })
    }
}

/// Build the linker `Command` from the config. This is separated from `link`
/// so that tests can inspect the constructed command line without executing it.
pub fn build_command(linker_path: &Path, config: &LinkerConfig) -> Command {
    let mut cmd = Command::new(linker_path);

    match (config.target.os, config.target.env) {
        (Os::Windows, Env::Msvc) => {
            // link.exe looks for a bare library name (`kernel32.lib`) in its
            // current directory before /LIBPATH and %LIB%, so a library
            // planted where the user builds would replace the system one.
            // Run it in its own directory; every path of ours is absolute.
            if let Some(dir) = linker_path.parent().filter(|d| !d.as_os_str().is_empty()) {
                cmd.current_dir(dir);
            }
            build_msvc_command(&mut cmd, config)
        }
        _ if config.target.is_wasm() => build_wasm_command(&mut cmd, config),
        _ => build_unix_command(&mut cmd, config),
    }

    cmd
}

/// Push the runtime/stdlib-native static libraries onto the link line.
///
/// `kryos_stdlib_native.lib` (a `staticlib` depending on `kryos-rt`, also a
/// `staticlib`) bundles a full copy of every `kryos-rt` compiled object,
/// including all of `kryos-rt`'s `#[no_mangle] extern "C"` runtime symbols.
/// Passing both `runtime_lib` and `stdlib_native` on the same link line
/// therefore defines every shared runtime symbol twice, which MSVC's
/// link.exe rejects with LNK2005 whenever archive-member extraction pulls
/// in a `stdlib_native` object that shares a codegen unit with one of the
/// duplicated symbols (e.g. any program that imports a native-FFI stdlib
/// module such as `std::re` or `std::datetime`).
///
/// Since `stdlib_native` is a confirmed strict superset of `runtime_lib`'s
/// public C ABI, only one is ever linked: prefer `stdlib_native` when
/// present (it also satisfies every symbol `runtime_lib` would have
/// provided), falling back to `runtime_lib` alone otherwise.
fn push_runtime_libs(cmd: &mut Command, config: &LinkerConfig) {
    if let Some(lib) = runtime_lib_arg(config) {
        cmd.arg(lib);
    }
}

/// The one runtime library `push_runtime_libs` links.
fn runtime_lib_arg(config: &LinkerConfig) -> Option<&PathBuf> {
    config.stdlib_native.as_ref().or(config.runtime_lib.as_ref())
}

/// `p` against the current directory, so it names the same file when the
/// linker runs elsewhere (see `build_command`).
fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Build a command line for Unix-like linkers (cc, gcc, clang).
fn build_unix_command(cmd: &mut Command, config: &LinkerConfig) {
    // Output path
    cmd.arg("-o").arg(&config.output);

    // Link type flags
    match config.link_type {
        LinkType::Static => {
            cmd.arg("-static");
        }
        LinkType::SharedLib => {
            cmd.arg("-shared");
        }
        LinkType::Dynamic => {} // default behavior
    }

    // Object files
    for obj in &config.object_files {
        cmd.arg(obj);
    }

    // Runtime and stdlib libraries
    push_runtime_libs(cmd, config);

    // Extra library search directories
    for dir in &config.extra_lib_dirs {
        cmd.arg("-L").arg(dir);
    }

    // Extra libraries
    for lib in &config.extra_libs {
        cmd.arg(format!("-l{lib}"));
    }

    // macOS frameworks (-framework is two tokens; the -l loop can't emit it).
    for fw in &config.extra_frameworks {
        cmd.arg("-framework").arg(fw);
    }

    // LTO: pass through to link driver so the linker invokes LLVM's
    // cross-module optimizer. Combined with `-flto=thin` on the per-object
    // clang invocation this lets the linker inline runtime helpers
    // (kryos_array_get/set/len) directly into user code.
    if config.lto {
        cmd.arg("-flto=thin");
    }

    // Debug info: when -g was passed at compile time, also pass -g to
    // the link driver so LTO preserves our DWARF compile unit.
    if config.debug_info {
        cmd.arg("-g");
    }
}

/// Build a command line for MSVC's link.exe.
fn build_msvc_command(cmd: &mut Command, config: &LinkerConfig) {
    cmd.arg(format!("/OUT:{}", absolute(&config.output).display()));
    cmd.arg("/NOLOGO");

    match config.link_type {
        LinkType::SharedLib => {
            cmd.arg("/DLL");
        }
        LinkType::Static => {
            cmd.arg("/LTCG");
        }
        LinkType::Dynamic => {
            cmd.arg("/SUBSYSTEM:CONSOLE");
            cmd.arg("/ENTRY:mainCRTStartup");
            // Step 42 progression on stack-depth flakes:
            //   default 1 MB:    6+ modules flake (parser, types, lower, ...)
            //   8 MB:            parser+types stable, lower flaky
            //   16 MB:           types fully stable, parser+lower flake 1/15
            //   32 MB:           only parser flakes 1/20  <- sweet spot
            //   64 MB:           regression (3 modules flaky again)
            cmd.arg("/STACK:33554432");
            // KRYOS_NO_ASLR=1 disables ASLR for stage-1 self-host
            // bootstrap stability (per-process VA randomization
            // contributes to parser/types/lower flakes). Should only
            // be set when building stage-1; leaving ASLR enabled is
            // the right default for production user binaries.
            if std::env::var_os("KRYOS_NO_ASLR").is_some() {
                cmd.arg("/DYNAMICBASE:NO");
            }
            // Step 49 (overnight reproducibility): /Brepro zeros the PE
            // TimeDateStamp and other build-time-varying fields, giving a
            // deterministic .exe hash across builds with identical inputs.
            // Costs nothing for end users and is required for stage-1
            // bootstrap to produce stable artifacts.
            cmd.arg("/Brepro");
        }
    }

    // Debug info: when -g was passed at compile time, the codegen emits
    // CodeView records into the .debug$S/.debug$T COFF sections of each
    // object file. /DEBUG tells link.exe to consume those records and
    // produce a .pdb sidecar next to the output binary.
    if config.debug_info {
        cmd.arg("/DEBUG");
    }

    // Object files
    for obj in &config.object_files {
        cmd.arg(absolute(obj));
    }

    // Runtime and stdlib libraries, absolute (link.exe runs in its own dir).
    if let Some(lib) = runtime_lib_arg(config) {
        cmd.arg(absolute(lib));
    }

    // Add MSVC CRT and Windows SDK library paths.
    //
    // When the MSVC Developer Command Prompt is active (e.g. after
    // running `vcvars64.bat` or the `ilammy/msvc-dev-cmd` GitHub Action),
    // the `LIB` env var already contains every required path. `link.exe`
    // reads `%LIB%` automatically when invoked, so we don't need to pass
    // /LIBPATH at all in that case - doing so risks /LIBPATH ordering bugs
    // between an SDK we found and an SDK the dev-prompt expects. Only fall
    // back to filesystem probing when `LIB` is empty.
    let lib_env_set = std::env::var_os("LIB")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if !lib_env_set {
        for lib_path in find_msvc_lib_paths(config.target.arch) {
            cmd.arg(format!("/LIBPATH:{}", lib_path.display()));
        }
    }

    // Link the C runtime and kernel libraries. The CRT flavor must match the
    // one kryos_stdlib_native.lib / kryos_rt.lib were built with: mixing
    // libcmt.lib (static /MT) with libs that embed /DEFAULTLIB:MSVCRT causes
    // LNK4098 and unresolved __imp_* symbols.
    if config.static_crt {
        // /MT: the runtime libraries were built with +crt-static.
        cmd.arg("/NODEFAULTLIB:msvcrt.lib");
        cmd.arg("/NODEFAULTLIB:vcruntime.lib");
        cmd.arg("/NODEFAULTLIB:ucrt.lib");
        cmd.arg("libcmt.lib");
        cmd.arg("libvcruntime.lib");
        cmd.arg("libucrt.lib");
    } else {
        // /MD, the default runtime libraries.
        cmd.arg("/NODEFAULTLIB:libcmt.lib");
        cmd.arg("msvcrt.lib");
        cmd.arg("vcruntime.lib");
        cmd.arg("ucrt.lib");
    }
    // Provides non-__imp_ definitions of printf/puts/etc. so codegen object
    // files (which call printf directly) link against the DLL CRT.
    cmd.arg("legacy_stdio_definitions.lib");
    cmd.arg("kernel32.lib");

    // Extra library search directories
    for dir in &config.extra_lib_dirs {
        cmd.arg(format!("/LIBPATH:{}", absolute(dir).display()));
    }

    // Extra libraries
    for lib in &config.extra_libs {
        cmd.arg(format!("{lib}.lib"));
    }
}

/// Find MSVC CRT and Windows SDK library directories.
///
/// Used as a fallback when `%LIB%` is not set (i.e. we're not running
/// under a Developer Command Prompt). Probes a wide range of common
/// installation layouts:
///
///   * VS Enterprise 2022 ships under `C:\Program Files\...` (64-bit),
///     not `Program Files (x86)`. GitHub Actions `windows-latest` uses
///     Enterprise.
///   * VS Community / BuildTools default to `Program Files (x86)`.
///   * `vswhere.exe` (always installed at `C:\Program Files (x86)\Microsoft
///     Visual Studio\Installer\vswhere.exe`) is the canonical discovery
///     mechanism and we try it first when present.
///   * Windows SDKs live at either `Program Files (x86)\Windows Kits\10`
///     or `Program Files\Windows Kits\10` depending on installer choices.
fn find_msvc_lib_paths(arch: Arch) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let arch_dir = match arch {
        Arch::X86_64 => "x64",
        Arch::Aarch64 => "arm64",
        _ => return paths,
    };

    // ---- 1. vswhere.exe: the canonical Microsoft discovery tool. ----
    if let Some(vs_install) = vswhere_install_path() {
        let msvc_root = vs_install.join("VC").join("Tools").join("MSVC");
        if let Some(lib_dir) = latest_versioned_subdir(&msvc_root, |ver| {
            let lib = ver.join("lib").join(arch_dir);
            if lib.is_dir() { Some(lib) } else { None }
        }) {
            paths.push(lib_dir);
        }
    }

    // ---- 2. Filesystem probe across both Program Files roots. ----
    if paths.is_empty() {
        for pf in program_files_roots() {
            for edition in &["Enterprise", "Professional", "Community", "BuildTools"] {
                let msvc_dir = pf
                    .join("Microsoft Visual Studio")
                    .join("2022")
                    .join(edition)
                    .join("VC")
                    .join("Tools")
                    .join("MSVC");
                if let Some(lib_dir) = latest_versioned_subdir(&msvc_dir, |ver| {
                    let lib = ver.join("lib").join(arch_dir);
                    if lib.is_dir() { Some(lib) } else { None }
                }) {
                    paths.push(lib_dir);
                    break;
                }
            }
            if !paths.is_empty() {
                break;
            }
        }
    }

    // ---- 3. Windows SDK (ucrt + um). Try both Program Files roots. ----
    let sdk_roots = [
        PathBuf::from("C:\\Program Files (x86)\\Windows Kits\\10\\Lib"),
        PathBuf::from("C:\\Program Files\\Windows Kits\\10\\Lib"),
    ];
    for sdk_root in &sdk_roots {
        if !sdk_root.is_dir() {
            continue;
        }
        if let Some(sdk_ver) = latest_versioned_subdir(sdk_root, |v| {
            if v.is_dir() { Some(v.to_path_buf()) } else { None }
        }) {
            let ucrt_dir = sdk_ver.join("ucrt").join(arch_dir);
            if ucrt_dir.is_dir() {
                paths.push(ucrt_dir);
            }
            let um_dir = sdk_ver.join("um").join(arch_dir);
            if um_dir.is_dir() {
                paths.push(um_dir);
            }
            break;
        }
    }

    paths
}

/// Return the candidate Program Files roots to probe, with `Program Files`
/// (64-bit) listed before `Program Files (x86)` because modern VS 2022
/// installs the 64-bit toolchain to the 64-bit root.
fn program_files_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(pf) = std::env::var("ProgramFiles") {
        roots.push(PathBuf::from(pf));
    }
    if let Ok(pfx86) = std::env::var("ProgramFiles(x86)") {
        roots.push(PathBuf::from(pfx86));
    }
    // Hard-coded fallbacks in case the env vars aren't set.
    for hc in ["C:\\Program Files", "C:\\Program Files (x86)"] {
        let p = PathBuf::from(hc);
        if !roots.contains(&p) {
            roots.push(p);
        }
    }
    roots
}

/// Run `vswhere.exe -latest -property installationPath` to locate the
/// most recent VS install. Returns `None` if vswhere isn't present or
/// reports no installs.
fn vswhere_install_path() -> Option<PathBuf> {
    let vswhere_paths = [
        PathBuf::from(
            "C:\\Program Files (x86)\\Microsoft Visual Studio\\Installer\\vswhere.exe",
        ),
        PathBuf::from(
            "C:\\Program Files\\Microsoft Visual Studio\\Installer\\vswhere.exe",
        ),
    ];
    let vswhere = vswhere_paths.iter().find(|p| p.is_file())?;
    let output = Command::new(vswhere)
        .args([
            "-latest",
            "-products",
            "*",
            "-requires",
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "-property",
            "installationPath",
            "-nologo",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if path.is_empty() {
        return None;
    }
    let p = PathBuf::from(path);
    if p.is_dir() { Some(p) } else { None }
}

/// Read a directory expected to contain versioned subdirectories (e.g.
/// `14.39.33519`), sort them newest-first, and return the first match
/// for which `pick` returns `Some`.
fn latest_versioned_subdir<F>(root: &std::path::Path, pick: F) -> Option<PathBuf>
where
    F: Fn(&std::path::Path) -> Option<PathBuf>,
{
    let entries = std::fs::read_dir(root).ok()?;
    let mut versions: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    versions.reverse();
    for ver_dir in versions {
        if let Some(picked) = pick(&ver_dir) {
            return Some(picked);
        }
    }
    None
}

/// Build a command line for wasm-ld.
fn build_wasm_command(cmd: &mut Command, config: &LinkerConfig) {
    cmd.arg("-o").arg(&config.output);
    cmd.arg("--no-entry");
    cmd.arg("--export-dynamic");

    // Object files
    for obj in &config.object_files {
        cmd.arg(obj);
    }

    // Runtime and stdlib libraries
    push_runtime_libs(cmd, config);

    // Extra library search directories
    for dir in &config.extra_lib_dirs {
        cmd.arg("-L").arg(dir);
    }

    // Extra libraries
    for lib in &config.extra_libs {
        cmd.arg(format!("-l{lib}"));
    }
}

/// Locate a system linker on PATH appropriate for the given target.
///
/// Search order:
/// - WASM targets: `wasm-ld`
/// - Windows/MSVC: VS Build Tools `link.exe`, then PATH
/// - Windows/GNU (MinGW): `gcc`, `cc`
/// - Unix: `cc`, `gcc`, `clang`
///
/// Find clang, used as the link driver when LTO is enabled so the linker
/// can invoke LLVM's LTO plugin to read bitcode object files.
pub fn find_clang_linker(_target: &Target) -> Result<PathBuf, String> {
    for name in &["clang", "clang-19", "clang-18", "clang-17", "clang-16"] {
        if let Some(p) = which(name) {
            return Ok(p);
        }
    }
    Err("could not find clang (required for LTO builds)".to_string())
}

pub fn find_system_linker(target: &Target) -> Result<PathBuf, String> {
    // On Windows/MSVC, try to find the real MSVC link.exe first
    if target.os == Os::Windows && target.env == Env::Msvc {
        if let Some(path) = find_msvc_link_exe(target.arch) {
            return Ok(path);
        }
    }

    let candidates: &[&str] = match (target.arch, target.os, target.env) {
        (Arch::Wasm32, _, _) => &["wasm-ld", "wasm-ld-18", "wasm-ld-17", "wasm-ld-16"],
        (_, Os::Windows, Env::Msvc) => &["link.exe"],
        (_, Os::Windows, _) => &["gcc", "cc"],
        _ => &["cc", "gcc", "clang"],
    };

    for name in candidates {
        if let Some(path) = which(name) {
            // On Windows, verify that a found `link.exe` is actually MSVC's
            // and not Git's /usr/bin/link (Unix hardlink command)
            if name == &"link.exe" {
                let path_str = path.to_string_lossy().to_lowercase();
                if path_str.contains("git")
                    || path_str.contains("usr/bin")
                    || path_str.contains("usr\\bin")
                {
                    continue;
                }
            }
            return Ok(path);
        }
    }

    Err(format!(
        "could not find a linker for target '{}'; searched for: {}",
        target.triple_string(),
        candidates.join(", "),
    ))
}

/// Search for MSVC's link.exe in a Visual Studio 2022 installation.
///
/// Prefers `vswhere.exe` for discovery, then falls back to scanning both
/// `Program Files` and `Program Files (x86)` across the four common
/// editions (Enterprise, Professional, Community, BuildTools).
fn find_msvc_link_exe(arch: Arch) -> Option<PathBuf> {
    let host = if cfg!(target_arch = "x86_64") {
        "Hostx64"
    } else {
        "Hostx86"
    };
    let target_dir = match arch {
        Arch::X86_64 => "x64",
        Arch::Aarch64 => "arm64",
        _ => return None,
    };

    // ---- 1. vswhere.exe ----
    if let Some(vs_install) = vswhere_install_path() {
        let msvc_root = vs_install.join("VC").join("Tools").join("MSVC");
        if let Some(link_exe) = latest_versioned_subdir(&msvc_root, |ver| {
            let p = ver.join("bin").join(host).join(target_dir).join("link.exe");
            if p.is_file() { Some(p) } else { None }
        }) {
            return Some(link_exe);
        }
    }

    // ---- 2. Filesystem probe. ----
    for pf in program_files_roots() {
        for edition in &["Enterprise", "Professional", "Community", "BuildTools"] {
            let vs_dir = pf
                .join("Microsoft Visual Studio")
                .join("2022")
                .join(edition)
                .join("VC")
                .join("Tools")
                .join("MSVC");
            if !vs_dir.is_dir() {
                continue;
            }
            if let Some(link_exe) = latest_versioned_subdir(&vs_dir, |ver| {
                let p = ver.join("bin").join(host).join(target_dir).join("link.exe");
                if p.is_file() { Some(p) } else { None }
            }) {
                return Some(link_exe);
            }
        }
    }

    None
}

/// Search PATH for an executable by name.
fn which(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let extensions = if cfg!(windows) {
        vec![
            "".to_string(),
            ".exe".to_string(),
            ".cmd".to_string(),
            ".bat".to_string(),
        ]
    } else {
        vec!["".to_string()]
    };

    for dir in std::env::split_paths(&path_var) {
        for ext in &extensions {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Extract the command line as a vector of strings for testing/debugging.
pub fn command_to_args(cmd: &Command) -> Vec<String> {
    let mut args = vec![cmd.get_program().to_string_lossy().to_string()];
    args.extend(cmd.get_args().map(|a| a.to_string_lossy().to_string()));
    args
}
