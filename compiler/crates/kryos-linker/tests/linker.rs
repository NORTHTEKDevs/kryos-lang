//! Integration tests for kryos-linker.

use kryos_linker::{
    build_command, command_to_args, find_system_linker, Arch, Env, LinkError, LinkType,
    LinkerConfig, Os, Target,
};
use std::path::PathBuf;

// ─── Target::host() ────────────────────────────────────────────────

#[test]
fn host_target_is_valid() {
    let host = Target::host();
    // Host must have a recognized arch
    assert!(
        matches!(host.arch, Arch::X86_64 | Arch::Aarch64 | Arch::Wasm32),
        "host arch should be recognized: {:?}",
        host.arch,
    );
    // Host must have a recognized OS
    assert!(
        matches!(
            host.os,
            Os::Linux | Os::Windows | Os::MacOS | Os::Wasi | Os::Unknown
        ),
        "host OS should be recognized: {:?}",
        host.os,
    );
    // Triple string should be non-empty
    let triple = host.triple_string();
    assert!(!triple.is_empty());
    assert!(triple.contains('-'));
}

// ─── Target::from_triple() parsing ─────────────────────────────────

#[test]
fn parse_x86_64_linux_gnu() {
    let t = Target::from_triple("x86_64-unknown-linux-gnu").unwrap();
    assert_eq!(t.arch, Arch::X86_64);
    assert_eq!(t.os, Os::Linux);
    assert_eq!(t.env, Env::Gnu);
}

#[test]
fn parse_aarch64_apple_darwin() {
    let t = Target::from_triple("aarch64-apple-darwin").unwrap();
    assert_eq!(t.arch, Arch::Aarch64);
    assert_eq!(t.os, Os::MacOS);
    assert_eq!(t.env, Env::None);
}

#[test]
fn parse_x86_64_windows_msvc() {
    let t = Target::from_triple("x86_64-pc-windows-msvc").unwrap();
    assert_eq!(t.arch, Arch::X86_64);
    assert_eq!(t.os, Os::Windows);
    assert_eq!(t.env, Env::Msvc);
}

#[test]
fn parse_wasm32_unknown_unknown() {
    let t = Target::from_triple("wasm32-unknown-unknown").unwrap();
    assert_eq!(t.arch, Arch::Wasm32);
    assert_eq!(t.os, Os::Unknown);
    assert_eq!(t.env, Env::None);
}

#[test]
fn parse_x86_64_linux_musl() {
    let t = Target::from_triple("x86_64-unknown-linux-musl").unwrap();
    assert_eq!(t.arch, Arch::X86_64);
    assert_eq!(t.os, Os::Linux);
    assert_eq!(t.env, Env::Musl);
}

#[test]
fn parse_wasm32_wasi() {
    let t = Target::from_triple("wasm32-wasi").unwrap();
    assert_eq!(t.arch, Arch::Wasm32);
    assert_eq!(t.os, Os::Wasi);
    assert_eq!(t.env, Env::None);
}

// ─── Invalid triples ───────────────────────────────────────────────

#[test]
fn invalid_triple_single_component() {
    let err = Target::from_triple("x86_64");
    assert!(err.is_err());
    assert!(err.unwrap_err().contains("too few components"));
}

#[test]
fn invalid_triple_bad_arch() {
    let err = Target::from_triple("mips64-unknown-linux-gnu");
    assert!(err.is_err());
    assert!(err.unwrap_err().contains("unsupported architecture"));
}

#[test]
fn invalid_triple_too_many_parts() {
    let err = Target::from_triple("x86_64-unknown-linux-gnu-extra");
    assert!(err.is_err());
    assert!(err.unwrap_err().contains("too many components"));
}

// ─── Triple roundtrip ──────────────────────────────────────────────

#[test]
fn triple_roundtrip_linux_gnu() {
    let original = "x86_64-unknown-linux-gnu";
    let t = Target::from_triple(original).unwrap();
    assert_eq!(t.triple_string(), original);
}

#[test]
fn triple_roundtrip_macos() {
    let original = "aarch64-apple-darwin";
    let t = Target::from_triple(original).unwrap();
    assert_eq!(t.triple_string(), original);
}

#[test]
fn triple_roundtrip_windows_msvc() {
    let original = "x86_64-pc-windows-msvc";
    let t = Target::from_triple(original).unwrap();
    assert_eq!(t.triple_string(), original);
}

#[test]
fn triple_roundtrip_wasm_unknown() {
    let t = Target::from_triple("wasm32-unknown-unknown").unwrap();
    assert_eq!(t.triple_string(), "wasm32-unknown-unknown");
}

// ─── is_wasm() ─────────────────────────────────────────────────────

#[test]
fn is_wasm_true_for_wasm32() {
    let t = Target::from_triple("wasm32-unknown-unknown").unwrap();
    assert!(t.is_wasm());
}

#[test]
fn is_wasm_false_for_x86_64() {
    let t = Target::from_triple("x86_64-unknown-linux-gnu").unwrap();
    assert!(!t.is_wasm());
}

#[test]
fn is_wasm_false_for_aarch64() {
    let t = Target::from_triple("aarch64-apple-darwin").unwrap();
    assert!(!t.is_wasm());
}

// ─── LinkerConfig command construction ─────────────────────────────

fn make_test_config(target: Target, link_type: LinkType) -> LinkerConfig {
    LinkerConfig {
        target,
        object_files: vec![PathBuf::from("main.o"), PathBuf::from("utils.o")],
        runtime_lib: Some(PathBuf::from("libkryos_rt.a")),
        stdlib_native: Some(PathBuf::from("libkryos_stdlib_native.a")),
        output: PathBuf::from("output_binary"),
        link_type,
        extra_libs: vec!["m".to_string(), "pthread".to_string()],
        extra_lib_dirs: vec![PathBuf::from("/usr/local/lib")],
        extra_frameworks: vec![],
        lto: false,
        debug_info: false,
        static_crt: false,
    }
}

#[test]
fn unix_dynamic_command_line() {
    let target = Target {
        arch: Arch::X86_64,
        os: Os::Linux,
        env: Env::Gnu,
    };
    let config = make_test_config(target.clone(), LinkType::Dynamic);
    let linker_path = PathBuf::from("/usr/bin/cc");
    let cmd = build_command(&linker_path, &config);
    let args = command_to_args(&cmd);

    // Should contain: cc -o output_binary main.o utils.o libs... -L... -l...
    assert!(args[0].contains("cc"));
    assert!(args.contains(&"-o".to_string()));
    assert!(args.contains(&"output_binary".to_string()));
    assert!(args.contains(&"main.o".to_string()));
    assert!(args.contains(&"utils.o".to_string()));
    // stdlib_native is a staticlib that bundles a full copy of kryos-rt's
    // compiled objects (including every #[no_mangle] extern "C" runtime
    // symbol), so when both are configured only stdlib_native should be
    // emitted -- passing both defines every shared runtime symbol twice
    // and MSVC's link.exe rejects that as LNK2005. See push_runtime_libs.
    assert!(!args.contains(&"libkryos_rt.a".to_string()));
    assert!(args.contains(&"libkryos_stdlib_native.a".to_string()));
    assert!(args.contains(&"-lm".to_string()));
    assert!(args.contains(&"-lpthread".to_string()));
    // Dynamic should NOT have -static
    assert!(!args.contains(&"-static".to_string()));
}

#[test]
fn unix_static_command_line() {
    let target = Target {
        arch: Arch::X86_64,
        os: Os::Linux,
        env: Env::Gnu,
    };
    let config = make_test_config(target, LinkType::Static);
    let linker_path = PathBuf::from("/usr/bin/cc");
    let cmd = build_command(&linker_path, &config);
    let args = command_to_args(&cmd);

    assert!(args.contains(&"-static".to_string()));
}

#[test]
fn unix_shared_lib_command_line() {
    let target = Target {
        arch: Arch::X86_64,
        os: Os::Linux,
        env: Env::Gnu,
    };
    let config = make_test_config(target, LinkType::SharedLib);
    let linker_path = PathBuf::from("/usr/bin/cc");
    let cmd = build_command(&linker_path, &config);
    let args = command_to_args(&cmd);

    assert!(args.contains(&"-shared".to_string()));
}

#[test]
fn msvc_command_line() {
    let target = Target {
        arch: Arch::X86_64,
        os: Os::Windows,
        env: Env::Msvc,
    };
    let config = make_test_config(target, LinkType::Dynamic);
    let linker_path = PathBuf::from("link.exe");
    let cmd = build_command(&linker_path, &config);
    let args = command_to_args(&cmd);

    assert!(args[0].contains("link.exe"));
    assert!(args.iter().any(|a| a.starts_with("/OUT:")));
    // Object paths are absolute on MSVC (link.exe runs in its own directory).
    assert!(args.iter().any(|a| a.ends_with("main.o")));
    assert!(args.iter().any(|a| a.ends_with("utils.o")));
    assert!(args.iter().any(|a| a.starts_with("/LIBPATH:")));
    assert!(args.contains(&"m.lib".to_string()));
    assert!(args.contains(&"pthread.lib".to_string()));
}

fn msvc_args(static_crt: bool) -> Vec<String> {
    let target = Target {
        arch: Arch::X86_64,
        os: Os::Windows,
        env: Env::Msvc,
    };
    let mut config = make_test_config(target, LinkType::Dynamic);
    config.static_crt = static_crt;
    command_to_args(&build_command(&PathBuf::from("link.exe"), &config))
}

/// 1.5.1 KRYOS_CRT=static: the C runtime is linked in (/MT libraries) and the
/// DLL CRT import libraries are kept off the line, so the exe imports no
/// vcruntime / ucrtbase / api-ms-win-crt DLL.
#[test]
fn msvc_static_crt_links_the_static_libraries() {
    let args = msvc_args(true);
    for lib in ["libcmt.lib", "libvcruntime.lib", "libucrt.lib"] {
        assert!(args.contains(&lib.to_string()), "{lib} missing: {args:?}");
    }
    for lib in ["msvcrt.lib", "vcruntime.lib", "ucrt.lib"] {
        assert!(!args.contains(&lib.to_string()), "{lib} present: {args:?}");
        assert!(args.contains(&format!("/NODEFAULTLIB:{lib}")), "/NODEFAULTLIB:{lib} missing: {args:?}");
    }
    assert!(!args.contains(&"/NODEFAULTLIB:libcmt.lib".to_string()), "{args:?}");
}

/// The default (no KRYOS_CRT) is the 1.5.0 DLL CRT line, unchanged.
#[test]
fn msvc_default_crt_is_the_dll_crt() {
    let args = msvc_args(false);
    for lib in ["/NODEFAULTLIB:libcmt.lib", "msvcrt.lib", "vcruntime.lib", "ucrt.lib"] {
        assert!(args.contains(&lib.to_string()), "{lib} missing: {args:?}");
    }
    for lib in ["libcmt.lib", "libvcruntime.lib", "libucrt.lib"] {
        assert!(!args.contains(&lib.to_string()), "{lib} present: {args:?}");
    }
}

#[test]
fn msvc_shared_lib_command_line() {
    let target = Target {
        arch: Arch::X86_64,
        os: Os::Windows,
        env: Env::Msvc,
    };
    let config = make_test_config(target, LinkType::SharedLib);
    let linker_path = PathBuf::from("link.exe");
    let cmd = build_command(&linker_path, &config);
    let args = command_to_args(&cmd);

    assert!(args.contains(&"/DLL".to_string()));
}

/// /DEBUG must NOT be on the link.exe command line for a release build
/// (debug_info: false). Emitting /DEBUG produces a .pdb sidecar even
/// for stripped binaries, which is wasted bytes and a confusing
/// debugging signal in CI artifacts.
#[test]
fn msvc_no_debug_flag_in_release() {
    let target = Target {
        arch: Arch::X86_64,
        os: Os::Windows,
        env: Env::Msvc,
    };
    let config = make_test_config(target, LinkType::Dynamic);
    assert!(!config.debug_info, "test fixture should be release");
    let linker_path = PathBuf::from("link.exe");
    let cmd = build_command(&linker_path, &config);
    let args = command_to_args(&cmd);

    assert!(!args.contains(&"/DEBUG".to_string()));
}

/// /DEBUG MUST be on the link.exe command line for a debug build
/// (debug_info: true). Without it, link.exe ignores the CodeView
/// records in .debug$S/.debug$T COFF sections and no .pdb is produced.
#[test]
fn msvc_debug_flag_when_debug_info_enabled() {
    let target = Target {
        arch: Arch::X86_64,
        os: Os::Windows,
        env: Env::Msvc,
    };
    let mut config = make_test_config(target, LinkType::Dynamic);
    config.debug_info = true;
    let linker_path = PathBuf::from("link.exe");
    let cmd = build_command(&linker_path, &config);
    let args = command_to_args(&cmd);

    assert!(args.contains(&"/DEBUG".to_string()));
}

#[test]
fn wasm_command_line() {
    let target = Target {
        arch: Arch::Wasm32,
        os: Os::Unknown,
        env: Env::None,
    };
    let config = make_test_config(target, LinkType::Dynamic);
    let linker_path = PathBuf::from("wasm-ld");
    let cmd = build_command(&linker_path, &config);
    let args = command_to_args(&cmd);

    assert!(args[0].contains("wasm-ld"));
    assert!(args.contains(&"-o".to_string()));
    assert!(args.contains(&"--no-entry".to_string()));
    assert!(args.contains(&"--export-dynamic".to_string()));
    assert!(args.contains(&"main.o".to_string()));
}

#[test]
fn command_without_optional_libs() {
    let target = Target {
        arch: Arch::X86_64,
        os: Os::Linux,
        env: Env::Gnu,
    };
    let config = LinkerConfig {
        target,
        object_files: vec![PathBuf::from("main.o")],
        runtime_lib: None,
        stdlib_native: None,
        output: PathBuf::from("a.out"),
        link_type: LinkType::Dynamic,
        extra_libs: vec![],
        extra_lib_dirs: vec![],
        extra_frameworks: vec![],
        lto: false,
        debug_info: false,
        static_crt: false,
    };
    let linker_path = PathBuf::from("cc");
    let cmd = build_command(&linker_path, &config);
    let args = command_to_args(&cmd);

    // Should just be: cc -o a.out main.o
    assert_eq!(args.len(), 4);
    assert_eq!(args[1], "-o");
    assert_eq!(args[2], "a.out");
    assert_eq!(args[3], "main.o");
}

// ─── runtime_lib / stdlib_native duplicate-symbol regression ──────

#[test]
fn stdlib_native_wins_when_both_present_unix() {
    // Regression test: kryos_stdlib_native.lib bundles a full copy of
    // kryos-rt's compiled objects (staticlib depending on staticlib), so
    // passing both libs on the link line duplicate-defines every shared
    // runtime symbol (LNK2005 on MSVC). Only stdlib_native should ever be
    // emitted when both are configured.
    let target = Target {
        arch: Arch::X86_64,
        os: Os::Linux,
        env: Env::Gnu,
    };
    let config = make_test_config(target, LinkType::Dynamic);
    let linker_path = PathBuf::from("/usr/bin/cc");
    let cmd = build_command(&linker_path, &config);
    let args = command_to_args(&cmd);

    assert!(!args.contains(&"libkryos_rt.a".to_string()));
    assert!(args.contains(&"libkryos_stdlib_native.a".to_string()));
}

#[test]
fn runtime_lib_used_when_stdlib_native_absent() {
    // When stdlib_native isn't available (e.g. minimal build), runtime_lib
    // must still be linked -- the fallback must not silently drop it.
    let target = Target {
        arch: Arch::X86_64,
        os: Os::Linux,
        env: Env::Gnu,
    };
    let mut config = make_test_config(target, LinkType::Dynamic);
    config.stdlib_native = None;
    let linker_path = PathBuf::from("/usr/bin/cc");
    let cmd = build_command(&linker_path, &config);
    let args = command_to_args(&cmd);

    assert!(args.contains(&"libkryos_rt.a".to_string()));
    assert!(!args.contains(&"libkryos_stdlib_native.a".to_string()));
}

#[test]
fn stdlib_native_wins_when_both_present_msvc() {
    let target = Target {
        arch: Arch::X86_64,
        os: Os::Windows,
        env: Env::Msvc,
    };
    let config = make_test_config(target, LinkType::Dynamic);
    let linker_path = PathBuf::from("link.exe");
    let cmd = build_command(&linker_path, &config);
    let args = command_to_args(&cmd);

    assert!(!args.iter().any(|a| a.ends_with("libkryos_rt.a")));
    assert!(args.iter().any(|a| a.ends_with("libkryos_stdlib_native.a")));
}

// ─── find_system_linker ────────────────────────────────────────────

#[test]
fn find_system_linker_on_current_host() {
    let host = Target::host();
    // On any CI or development machine, there should be at least one linker
    // available. This test verifies the search logic works end-to-end.
    match find_system_linker(&host) {
        Ok(path) => {
            assert!(!path.to_string_lossy().is_empty());
        }
        Err(msg) => {
            // On minimal systems without a C toolchain, this is acceptable
            eprintln!("note: no linker found for host target (this is OK in minimal envs): {msg}");
        }
    }
}

// ─── LinkError display ─────────────────────────────────────────────

#[test]
fn link_error_display_no_object_files() {
    let err = LinkError::NoObjectFiles;
    let msg = format!("{err}");
    assert!(msg.contains("no object files"));
}

// ─── link.exe current directory ────────────────────────────────────

/// link.exe looks for a bare library name (`kernel32.lib`, `msvcrt.lib`) in
/// its current directory first, so a library planted in the directory the
/// user builds from replaced the system one (1.5.0 and 1.5.1). The link
/// runs in link.exe's own directory, with every path of ours absolute.
#[test]
fn msvc_link_runs_outside_the_user_cwd_with_absolute_paths() {
    let bin = std::env::temp_dir().join("kryos-msvc-bin");
    let linker = bin.join("link.exe");
    let config = LinkerConfig {
        target: Target::from_triple("x86_64-pc-windows-msvc").unwrap(),
        object_files: vec![PathBuf::from("main.obj")],
        runtime_lib: Some(PathBuf::from("rt/kryos_rt.lib")),
        output: PathBuf::from("out/hello.exe"),
        extra_lib_dirs: vec![PathBuf::from("libs")],
        ..LinkerConfig::default()
    };
    let cmd = build_command(&linker, &config);
    assert_eq!(cmd.get_current_dir(), Some(bin.as_path()), "link.exe must not run in the user's cwd");
    let args = command_to_args(&cmd);
    let path_of = |needle: &str, prefix: &str| -> String {
        args.iter()
            .find(|a| a.starts_with(prefix) && a.replace('\\', "/").ends_with(needle))
            .unwrap_or_else(|| panic!("no {prefix}..{needle} in {args:?}"))[prefix.len()..]
            .to_string()
    };
    for (needle, prefix) in [("main.obj", ""), ("rt/kryos_rt.lib", ""), ("out/hello.exe", "/OUT:"), ("libs", "/LIBPATH:")] {
        let p = path_of(needle, prefix);
        assert!(std::path::Path::new(&p).is_absolute(), "{needle} passed relative: {p}");
    }
}

#[test]
fn link_error_display_linker_not_found() {
    let err = LinkError::LinkerNotFound("no cc on PATH".to_string());
    let msg = format!("{err}");
    assert!(msg.contains("linker not found"));
    assert!(msg.contains("no cc on PATH"));
}
