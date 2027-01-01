//! Command implementations for the `kryos` CLI.

pub mod audit_cmd;
pub mod bench_cmd;
pub mod manifest_cmd;
pub mod manifest_diff;
pub mod bindgen;
pub mod build;
pub mod changelog_cmd;
pub mod cheat_cmd;
pub mod check;
pub mod clean_cmd;
pub mod config_cmd;
pub mod coverage_cmd;
pub mod diff_cmd;
pub mod doc_serve_cmd;
pub mod doctor_cmd;
pub mod eval_cmd;
pub mod info_cmd;
pub mod lint_cmd;
pub mod new_cmd;
pub mod pack_cmd;
pub mod profile_cmd;
pub mod trace_cmd;
pub mod tree_cmd;
pub mod watch_cmd;
pub mod dap;
pub mod doc;
pub mod explain;
pub mod fmt;
pub mod caps_badge;
pub mod lsp;
pub mod pkg;
pub mod repl;
pub mod run;
pub mod test_cmd;
pub mod verify;
pub mod version;
pub mod welcome_cmd;
pub mod workspace_cmd;

/// Most diagnostics `check`, `run` and `build` print. A cascade after one real
/// error can run to tens of thousands of lines (an abandoned deep parse
/// emitted 24,873 identical follow-on errors, 5.9 MB under `run`); nobody
/// reads past the first few. Error and warning COUNTS still cover all of them.
pub const MAX_SHOWN_DIAGNOSTICS: usize = 100;

/// The trailing line that tells the user how many diagnostics were not
/// printed, or `None` when everything was shown.
pub fn hidden_diagnostics_note(total: usize) -> Option<String> {
    let hidden = total.saturating_sub(MAX_SHOWN_DIAGNOSTICS);
    if hidden == 0 {
        return None;
    }
    Some(format!(
        "... {hidden} more diagnostic{} not shown",
        if hidden == 1 { "" } else { "s" }
    ))
}

/// `--message-format` / `--json` resolved to "emit JSON". An unknown format
/// exits 2 rather than silently falling back to human output.
pub fn json_requested(message_format: &str, json: bool) -> bool {
    let on = match message_format {
        "json" => true,
        "human" => json,
        other => {
            eprintln!("error: unknown --message-format `{other}` (expected human | json)");
            std::process::exit(2);
        }
    };
    JSON_MODE.store(on, std::sync::atomic::Ordering::Relaxed);
    on
}

/// This process was asked for JSON diagnostics.
static JSON_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The JSON summary line has been printed.
static JSON_SUMMARY_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// In JSON mode, when the command failed before printing its summary, print
/// the failure as a diagnostic (no code, no span) and the summary.
pub fn finish_json_stream_with_error(message: &str) {
    use std::sync::atomic::Ordering;
    if JSON_MODE.load(Ordering::Relaxed) && !JSON_SUMMARY_DONE.load(Ordering::Relaxed) {
        let d = kryos_errors::Diagnostic::error(message);
        print_json_diagnostics(&[d], &kryos_errors::SourceMap::default(), false);
    }
}

/// Print diagnostics as `--message-format=json` lines on stdout (at most
/// MAX_SHOWN_DIAGNOSTICS), then the summary line. The summary's error and
/// warning counts cover every diagnostic, shown or not.
pub fn print_json_diagnostics(
    diags: &[kryos_errors::Diagnostic],
    sm: &kryos_errors::SourceMap,
    success: bool,
) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let shown = diags.len().min(MAX_SHOWN_DIAGNOSTICS);
    for d in &diags[..shown] {
        let _ = writeln!(out, "{}", kryos_errors::diagnostic_json(d, sm));
    }
    let errors = diags.iter().filter(|d| d.is_error()).count();
    let summary = kryos_errors::summary_json(success, errors, diags.len() - errors, shown);
    let _ = writeln!(out, "{summary}");
    let _ = out.flush();
    JSON_SUMMARY_DONE.store(true, std::sync::atomic::Ordering::Relaxed);
}
