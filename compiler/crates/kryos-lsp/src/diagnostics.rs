//! LSP diagnostics - converts Kryos compiler diagnostics to LSP format.

use kryos_errors::{Diagnostic, Level, SourceMap};
use serde_json::Value;

/// Convert a Kryos Diagnostic to an LSP diagnostic JSON object.
pub fn to_lsp_diagnostic(diag: &Diagnostic, source_map: &SourceMap) -> Option<Value> {
    let label = diag.labels.first()?;
    let _file = source_map.get_file(label.span.file_id)?;
    let (start_line, start_col) =
        source_map.offset_to_line_col(label.span.file_id, label.span.start);
    let (end_line, end_col) = source_map.offset_to_line_col(label.span.file_id, label.span.end);

    let severity = match diag.level {
        Level::Error => 1,
        Level::Warning => 2,
        Level::Info => 3,
        Level::Help => 4,
    };

    let mut result = serde_json::json!({
        "range": {
            "start": { "line": start_line - 1, "character": start_col - 1 },
            "end": { "line": end_line - 1, "character": end_col - 1 },
        },
        "severity": severity,
        "source": "kryos",
        "message": diag.message,
    });

    if let Some(ref code) = diag.code {
        result["code"] = Value::String(code.clone());
    }

    // Add related information from additional labels
    if diag.labels.len() > 1 {
        let related: Vec<Value> = diag.labels[1..]
            .iter()
            .filter_map(|label| {
                let f = source_map.get_file(label.span.file_id)?;
                let (sl, sc) = source_map.offset_to_line_col(label.span.file_id, label.span.start);
                let (el, ec) = source_map.offset_to_line_col(label.span.file_id, label.span.end);
                Some(serde_json::json!({
                    "location": {
                        "uri": format!("file:///{}", f.name.replace('\\', "/")),
                        "range": {
                            "start": { "line": sl - 1, "character": sc - 1 },
                            "end": { "line": el - 1, "character": ec - 1 },
                        }
                    },
                    "message": label.message,
                }))
            })
            .collect();

        if !related.is_empty() {
            result["relatedInformation"] = Value::Array(related);
        }
    }

    Some(result)
}

/// Build a publishDiagnostics notification for a file.
pub fn publish_diagnostics(uri: &str, diagnostics: Vec<Value>) -> Value {
    crate::protocol::make_notification(
        "textDocument/publishDiagnostics",
        serde_json::json!({
            "uri": uri,
            "diagnostics": diagnostics,
        }),
    )
}

/// Run the compiler pipeline on source text and return LSP diagnostics
/// (a one-off check; the server keeps a warm session, see [`check_document`]).
pub fn check_source(source: &str, file_uri: &str) -> (Vec<Value>, kryos_errors::SourceMap) {
    check_document(&mut kryos_driver::CompileSession::new(), source, file_uri)
}

/// Check `source` as the text of the document at `file_uri` exactly as
/// `kryos check` checks that file: imports resolve relative to it, and the
/// type, ownership, capability (default `inferred` mode) and dependency
/// ceiling passes all run. Imported modules are reused from `session` while
/// their text is unchanged.
pub fn check_document(
    session: &mut kryos_driver::CompileSession,
    source: &str,
    file_uri: &str,
) -> (Vec<Value>, kryos_errors::SourceMap) {
    let path = crate::goto_def::parse_uri_to_path(file_uri)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default().join("untitled.kry"));
    let (mut all_diags, source_map) = session.check_text(source, &path, kryos_driver::CapabilityMode::Inferred);

    // Surface functions that --strict-capabilities would reject (unannotated
    // functions that use capability-gated builtins) as warnings. The buffer
    // is file 0 of the session's source map, as here.
    let tokens = kryos_lexer::Lexer::new(source, 0).tokenize();
    if let (Some(module), _) = kryos_parser::parse_with_diagnostics(tokens) {
        all_diags.extend(crate::cap_surface::strict_mode_warnings(&module));
    }

    let lsp_diags: Vec<Value> = all_diags
        .iter()
        .filter_map(|d| to_lsp_diagnostic(d, &source_map))
        .collect();

    (lsp_diags, source_map)
}
