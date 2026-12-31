//! v1.5 P4: dependency capability ceilings (`[dependencies.caps]` in the
//! project's kryos.toml), applied to the merged module of every compile and
//! check that starts from a file.
//!
//! Which ceiling binds a file follows the import graph the resolver actually
//! walked, not directory layout: a file reached through a capped package's
//! `.kryos/deps/<name>.redirect` gets that ceiling, and a file reached only
//! from capped code (a package that only a capped dependency imports, a
//! dependency's own submodule) inherits it. A file the program reaches from
//! uncapped code, and the trusted stdlib, stay uncapped.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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

/// A path for a message: without the `\\?\` prefix `canonicalize` adds on
/// Windows.
fn shown(p: &Path) -> String {
    let s = p.display().to_string();
    s.strip_prefix(r"\\?\").unwrap_or(&s).replace('\\', "/")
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

/// The ceilings `kryos.toml` declares, by package name. `Ok(None)`: it
/// declares none. Any doubt is an error, never "no ceiling": a manifest that
/// mentions ceilings but does not parse, a top-level `[caps]` table, a
/// malformed entry, an unknown capability, or a name that is neither a
/// declared nor an installed package.
fn read_ceilings(text: &str, manifest: &Path) -> Result<Option<BTreeMap<String, CapabilitySet>>, Vec<Diagnostic>> {
    let err = |m: String| Diagnostic::error(format!("{}: {m}", shown(manifest)));
    let value: toml::Value = match toml::from_str(text) {
        Ok(v) => v,
        // Not parseable as TOML at all: a single-file compile never read the
        // manifest before ceilings existed, so this is ours only if it might
        // hold ceilings.
        Err(e) if text.contains("caps") => {
            return Err(vec![err(format!("cannot read the dependency capability ceilings: {e}"))]);
        }
        Err(_) => return Ok(None),
    };
    if value.get("caps").is_some() {
        return Err(vec![err(
            "a top-level `[caps]` table is not read; dependency capability ceilings go in `[dependencies.caps]`".to_string(),
        )]);
    }
    if value.get("dependencies").and_then(|d| d.get("caps")).is_none() {
        return Ok(None);
    }
    let parsed = kryos_package::Manifest::from_str(text)
        .map_err(|e| vec![err(format!("cannot read the dependency capability ceilings: {e}"))])?;
    if parsed.dependency_caps.is_empty() {
        // `caps` was a dependency of that name, not a ceiling table.
        return Ok(None);
    }
    let project = manifest.parent().unwrap_or(Path::new("."));
    let mut out = BTreeMap::new();
    let mut errs = Vec::new();
    for (name, names) in &parsed.dependency_caps {
        let installed = project.join(".kryos").join("deps").join(format!("{name}.redirect")).is_file();
        if !parsed.dependencies.contains_key(name) && !installed {
            errs.push(err(format!(
                "`[dependencies.caps]` names `{name}`, which `[dependencies]` does not declare and `.kryos/deps` does not install"
            )));
        }
        let mut caps = CapabilitySet::empty();
        for n in names {
            match ceiling_capability(n) {
                Some(c) => caps.insert(c),
                None => errs.push(err(format!(
                    "`[dependencies.caps]` gives `{name}` the unknown capability `{n}` (capability names are lowercase, e.g. `net:http`, `fs:read`, `process`)"
                ))),
            }
        }
        out.insert(name.clone(), caps);
    }
    if errs.is_empty() {
        Ok(Some(out))
    } else {
        Err(errs)
    }
}

/// What binds one file: nothing (reached from uncapped code), or the union of
/// the ceilings of the capped packages it is reached through.
#[derive(Clone, PartialEq)]
enum Binding {
    Free,
    Capped {
        /// The capped packages named in kryos.toml.
        owners: BTreeSet<String>,
        /// The package the file belongs to when it is not an owner.
        package: Option<String>,
    },
}

fn join(a: Option<&Binding>, b: Binding) -> Binding {
    match (a, b) {
        (None, b) => b,
        (Some(Binding::Free), _) | (_, Binding::Free) => Binding::Free,
        (Some(Binding::Capped { owners: o1, package: p1 }), Binding::Capped { owners: o2, package: p2 }) => {
            Binding::Capped {
                owners: o1.union(&o2).cloned().collect(),
                package: p1.clone().or(p2),
            }
        }
    }
}

/// The binding of every imported file, from the last resolve's import graph.
fn bind_files(entry: &Path, ceilings: &BTreeMap<String, CapabilitySet>) -> HashMap<PathBuf, Binding> {
    let edges = crate::resolve::import_edges();
    let stdlib = crate::resolve::trusted_stdlib_dir_canonical(entry);
    let entry = fs::canonicalize(entry).unwrap_or_else(|_| entry.to_path_buf());
    let mut state: HashMap<PathBuf, Binding> = HashMap::new();
    state.insert(entry, Binding::Free);
    loop {
        let mut changed = false;
        for e in &edges {
            if stdlib.as_deref().is_some_and(|d| crate::resolve::is_within_trusted(&e.imported, d)) {
                continue;
            }
            let contrib = match &e.via_package {
                Some(p) if ceilings.contains_key(p) => Binding::Capped {
                    owners: BTreeSet::from([p.clone()]),
                    package: None,
                },
                via => match state.get(&e.importer) {
                    Some(Binding::Free) => Binding::Free,
                    Some(Binding::Capped { owners, package }) => Binding::Capped {
                        owners: owners.clone(),
                        package: via.clone().or_else(|| package.clone()),
                    },
                    // An importer not bound yet (or the stdlib): the next pass.
                    None => continue,
                },
            };
            let next = join(state.get(&e.imported), contrib);
            if state.get(&e.imported) != Some(&next) {
                state.insert(e.imported.clone(), next);
                changed = true;
            }
        }
        if !changed {
            return state;
        }
    }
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
    let ceilings = match read_ceilings(&text, &manifest_path) {
        Ok(Some(c)) => c,
        Ok(None) => return Vec::new(),
        Err(diags) => return diags,
    };
    let files = crate::resolve::module_file_paths();
    let ids: HashMap<&PathBuf, u32> = files.iter().map(|(p, id)| (p, *id)).collect();
    let mut groups: BTreeMap<(Vec<String>, Option<String>), HashSet<u32>> = BTreeMap::new();
    for (path, binding) in bind_files(entry, &ceilings) {
        if let (Binding::Capped { owners, package }, Some(id)) = (binding, ids.get(&path)) {
            let through = package.filter(|p| !owners.contains(p));
            groups.entry((owners.into_iter().collect(), through)).or_default().insert(*id);
        }
    }
    let dep_ceilings: Vec<DepCeiling> = groups
        .into_iter()
        .map(|((owners, through), file_ids)| {
            let mut caps = CapabilitySet::empty();
            for o in &owners {
                caps = caps.union(&ceilings[o]);
            }
            DepCeiling { name: owners.join("`, `"), through, file_ids, caps }
        })
        .collect();
    let primary = |d: &Diagnostic| d.labels.iter().find(|l| l.is_primary).map(|l| l.span);
    let seen: HashSet<_> = existing
        .iter()
        .filter(|d| d.is_error())
        .filter_map(primary)
        .map(|s| (s.file_id, s.start, s.end))
        .collect();
    let project = manifest_path.parent().unwrap_or(Path::new(".")).to_path_buf();
    kryos_types::check_dependency_ceilings_qualified(module, receivers, &dep_ceilings)
        .into_iter()
        .filter(|d| primary(d).is_none_or(|s| !seen.contains(&(s.file_id, s.start, s.end))))
        .map(|mut d| {
            if let Some(at) = primary(&d).and_then(|s| locate(&files, &project, s)) {
                d.notes.insert(0, format!("in {at}"));
            }
            d
        })
        .collect()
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
    let rel = path.strip_prefix(project).map(Path::to_path_buf).unwrap_or_else(|_| path.clone());
    Some(format!("{}:{line}:{col}", shown(&rel)))
}
