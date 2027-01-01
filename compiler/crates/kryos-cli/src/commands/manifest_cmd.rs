//! `kryos manifest` - emit a per-function capability manifest for a Kryos source tree.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use kryos_ast::Decl;
use kryos_capabilities::{Capability, CapabilitySet};
use serde::Serialize;

pub struct ManifestOptions {
    pub path: Option<String>,
    pub format: String,
    pub strict: bool,
    pub output: Option<String>,
    pub deny: Vec<String>,
    pub inferred: bool,
}

// Field order matters to `kryos-capdiff`, whose scanner finds each
// `"capabilities":` key and reads the function name before the nearest `{`:
// `sinks` comes after `capabilities`, and a sink names its set `requires`, so
// a sink object is never mistaken for a function.
#[derive(Serialize, Clone)]
struct FnEntry {
    capabilities: Vec<String>,
    annotated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sinks: Vec<SinkJson>,
}

/// A gated call site (`--inferred` only).
#[derive(Serialize, Clone)]
struct SinkJson {
    callee: String,
    requires: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arg: Option<String>,
    /// A non-literal first argument's source text.
    #[serde(skip_serializing_if = "Option::is_none")]
    arg_expr: Option<String>,
    line: u32,
    col: u32,
}

/// Names of the actors declared without `pub`. The AST does not keep an
/// actor's visibility (the parser consumes `pub` before the `actor` keyword
/// its span starts at), so read it from the token before that keyword.
fn private_actors(module: &kryos_ast::Module, tokens: &[kryos_lexer::Token]) -> Vec<String> {
    use kryos_lexer::TokenKind;
    let mut out = Vec::new();
    for decl in module.declarations.iter().filter(|d| !d.is_contract_ghost()) {
        let Decl::Actor { name, span, .. } = decl else { continue };
        // Visibility unknown: keep it listed, so a review still sees changes.
        let Some(at) = tokens.iter().position(|t| t.span.start == span.start) else { continue };
        let is_pub = tokens[..at]
            .iter()
            .rev()
            .find(|t| !matches!(t.kind, TokenKind::Newline | TokenKind::DocComment))
            .is_some_and(|t| t.kind == TokenKind::Pub);
        if !is_pub {
            out.push(name.clone());
        }
    }
    out
}

#[derive(Serialize)]
struct SingleManifest {
    schema: &'static str,
    /// `true` for `--inferred`, absent otherwise: `manifest-diff` refuses to
    /// compare the two kinds (a plain manifest omits unannotated functions).
    #[serde(skip_serializing_if = "Option::is_none")]
    inferred: Option<bool>,
    /// [`INFERRED_MINOR`] with `--inferred`, absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    minor: Option<u32>,
    source: String,
    functions: BTreeMap<String, FnEntry>,
    unannotated_count: usize,
    /// Public API, name -> signature (`--inferred` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    public: Option<BTreeMap<String, String>>,
}

/// The minor version of the `--inferred` manifest format: 1 since sinks
/// carry `arg_expr`. `manifest-diff` refuses two manifests whose minor
/// versions differ (absent reads as 0), since the same program would diff
/// as changed. Bump it whenever a recorded field changes meaning.
const INFERRED_MINOR: u32 = 1;

#[derive(Serialize)]
struct DirFileEntry {
    source: String,
    functions: BTreeMap<String, FnEntry>,
    unannotated_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    public: Option<BTreeMap<String, String>>,
}

#[derive(Serialize)]
struct DirManifest {
    schema: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    inferred: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minor: Option<u32>,
    files: Vec<DirFileEntry>,
}

/// Internal per-function data - keeps the CapabilitySet for deny checks.
struct FnData {
    entry: FnEntry,
    cap_set: Option<CapabilitySet>,
}

/// Internal per-file result.
struct FileResult {
    source: String,
    functions: BTreeMap<String, FnData>,
    unannotated_count: usize,
    public: Option<BTreeMap<String, String>>,
}

/// The file's public API for `kryos manifest-diff`: each `pub` item's
/// signature, with a struct's fields, an enum's variants and a trait's method
/// signatures inlined so a change to any of them shows; `pub` impl methods are
/// keyed `Target::method`.
fn public_api(src: &str) -> BTreeMap<String, String> {
    let tokens = kryos_lexer::Lexer::new(src, 0).tokenize();
    let Ok(module) = kryos_parser::parse(tokens.clone()) else {
        return BTreeMap::new();
    };
    let private = private_actors(&module, &tokens);
    let render = |item: &kryos_doc::DocItem| {
        let members: Vec<String> = item
            .fields
            .iter()
            .chain(&item.variants)
            .cloned()
            .chain(item.methods.iter().map(|m| m.signature.clone()))
            .collect();
        if members.is_empty() {
            item.signature.clone()
        } else {
            format!("{} {{ {} }}", item.signature, members.join("; "))
        }
    };
    let mut out = BTreeMap::new();
    for item in kryos_doc::extract_docs_from_module(&module, src) {
        if item.public && !private.contains(&item.name) {
            out.insert(item.name.clone(), render(&item));
        }
    }
    for decl in module.declarations.iter().filter(|d| !d.is_contract_ghost()) {
        if let Decl::Impl { target, methods, .. } = decl {
            let block = kryos_ast::Module {
                name: String::new(),
                declarations: methods.clone(),
                span: module.span,
            };
            for item in kryos_doc::extract_docs_from_module(&block, src) {
                if item.public {
                    out.insert(format!("{target}::{}", item.name), render(&item));
                }
            }
        }
    }
    out
}

fn collect_kry(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_file() && p.extension().is_some_and(|x| x == "kry") {
            out.push(p);
        } else if p.is_dir() {
            if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                if name.starts_with('.') || name == "target" || name == "node_modules" {
                    continue;
                }
            }
            collect_kry(&p, out);
        }
    }
}

fn caps_from_annotations(annotations: &[kryos_ast::Annotation]) -> (Vec<String>, CapabilitySet) {
    let set = CapabilitySet::from_annotations(annotations);
    let caps = if set.has(Capability::All) {
        vec!["all".to_string()]
    } else {
        let mut v: Vec<String> = set.iter().map(|c| c.to_string()).collect();
        v.sort();
        v
    };
    (caps, set)
}

fn scan_file(path: &Path, strict: bool) -> FileResult {
    let source = path.display().to_string().replace('\\', "/");

    let src_text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("kryos manifest: warning: skipped {source} (read error: {e})");
            return FileResult { source, functions: BTreeMap::new(), unannotated_count: 0, public: None };
        }
    };
    let tokens = kryos_lexer::Lexer::new(&src_text, 0).tokenize();
    let module = match kryos_parser::parse(tokens) {
        Ok(m) => m,
        Err(_) => {
            eprintln!("kryos manifest: warning: skipped {source} (parse error)");
            return FileResult { source, functions: BTreeMap::new(), unannotated_count: 0, public: None };
        }
    };

    let mut functions: BTreeMap<String, FnData> = BTreeMap::new();
    let mut unannotated_count = 0usize;

    for decl in module.declarations.iter().filter(|d| !d.is_contract_ghost()) {
        match decl {
            Decl::Function { name, annotations, .. } => {
                let annotated = annotations.iter().any(|a| a.name == "capabilities");
                if annotated {
                    let (caps, set) = caps_from_annotations(annotations);
                    functions.insert(name.clone(), FnData {
                        entry: FnEntry { capabilities: caps, annotated: true, sinks: Vec::new() },
                        cap_set: Some(set),
                    });
                } else {
                    unannotated_count += 1;
                    if strict {
                        functions.insert(name.clone(), FnData {
                            entry: FnEntry { capabilities: vec![], annotated: false, sinks: Vec::new() },
                            cap_set: None,
                        });
                    }
                }
            }
            Decl::Impl { target, methods, .. } => {
                for method in methods {
                    if let Decl::Function { name: method_name, annotations, .. } = method {
                        let key = format!("{target}::{method_name}");
                        let annotated = annotations.iter().any(|a| a.name == "capabilities");
                        if annotated {
                            let (caps, set) = caps_from_annotations(annotations);
                            functions.insert(key, FnData {
                                entry: FnEntry { capabilities: caps, annotated: true, sinks: Vec::new() },
                                cap_set: Some(set),
                            });
                        } else {
                            unannotated_count += 1;
                            if strict {
                                functions.insert(key, FnData {
                                    entry: FnEntry { capabilities: vec![], annotated: false, sinks: Vec::new() },
                                    cap_set: None,
                                });
                            }
                        }
                    }
                }
            }
            Decl::Trait { name: trait_name, methods, .. } => {
                for method in methods {
                    if let Decl::Function { name: method_name, annotations, .. } = method {
                        let key = format!("{trait_name}::{method_name}");
                        let annotated = annotations.iter().any(|a| a.name == "capabilities");
                        if annotated {
                            let (caps, set) = caps_from_annotations(annotations);
                            functions.insert(key, FnData {
                                entry: FnEntry { capabilities: caps, annotated: true, sinks: Vec::new() },
                                cap_set: Some(set),
                            });
                        } else {
                            unannotated_count += 1;
                            if strict {
                                functions.insert(key, FnData {
                                    entry: FnEntry { capabilities: vec![], annotated: false, sinks: Vec::new() },
                                    cap_set: None,
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    FileResult { source, functions, unannotated_count, public: None }
}

/// The capability names of two declarations merged under one key: the
/// union of the names as the checker wrote them, sorted and de-duplicated
/// (`all` alone when either grants everything). Re-rendering the parsed
/// set instead respelled `io` as `fs` and dropped a name it did not know.
fn merge_cap_names(prev: &[String], next: &[String], all: bool) -> Vec<String> {
    if all {
        return vec!["all".to_string()];
    }
    let names: std::collections::BTreeSet<&String> = prev.iter().chain(next).collect();
    names.into_iter().cloned().collect()
}

/// `--inferred`: run the real front end and capability pass on `path` and
/// list every function and impl method with what the checker charges its
/// callers. A file that does not check is an error, never a shorter manifest:
/// a dropped function would hide a widening from `capdiff`. Each entry also
/// lists its gated call sites, and the file its public API.
fn scan_file_inferred(path: &Path) -> Result<FileResult, String> {
    let source = path.display().to_string().replace('\\', "/");
    let entries = kryos_driver::inferred_file_report(path).map_err(|diags| {
        let first = diags
            .iter()
            .find(|d| d.is_error())
            .map(|d| d.message.clone())
            .unwrap_or_else(|| "check failed".to_string());
        format!("kryos manifest: {source} does not check: {first}")
    })?;
    let mut functions: BTreeMap<String, FnData> = BTreeMap::new();
    let mut unannotated_count = 0usize;
    for e in entries {
        if !e.annotated {
            unannotated_count += 1;
        }
        let mut set = CapabilitySet::empty();
        for c in &e.caps {
            if let Some(cap) = Capability::from_str(c) {
                set.insert(cap);
            }
        }
        let capabilities = if set.has(Capability::All) { vec!["all".to_string()] } else { e.caps };
        let sinks = e
            .sinks
            .into_iter()
            .map(|s| SinkJson {
                callee: s.callee,
                requires: s.caps,
                arg: s.arg,
                arg_expr: s.arg_expr,
                line: s.line,
                col: s.col,
            })
            .collect();
        // Two declarations under one key (two trait impls of one type with a
        // method of the same name) are merged, never overwritten: the entry
        // holds the union of their sets and every sink, so neither is hidden.
        if let Some(prev) = functions.get_mut(&e.name) {
            let merged_set = prev.cap_set.clone().unwrap_or_else(CapabilitySet::empty).union(&set);
            prev.entry.capabilities =
                merge_cap_names(&prev.entry.capabilities, &capabilities, merged_set.has(Capability::All));
            prev.entry.annotated &= e.annotated;
            prev.entry.sinks.extend(sinks);
            prev.entry.sinks.sort_by_key(|s| (s.line, s.col));
            prev.cap_set = Some(merged_set);
            continue;
        }
        functions.insert(e.name, FnData {
            entry: FnEntry { capabilities, annotated: e.annotated, sinks },
            cap_set: Some(set),
        });
    }
    // The file already checked, so it reads and parses.
    let public = fs::read_to_string(path).ok().map(|src| public_api(&src));
    Ok(FileResult { source, functions, unannotated_count, public })
}

pub fn execute(opts: ManifestOptions) -> Result<(), String> {
    let root = match opts.path.as_deref() {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from("."),
    };
    if !root.exists() {
        return Err(format!(
            "kryos manifest: path '{}' does not exist",
            root.display()
        ));
    }

    let mut files: Vec<PathBuf> = Vec::new();
    let is_single = root.is_file();
    if is_single {
        files.push(root.clone());
    } else {
        collect_kry(&root, &mut files);
        files.sort();
    }

    // Parse deny caps (warn on unknown, skip them).
    let deny_caps: Vec<Capability> = opts
        .deny
        .iter()
        .filter_map(|s| {
            match Capability::from_str(s) {
                Some(c) => Some(c),
                None => {
                    eprintln!("kryos manifest: warning: unknown capability '{s}' in --deny, skipping");
                    None
                }
            }
        })
        .collect();

    // Scan all files.
    let file_results: Vec<FileResult> = if opts.inferred {
        files.iter().map(|p| scan_file_inferred(p)).collect::<Result<_, _>>()?
    } else {
        files.iter().map(|p| scan_file(p, opts.strict)).collect()
    };

    // Validate format early.
    match opts.format.as_str() {
        "json" | "pretty" => {}
        other => return Err(format!(
            "kryos manifest: unknown --format '{}': expected 'json' or 'pretty'",
            other
        )),
    }

    // Build per-file function maps for serialization / pretty output.
    let make_fn_map = |fr: &FileResult| -> BTreeMap<String, FnEntry> {
        fr.functions.iter().map(|(k, v)| (k.clone(), v.entry.clone())).collect()
    };

    // Build output string based on format.
    let output_str: String = if opts.format == "pretty" {
        // Human-readable: one line per annotated function, then unannotated count.
        let mut lines: Vec<String> = Vec::new();
        for fr in &file_results {
            if file_results.len() > 1 {
                lines.push(format!("{}:", fr.source));
            }
            for (name, fn_data) in &fr.functions {
                if fn_data.entry.annotated || opts.inferred {
                    lines.push(format!("fn {}: [{}]", name, fn_data.entry.capabilities.join(", ")));
                }
            }
            lines.push(format!("unannotated: {}", fr.unannotated_count));
        }
        lines.join("\n")
    } else {
        // JSON (default).
        let inferred = opts.inferred.then_some(true);
        let minor = opts.inferred.then_some(INFERRED_MINOR);
        if is_single {
            let fr = file_results.first().map(|fr| SingleManifest {
                schema: "kryos-manifest-v1",
                inferred,
                minor,
                source: fr.source.clone(),
                functions: make_fn_map(fr),
                unannotated_count: fr.unannotated_count,
                public: fr.public.clone(),
            }).unwrap_or_else(|| SingleManifest {
                schema: "kryos-manifest-v1",
                inferred,
                minor,
                source: root.display().to_string().replace('\\', "/"),
                functions: BTreeMap::new(),
                unannotated_count: 0,
                public: None,
            });
            serde_json::to_string_pretty(&fr).map_err(|e| e.to_string())?
        } else {
            // Sources relative to the scanned root, so manifests of two
            // checkouts made from different directories key alike.
            let mut dir_files: Vec<DirFileEntry> = file_results
                .iter()
                .zip(&files)
                .map(|(fr, path)| DirFileEntry {
                    source: path
                        .strip_prefix(&root)
                        .map(|p| p.display().to_string().replace('\\', "/"))
                        .unwrap_or_else(|_| fr.source.clone()),
                    functions: make_fn_map(fr),
                    unannotated_count: fr.unannotated_count,
                    public: fr.public.clone(),
                })
                .collect();
            dir_files.sort_by(|a, b| a.source.cmp(&b.source));
            let manifest = DirManifest { schema: "kryos-manifest-v1", inferred, minor, files: dir_files };
            serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?
        }
    };

    // Alias for emit + deny steps below.
    let json = output_str;

    // Emit output (before deny check, per design).
    if let Some(ref out_path) = opts.output {
        fs::write(out_path, &json).map_err(|e| format!("kryos manifest: write error: {e}"))?;
    } else {
        println!("{json}");
    }

    // Deny gate.
    if !deny_caps.is_empty() {
        let mut violations: Vec<(String, String)> = Vec::new();
        for fr in &file_results {
            for (fn_key, fn_data) in &fr.functions {
                if let Some(ref cap_set) = fn_data.cap_set {
                    for &denied in &deny_caps {
                        // Overlap, not exact match: denying coarse `net` must trip a
                        // function declaring only `net:http`, and vice versa.
                        if cap_set.overlaps_capability(denied) {
                            violations.push((fn_key.clone(), denied.to_string()));
                        }
                    }
                }
            }
        }
        if !violations.is_empty() {
            for (fn_key, cap) in &violations {
                eprintln!("kryos manifest: denied capability '{cap}' found in: {fn_key}");
            }
            std::process::exit(1);
        }
    }

    Ok(())
}

#[cfg(test)]
mod merge_tests {
    use super::merge_cap_names;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// Two declarations under one key keep every capability name as the
    /// checker wrote it: no respelling (`io` stays `io`), nothing dropped.
    #[test]
    fn merged_duplicate_keeps_raw_names() {
        let got = merge_cap_names(&s(&["io", "net:http"]), &s(&["io", "process"]), false);
        assert_eq!(got, s(&["io", "net:http", "process"]));
    }

    #[test]
    fn merged_duplicate_with_all_is_all() {
        assert_eq!(merge_cap_names(&s(&["io"]), &s(&["all"]), true), s(&["all"]));
    }
}
