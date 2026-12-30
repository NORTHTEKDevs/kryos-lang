//! `kryos check` - type-check without compiling.

use std::path::Path;
use std::time::Duration;

use kryos_driver::CapabilityMode;
use kryos_errors::render_diagnostic;

/// Execute the check command, re-checking every 300ms when the file or a
/// module it imports changes. Loops forever (Ctrl-C to exit).
pub fn execute_watch(
    path: &str,
    skip_ownership: bool,
    cap_mode: CapabilityMode,
    json: bool,
) -> Result<(), String> {
    let p = Path::new(path);
    if !p.exists() {
        return Err(format!("kryos check: '{}' does not exist", path));
    }
    eprintln!(
        "\x1b[1mkryos check --watch\x1b[0m {} (every 300ms; Ctrl-C to exit)",
        p.display()
    );
    eprintln!();
    let mut session = kryos_driver::CompileSession::new();
    super::watch_cmd::poll_loop(p, Duration::from_millis(300), |_| {
        match execute_in(path, skip_ownership, cap_mode, json, Some(&mut session)) {
            Ok(()) => eprintln!("\x1b[32mwatch:\x1b[0m ok"),
            Err(e) => eprintln!("\x1b[31mwatch:\x1b[0m {e}"),
        }
    })
}

/// Execute the check command.
pub fn execute(path: &str, skip_ownership: bool, cap_mode: CapabilityMode) -> Result<(), String> {
    execute_fmt(path, skip_ownership, cap_mode, false)
}

/// Execute the check command in a watch's warm `session`.
pub fn execute_warm(
    path: &str,
    cap_mode: CapabilityMode,
    session: &mut kryos_driver::CompileSession,
) -> Result<(), String> {
    execute_in(path, false, cap_mode, false, Some(session))
}

/// Execute the check command; `json` prints `--message-format=json` lines.
pub fn execute_fmt(
    path: &str,
    skip_ownership: bool,
    cap_mode: CapabilityMode,
    json: bool,
) -> Result<(), String> {
    execute_in(path, skip_ownership, cap_mode, json, None)
}

fn execute_in(
    path: &str,
    skip_ownership: bool,
    cap_mode: CapabilityMode,
    json: bool,
    session: Option<&mut kryos_driver::CompileSession>,
) -> Result<(), String> {
    let p = Path::new(path);

    let (diagnostics, source_map) = if p.is_file() {
        match session {
            Some(s) if !skip_ownership => s.check(p, cap_mode),
            _ => kryos_driver::check_file_with_options_full(p, skip_ownership, cap_mode),
        }
    } else if p.is_dir() {
        let manifest_path = p.join("kryos.toml");
        if !manifest_path.exists() {
            return Err(format!(
                "no kryos.toml found in `{}` — run `kryos pkg init` to create one",
                p.display()
            ));
        }
        kryos_driver::check_project_with_options(p, cap_mode)
    } else {
        return Err(format!("`{}` is not a file or directory", p.display()));
    };

    let mut error_count = 0;
    let mut warning_count = 0;

    // Print at most MAX_SHOWN_DIAGNOSTICS diagnostics (shared with run and
    // build). The COUNT below still reports all of them.
    for (i, diag) in diagnostics.iter().enumerate() {
        if i < super::MAX_SHOWN_DIAGNOSTICS && !json {
            let rendered = render_diagnostic(diag, &source_map);
            eprint!("{rendered}");
        }
        if diag.is_error() {
            error_count += 1;
        } else {
            warning_count += 1;
        }
    }
    if json {
        super::print_json_diagnostics(&diagnostics, &source_map, error_count == 0);
    } else if let Some(note) = super::hidden_diagnostics_note(diagnostics.len()) {
        eprintln!("{note}");
    }

    if error_count > 0 {
        Err(format!(
            "check failed: {error_count} error{}, {warning_count} warning{}",
            if error_count == 1 { "" } else { "s" },
            if warning_count == 1 { "" } else { "s" },
        ))
    } else {
        if warning_count > 0 {
            eprintln!(
                "check passed with {warning_count} warning{}",
                if warning_count == 1 { "" } else { "s" }
            );
        }
        Ok(())
    }
}
