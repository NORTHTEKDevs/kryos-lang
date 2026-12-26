//! LSP diagnostics — converts Kryos compiler diagnostics to LSP format.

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

/// Run the compiler pipeline on source text and return LSP diagnostics.
pub fn check_source(source: &str, file_uri: &str) -> (Vec<Value>, kryos_errors::SourceMap) {
    let mut source_map = kryos_errors::SourceMap::default();
    let file_id = source_map.add_file(file_uri.to_string(), source.to_string());

    let tokens = kryos_lexer::Lexer::new(source, file_id).tokenize();

    // parse_with_diagnostics keeps parser warnings (W0001) that `parse` drops
    // on success, so they reach publishDiagnostics.
    let (parsed_module, parse_diags) = kryos_parser::parse_with_diagnostics(tokens);
    let mut module = match parsed_module {
        Some(module) => module,
        None => {
            let lsp_diags: Vec<Value> = parse_diags
                .iter()
                .filter_map(|d| to_lsp_diagnostic(d, &source_map))
                .collect();
            return (lsp_diags, source_map);
        }
    };

    // Run type checking, then ownership and capability analysis, so the LSP
    // surfaces the same diagnostics as the full driver pipeline (previously it
    // reported only type errors, hiding moved-value and capability problems).
    let mut all_diags = parse_diags;
    // The elaborating entry point rewrites the builtin method calls it accepts
    // into the ordinary calls they mean, so the ownership and capability passes
    // below judge exactly what the driver pipeline does.
    let receivers = kryos_types::type_check_elaborated_receivers(&mut module);
    all_diags.extend(receivers.0);
    let receivers = receivers.3;
    all_diags.extend(kryos_ownership::analyze_ownership(&module).errors);
    all_diags.extend(kryos_types::check_capabilities_qualified(
        &module,
        &receivers,
        kryos_capabilities::CapabilityMode::Permissive,
    ));
    // Surface functions that --strict-capabilities would reject (unannotated
    // functions that use capability-gated builtins) as warnings.
    all_diags.extend(crate::cap_surface::strict_mode_warnings(&module));

    let lsp_diags: Vec<Value> = all_diags
        .iter()
        .filter_map(|d| to_lsp_diagnostic(d, &source_map))
        .collect();

    (lsp_diags, source_map)
}
