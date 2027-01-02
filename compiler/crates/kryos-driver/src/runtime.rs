//! Runtime library discovery - locates `libkryos_rt.a` / `kryos_rt.lib` for
//! linking into compiled Kryos programs.
//!
//! Search order:
//! 1. `KRYOS_RT_LIB` environment variable (explicit path override)
//! 2. `<exe_dir>/../lib/` (distribution layout: bin/kryos + lib/libkryos_rt.a)
//! 3. `<exe_dir>/` (flat distribution)
//! 4. Cargo `target/{profile}/` relative to the current directory (development)

use std::path::PathBuf;

/// The static library filename for the current target.
fn rt_lib_filename() -> &'static str {
    if cfg!(all(windows, target_env = "msvc")) {
        "kryos_rt.lib"
    } else {
        "libkryos_rt.a"
    }
}

/// Locate the kryos-rt static library.
///
/// Returns `None` if the runtime cannot be found, which means linking will
/// proceed without it (and fail if the program references any runtime symbols).
pub fn find_runtime_lib() -> Option<PathBuf> {
    let name = rt_lib_filename();

    // 1. Explicit override via environment variable.
    if let Ok(path) = std::env::var("KRYOS_RT_LIB") {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Some(p);
        }
    }

    // 2. Distribution layout: <exe_dir>/../lib/<name>
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let dist = exe_dir.join("..").join("lib").join(name);
            if dist.is_file() {
                return Some(dist);
            }

            // 3. Flat layout: <exe_dir>/<name>
            let flat = exe_dir.join(name);
            if flat.is_file() {
                return Some(flat);
            }
        }
    }

    // 4. Cargo target directory (development builds).
    //    Check both debug and release profiles.
    for profile in &["debug", "release"] {
        let candidate = PathBuf::from("target").join(profile).join(name);
        if candidate.is_file() {
            return Some(candidate.canonicalize().unwrap_or(candidate));
        }
    }

    None
}

/// The static library filename for kryos-stdlib-native.
fn stdlib_native_lib_filename() -> &'static str {
    if cfg!(all(windows, target_env = "msvc")) {
        "kryos_stdlib_native.lib"
    } else {
        "libkryos_stdlib_native.a"
    }
}

/// Locate the kryos-stdlib-native static library.
///
/// Uses the same search strategy as `find_runtime_lib`.
pub fn find_stdlib_native_lib() -> Option<PathBuf> {
    let name = stdlib_native_lib_filename();

    // 1. Explicit override via environment variable.
    if let Ok(path) = std::env::var("KRYOS_STDLIB_NATIVE_LIB") {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Some(p);
        }
    }

    // 2. Distribution layout: <exe_dir>/../lib/<name>
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let dist = exe_dir.join("..").join("lib").join(name);
            if dist.is_file() {
                return Some(dist);
            }
            let flat = exe_dir.join(name);
            if flat.is_file() {
                return Some(flat);
            }
        }
    }

    // 3. Cargo target directory (development builds).
    for profile in &["debug", "release"] {
        let candidate = PathBuf::from("target").join(profile).join(name);
        if candidate.is_file() {
            return Some(candidate.canonicalize().unwrap_or(candidate));
        }
    }

    None
}

/// Which C runtime a Windows MSVC program links (`KRYOS_CRT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrtMode {
    /// The DLL CRT (/MD), as in 1.5.0. Unset, empty or `dynamic`.
    Dynamic,
    /// The static CRT (/MT): the program imports no C runtime DLL. `static`.
    Static,
}

/// `KRYOS_CRT`'s value as a mode; any other value is an error, not a guess.
pub fn parse_crt(value: Option<&str>) -> Result<CrtMode, String> {
    match value {
        None | Some("") | Some("dynamic") => Ok(CrtMode::Dynamic),
        Some("static") => Ok(CrtMode::Static),
        Some(other) => Err(format!("KRYOS_CRT must be `static` or `dynamic`, got `{other}`")),
    }
}

/// The mode the environment asks for.
pub fn crt_mode() -> Result<CrtMode, String> {
    parse_crt(std::env::var("KRYOS_CRT").ok().as_deref())
}

/// Where the `+crt-static` builds of the runtime libraries live: the
/// distribution's `lib/crt-static/`, then a development build made with
/// `CARGO_TARGET_DIR=target/crt-static --target x86_64-pc-windows-msvc`.
/// Only these: a /MD library never stands in for a /MT one.
pub fn static_crt_dirs() -> Vec<PathBuf> {
    let Some(exe_dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from)) else {
        return Vec::new();
    };
    let up = exe_dir.join("..");
    vec![
        up.join("lib").join("crt-static"),
        exe_dir.join("crt-static"),
        up.join("crt-static").join("x86_64-pc-windows-msvc").join("release"),
    ]
}

/// The first of `dirs` that holds BOTH runtime libraries (so the two always
/// come from one build), or an error naming the libraries and every
/// directory searched.
pub fn static_crt_libs_in(dirs: &[PathBuf]) -> Result<(PathBuf, PathBuf), String> {
    let (rt, native) = (rt_lib_filename(), stdlib_native_lib_filename());
    for dir in dirs {
        let (r, n) = (dir.join(rt), dir.join(native));
        if r.is_file() && n.is_file() {
            return Ok((r, n));
        }
    }
    let searched: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
    Err(format!(
        "KRYOS_CRT=static needs {rt} and {native} built with `-C target-feature=+crt-static`; \
         not found in: {}",
        if searched.is_empty() { "(no directory)".to_string() } else { searched.join(", ") }
    ))
}

/// Return the system libraries required when linking the Rust-based runtime
/// staticlib on the given target.
///
/// Rust's standard library (embedded in the staticlib) depends on OS-specific
/// system libraries. These must be passed to the linker as `-l` flags.
pub fn system_libs(target: &kryos_linker::Target) -> (Vec<String>, Vec<String>) {
    use kryos_linker::{Env, Os};

    match (target.os, target.env) {
        (Os::Windows, Env::Msvc) => (
            vec![
                "ntdll".into(),
                "userenv".into(),
                "ws2_32".into(),
                "dbghelp".into(),
                "user32".into(),
                "bcrypt".into(),
                "advapi32".into(),
                // Rust >= 1.100 std parks threads with WaitOnAddress /
                // WakeByAddress*, exported by synchronization.lib.
                "synchronization".into(),
            ],
            vec![],
        ),
        (Os::Windows, _) => (
            vec![
                // MinGW / GNU
                "ntdll".into(),
                "userenv".into(),
                "ws2_32".into(),
                "dbghelp".into(),
                "user32".into(),
                "bcrypt".into(),
                "advapi32".into(),
                // Rust >= 1.100 std parks threads with WaitOnAddress /
                // WakeByAddress*, exported by synchronization.lib.
                "synchronization".into(),
                "gcc".into(),
                "pthread".into(),
            ],
            vec![],
        ),
        (Os::Linux, _) => (
            vec!["pthread".into(), "dl".into(), "m".into(), "ssl".into(), "crypto".into()],
            vec![],
        ),
        // ring/rustls are self-contained; the OpenSSL libs macOS lacked were
        // never needed here. native-tls (postgres) needs the two frameworks;
        // Rust std needs iconv/z/resolv on Darwin.
        (Os::MacOS, _) => (
            vec![
                "System".into(),
                "pthread".into(),
                "iconv".into(),
                "z".into(),
                "resolv".into(),
            ],
            vec![
                "Security".into(),
                "CoreFoundation".into(),
                // whoami (pulled in transitively) calls
                // SCDynamicStoreCopyComputerName -> SystemConfiguration.
                "SystemConfiguration".into(),
            ],
        ),
        _ => (vec![], vec![]),
    }
}

#[cfg(test)]
mod crt_tests {
    use super::{parse_crt, static_crt_libs_in, CrtMode};
    use std::path::PathBuf;

    #[test]
    fn crt_values() {
        assert_eq!(parse_crt(None), Ok(CrtMode::Dynamic));
        assert_eq!(parse_crt(Some("")), Ok(CrtMode::Dynamic));
        assert_eq!(parse_crt(Some("dynamic")), Ok(CrtMode::Dynamic));
        assert_eq!(parse_crt(Some("static")), Ok(CrtMode::Static));
        for bad in ["Static", "mt", "1", " static"] {
            let e = parse_crt(Some(bad)).unwrap_err();
            assert!(e.contains("KRYOS_CRT") && e.contains(bad), "{e}");
        }
    }

    #[test]
    fn static_libs_come_from_one_directory() {
        let root = std::env::temp_dir().join(format!("kryos_crt_test_{}", std::process::id()));
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        // `a` has only the stdlib library, `b` has both: `b` wins.
        std::fs::write(a.join(super::stdlib_native_lib_filename()), b"x").unwrap();
        std::fs::write(b.join(super::stdlib_native_lib_filename()), b"x").unwrap();
        std::fs::write(b.join(super::rt_lib_filename()), b"x").unwrap();
        let (rt, native) = static_crt_libs_in(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(rt, b.join(super::rt_lib_filename()));
        assert_eq!(native, b.join(super::stdlib_native_lib_filename()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_static_libs_fail_naming_them() {
        let nowhere = PathBuf::from("no/such/crt-static/dir");
        let e = static_crt_libs_in(&[nowhere]).unwrap_err();
        assert!(e.contains("KRYOS_CRT=static"), "{e}");
        assert!(e.contains(super::rt_lib_filename()) && e.contains(super::stdlib_native_lib_filename()), "{e}");
        assert!(e.contains("no/such/crt-static/dir"), "{e}");
    }
}

#[cfg(test)]
mod system_libs_tests {
    use super::system_libs;
    use kryos_linker::{Arch, Env, Os, Target};

    /// Rust >= 1.100 std calls WaitOnAddress / WakeByAddress*, which live in
    /// synchronization.lib; a Windows link line without it fails LNK2019 for
    /// every AOT program (CI-WIN-1).
    #[test]
    fn windows_link_line_has_synchronization() {
        for env in [Env::Msvc, Env::Gnu] {
            let target = Target { arch: Arch::X86_64, os: Os::Windows, env };
            let (libs, _) = system_libs(&target);
            assert!(
                libs.iter().any(|l| l == "synchronization"),
                "{env:?}: {libs:?}"
            );
        }
    }
}
