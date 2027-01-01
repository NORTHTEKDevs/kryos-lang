//! `KRYOS_CAP_DUAL_RUN=1`: compare the two capability layers per function.
//!
//! The capability checker (`kryos-capabilities`) is the enforcement source;
//! the capability rows the type checker infers (`kryos check
//! --dump-cap-types`) are the layer a later release may enforce from. Under
//! dual-run every unannotated function the two layers both report is
//! compared, and a row that grants less than the checker needs
//! (`row-narrower`, the dangerous direction for a flip) is an internal
//! compiler error. A row wider than the checker's set is the checker's
//! documented precision, not a disagreement. An annotated function is
//! skipped: the checker reports its declaration, not what its body uses.
//!
//! `KRYOS_CAP_DUAL_RUN_DROP=<fn>` is a test hook: it empties that function's
//! row before the comparison, forcing a disagreement. It does nothing
//! without `KRYOS_CAP_DUAL_RUN=1`.

use kryos_capabilities::{Capability, CapabilityMode, CapabilitySet};
use kryos_errors::Diagnostic;

pub(crate) fn enabled() -> bool {
    std::env::var("KRYOS_CAP_DUAL_RUN").is_ok_and(|v| v == "1")
}

/// Ask the type check that follows to build the row report.
pub(crate) fn prepare() {
    if enabled() {
        kryos_types::request_cap_type_report();
    }
}

/// The leaf capabilities a checker capability stands for: a coarse family
/// needs each of its sub-capabilities.
fn leaves(cap: Capability) -> Vec<Capability> {
    match cap {
        Capability::Net => vec![Capability::NetHttp, Capability::NetTcp],
        Capability::Io => vec![Capability::FsRead, Capability::FsWrite],
        other => vec![other],
    }
}

/// `fn name = {a, b}` lines into (name, row). An open row variable (`?Cn`)
/// grants nothing concrete; `unknown->all` is `all`.
fn parse_rows(report: &[String]) -> Vec<(String, CapabilitySet)> {
    report
        .iter()
        .filter_map(|line| {
            let rest = line.strip_prefix("fn ")?;
            let (name, body) = rest.split_once(" = {")?;
            let mut row = CapabilitySet::empty();
            for token in body.trim_end_matches('}').split(',').map(str::trim) {
                if token == "unknown->all" {
                    row.insert(Capability::All);
                } else if let Some(cap) = Capability::from_str(token) {
                    row.insert(cap);
                }
            }
            Some((name.to_string(), row))
        })
        .collect()
}

fn display(caps: &[Capability]) -> String {
    let mut names: Vec<String> = caps.iter().map(|c| c.to_string()).collect();
    names.sort();
    format!("{{{}}}", names.join(", "))
}

/// The internal compiler error for the first row-narrower function, if any.
/// Call after the module type-checked and the capability check passed.
pub(crate) fn disagreement(module: &kryos_ast::Module) -> Option<Diagnostic> {
    if !enabled() {
        return None;
    }
    let mut rows = parse_rows(&kryos_types::take_cap_type_report());
    if let Ok(drop) = std::env::var("KRYOS_CAP_DUAL_RUN_DROP") {
        for (name, row) in rows.iter_mut() {
            if *name == drop {
                *row = CapabilitySet::empty();
            }
        }
    }
    let checker = kryos_capabilities::effective_capabilities_in_file(module, CapabilityMode::Inferred, 0);
    let mut found: Vec<String> = Vec::new();
    for (name, row) in &rows {
        let Some((_, _, needed)) = checker.iter().find(|(n, annotated, _)| n == name && !annotated) else {
            continue;
        };
        let lost = needed
            .iter()
            .flat_map(|c| leaves(*c))
            .any(|leaf| !row.satisfies_required(&leaf));
        if lost {
            let row_caps: Vec<Capability> = row.iter().copied().collect();
            let needed_caps: Vec<Capability> = needed.iter().copied().collect();
            found.push(format!("fn {name} row={} checker={}", display(&row_caps), display(&needed_caps)));
        }
    }
    let first = found.first()?;
    Some(Diagnostic::error(format!(
        "internal compiler error: capability layers disagree: {first} ({} function(s); \
         a compiler bug, not an error in your program: please report it with the source)",
        found.len()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_parse_with_open_vars_and_unknown() {
        let rows = parse_rows(&["fn a = {?C1, fs:read}".to_string(), "handler H::m = {}".to_string(), "fn b = {unknown->all}".to_string()]);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].1.satisfies_required(&Capability::FsRead));
        assert!(!rows[0].1.satisfies_required(&Capability::FsWrite));
        assert!(rows[1].1.satisfies_required(&Capability::Process));
    }

    #[test]
    fn a_coarse_checker_cap_needs_every_leaf() {
        assert_eq!(leaves(Capability::Io), vec![Capability::FsRead, Capability::FsWrite]);
        assert_eq!(leaves(Capability::Process), vec![Capability::Process]);
    }
}
