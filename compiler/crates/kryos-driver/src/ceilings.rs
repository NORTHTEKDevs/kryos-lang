//! v1.5 P4: dependency capability ceilings (`[dependencies.caps]` in the
//! project's kryos.toml), applied to the merged module of every compile and
//! check that starts from a file.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use kryos_capabilities::{Capability, CapabilitySet, DepCeiling};
use kryos_errors::Diagnostic;
use kryos_types::MethodReceivers;

/// The nearest `kryos.toml` in the entry file's directory or above it.
fn find_manifest(entry: &Path) -> Option<PathBuf> {
    let start = fs::canonicalize(entry).unwrap_or_else(|_| entry.to_path_buf());
    let mut dir = start.parent()?.to_path_buf();
    loop {
        let m = dir.join("kryos.toml");
        if m.is_file() {
            return Some(m);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// A ceiling capability name: exactly the canonical lowercase spelling, so a
/// near-miss (`Net`, `net : http`) is an error instead of a guess.
fn ceiling_capability(name: &str) -> Option<Capability> {
    let canonical = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c == ':');
    Capability::from_str(name).filter(|_| canonical)
}

/// The directory a dependency's code lives in: its `.kryos/deps/<name>.redirect`
/// (what import resolution follows), else its `{ path = .. }` in the manifest.
fn dependency_root(project: &Path, name: &str, spec: Option<&kryos_package::DepSpec>) -> Option<PathBuf> {
    let redirect = project.join(".kryos").join("deps").join(format!("{name}.redirect"));
    let from_redirect = crate::resolve::redirect_dep_root(&redirect, project);
    let from_manifest = || match spec {
        Some(kryos_package::DepSpec::Path { path }) => Some(project.join(path)),
        _ => None,
    };
    let root = from_redirect.or_else(from_manifest)?;
    Some(fs::canonicalize(&root).unwrap_or(root))
}

/// E0510 diagnostics (and kryos.toml errors) for `module`, compiled from
/// `entry`. Nothing when no kryos.toml above `entry` declares ceilings. A
/// violation already reported at the same place by an earlier pass
/// (`existing`) is not repeated.
pub(crate) fn dependency_ceiling_diags(
    module: &kryos_ast::Module,
    receivers: &MethodReceivers,
    entry: &Path,
    existing: &[Diagnostic],
) -> Vec<Diagnostic> {
    let Some(manifest_path) = find_manifest(entry) else { return Vec::new() };
    let text = fs::read_to_string(&manifest_path).unwrap_or_default();
    let manifest = match kryos_package::Manifest::from_str(&text) {
        Ok(m) => m,
        Err(e) if text.contains("dependencies.caps") || e.contains("[dependencies.caps]") => {
            return vec![Diagnostic::error(format!(
                "cannot read the dependency capability ceilings in {}: {e}",
                manifest_path.display()
            ))];
        }
        // Not this feature's table: a single-file compile never read the
        // manifest before ceilings existed, so a manifest problem is not ours.
        Err(_) => return Vec::new(),
    };
    if manifest.dependency_caps.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<Diagnostic> = manifest
        .ceiling_errors()
        .into_iter()
        .map(Diagnostic::error)
        .collect();
    let project = manifest_path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let files = crate::resolve::module_file_paths();
    let mut ceilings = Vec::new();
    for (name, names) in &manifest.dependency_caps {
        let mut caps = CapabilitySet::empty();
        for n in names {
            match ceiling_capability(n) {
                Some(c) => caps.insert(c),
                None => out.push(Diagnostic::error(format!(
                    "kryos.toml: `[dependencies.caps]` gives `{name}` the unknown capability `{n}` (capability names are lowercase, e.g. `net:http`, `fs:read`, `process`)"
                ))),
            }
        }
        let Some(root) = dependency_root(&project, name, manifest.dependencies.get(name)) else {
            continue;
        };
        let file_ids: HashSet<u32> = files
            .iter()
            .filter(|(p, _)| p.starts_with(&root))
            .map(|(_, id)| *id)
            .collect();
        ceilings.push(DepCeiling { name: name.clone(), file_ids, caps });
    }
    if out.iter().any(|d| d.is_error()) {
        return out;
    }
    let primary = |d: &Diagnostic| d.labels.iter().find(|l| l.is_primary).map(|l| l.span);
    let seen: HashSet<_> = existing
        .iter()
        .filter(|d| d.is_error())
        .filter_map(primary)
        .map(|s| (s.file_id, s.start, s.end))
        .collect();
    let project_canon = fs::canonicalize(&project).unwrap_or(project);
    out.extend(
        kryos_types::check_dependency_ceilings_qualified(module, receivers, &ceilings)
            .into_iter()
            .filter(|d| primary(d).is_none_or(|s| !seen.contains(&(s.file_id, s.start, s.end))))
            .map(|mut d| {
                if let Some(at) = primary(&d).and_then(|s| locate(&files, &project_canon, s)) {
                    d.notes.insert(0, format!("in {at}"));
                }
                d
            }),
    );
    out
}

/// `<file>:<line>:<col>` (1-based, the file relative to the project) of a span
/// in an imported file. The diagnostic renderer's source map holds only the
/// entry file, so without this a dependency violation would carry no location.
fn locate(files: &[(PathBuf, u32)], project: &Path, span: kryos_errors::Span) -> Option<String> {
    let (path, _) = files.iter().find(|(_, id)| *id == span.file_id)?;
    let source = fs::read_to_string(path).ok()?;
    let before = source.get(..span.start as usize)?;
    let line = before.matches('\n').count() + 1;
    let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    let shown = path.strip_prefix(project).unwrap_or(path);
    Some(format!("{}:{line}:{col}", shown.display().to_string().replace('\\', "/")))
}
