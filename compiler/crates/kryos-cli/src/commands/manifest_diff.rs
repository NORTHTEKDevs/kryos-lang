//! `kryos manifest-diff BASE HEAD` - a PR-ready semantic diff of two
//! `kryos manifest --caps [--inferred]` outputs: changed capabilities, gated
//! call sites (sinks) and public signatures.
//!
//! Exit 0 when no authority is gained; 1 when a function widened (its new set
//! is not covered by its old one, coarse covering fine as in the compiler), a
//! new function holds capabilities, a function gained a sink, or a sink's
//! argument text changed (CHANGED); 2 on bad input. Signature changes are
//! reported, never fatal.

use std::collections::BTreeMap;
use std::fs;

use kryos_capabilities::{Capability, CapabilitySet};
use serde::Serialize;
use serde_json::Value;

const SCHEMA: &str = "kryos-manifest-v1";

pub struct ManifestDiffOptions {
    pub base: String,
    pub head: String,
    pub format: String,
}

struct FnM {
    caps: Vec<String>,
    set: CapabilitySet,
    sinks: Vec<SinkM>,
}

#[derive(Clone, PartialEq)]
struct SinkM {
    callee: String,
    arg: Option<String>,
    arg_expr: Option<String>,
    requires: Vec<String>,
    line: Option<u64>,
}

/// One manifest, flattened: function and public-item keys are the bare name
/// for a single-file manifest and `source::name` for a directory manifest.
struct Side {
    is_dir: bool,
    inferred: bool,
    minor: u64,
    functions: BTreeMap<String, FnM>,
    public: BTreeMap<String, String>,
}

#[derive(Serialize)]
struct CapChange {
    function: String,
    change: &'static str,
    base: Vec<String>,
    head: Vec<String>,
}

#[derive(Serialize)]
struct SinkChange {
    change: &'static str,
    function: String,
    callee: String,
    arg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arg_expr: Option<String>,
    /// For a CHANGED sink: the literal first argument in the base.
    #[serde(skip_serializing_if = "Option::is_none")]
    base_arg: Option<String>,
    /// For a CHANGED sink: the dynamic argument's text in the base.
    #[serde(skip_serializing_if = "Option::is_none")]
    base_arg_expr: Option<String>,
    requires: Vec<String>,
    /// For a WIDENED sink: what the same call required in the base.
    #[serde(skip_serializing_if = "Option::is_none")]
    base_requires: Option<Vec<String>>,
    line: Option<u64>,
}

#[derive(Serialize)]
struct PublicChange {
    change: &'static str,
    item: String,
    base: Option<String>,
    head: Option<String>,
}

#[derive(Serialize)]
struct Report {
    schema: &'static str,
    capabilities: Vec<CapChange>,
    sinks: Vec<SinkChange>,
    public: Vec<PublicChange>,
    widened: Vec<String>,
    fail: bool,
}

fn strings(v: &Value, what: &str) -> Result<Vec<String>, String> {
    v.as_array()
        .ok_or_else(|| format!("{what} is not an array"))?
        .iter()
        .map(|s| s.as_str().map(str::to_string).ok_or_else(|| format!("{what} holds a non-string")))
        .collect()
}

fn cap_set(names: &[String], what: &str) -> Result<CapabilitySet, String> {
    let mut set = CapabilitySet::empty();
    for n in names {
        // An unreadable name must never compare as covered.
        set.insert(Capability::from_str(n).ok_or_else(|| format!("{what}: unknown capability `{n}`"))?);
    }
    Ok(set)
}

fn read_file_entry(
    file: &Value,
    prefix: &str,
    side: &mut Side,
) -> Result<(), String> {
    let functions = file["functions"].as_object().ok_or("`functions` is not an object")?;
    for (name, f) in functions {
        let key = format!("{prefix}{name}");
        let caps = strings(&f["capabilities"], &format!("{key}.capabilities"))?;
        let set = cap_set(&caps, &key)?;
        let mut sinks = Vec::new();
        if let Some(list) = f.get("sinks") {
            for s in list.as_array().ok_or_else(|| format!("{key}.sinks is not an array"))? {
                let callee = s["callee"].as_str().ok_or_else(|| format!("{key}: sink without a callee"))?;
                let requires = strings(&s["requires"], &format!("{key}.sinks.requires"))?;
                cap_set(&requires, &key)?;
                sinks.push(SinkM {
                    callee: callee.to_string(),
                    arg: s.get("arg").and_then(Value::as_str).map(str::to_string),
                    arg_expr: s.get("arg_expr").and_then(Value::as_str).map(str::to_string),
                    requires,
                    line: s.get("line").and_then(Value::as_u64),
                });
            }
        }
        side.functions.insert(key, FnM { caps, set, sinks });
    }
    if let Some(public) = file.get("public") {
        for (name, sig) in public.as_object().ok_or("`public` is not an object")? {
            let sig = sig.as_str().ok_or_else(|| format!("public `{name}` is not a string"))?;
            side.public.insert(format!("{prefix}{name}"), sig.to_string());
        }
    }
    Ok(())
}

fn load(path: &str) -> Result<Side, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{path} is not JSON: {e}"))?;
    if v["schema"].as_str() != Some(SCHEMA) {
        return Err(format!("{path}: expected schema `{SCHEMA}`, found {}", v["schema"]));
    }
    let inferred = match v.get("inferred") {
        None => false,
        Some(b) => b.as_bool().ok_or_else(|| format!("{path}: `inferred` is not a boolean"))?,
    };
    // The format's minor version; absent is 0 (before sinks carried `arg_expr`).
    let minor = match v.get("minor") {
        None => 0,
        Some(m) => m.as_u64().ok_or_else(|| format!("{path}: `minor` is not a number"))?,
    };
    let mut side = Side {
        is_dir: v.get("files").is_some(),
        inferred,
        minor,
        functions: BTreeMap::new(),
        public: BTreeMap::new(),
    };
    let res = if side.is_dir {
        let files = v["files"].as_array().ok_or("`files` is not an array")?;
        files.iter().try_for_each(|f| {
            let source = f["source"].as_str().ok_or("a file entry without a source")?;
            read_file_entry(f, &format!("{source}::"), &mut side)
        })
    } else {
        read_file_entry(&v, "", &mut side)
    };
    res.map_err(|e| format!("{path}: {e}"))?;
    Ok(side)
}

/// Does `wide` hold anything `narrow` does not grant (coarse covers sub)?
fn exceeds(wide: &CapabilitySet, narrow: &CapabilitySet) -> bool {
    wide.iter().any(|c| !narrow.satisfies_required(c))
}

fn diff(base: &Side, head: &Side) -> Report {
    let mut caps = Vec::new();
    let mut sinks = Vec::new();
    let mut widened: Vec<String> = Vec::new();
    let flag = |name: &str, widened: &mut Vec<String>| {
        if !widened.iter().any(|w| w == name) {
            widened.push(name.to_string());
        }
    };
    let names: std::collections::BTreeSet<&String> =
        base.functions.keys().chain(head.functions.keys()).collect();
    for name in names {
        let (b, h) = (base.functions.get(name), head.functions.get(name));
        let change = match (b, h) {
            (None, Some(h)) => {
                if !h.set.is_empty() {
                    flag(name, &mut widened);
                }
                Some("ADDED")
            }
            (Some(_), None) => Some("REMOVED"),
            (Some(b), Some(h)) if b.caps == h.caps => None,
            (Some(b), Some(h)) => {
                if exceeds(&h.set, &b.set) {
                    flag(name, &mut widened);
                    Some("WIDENED")
                } else if exceeds(&b.set, &h.set) {
                    Some("NARROWED")
                } else {
                    Some("CHANGED")
                }
            }
            (None, None) => None,
        };
        if let Some(change) = change {
            caps.push(CapChange {
                function: name.clone(),
                change,
                base: b.map(|f| f.caps.clone()).unwrap_or_default(),
                head: h.map(|f| f.caps.clone()).unwrap_or_default(),
            });
        }
        // Sinks match on (callee, arg, arg_expr), as a multiset: a moved call
        // is not a change, a second identical call is, and so is a matched
        // call that now requires authority its base did not (the callee
        // widened). A head call left over whose argument text differs from a
        // leftover base call to the same callee with the same literal first
        // argument is CHANGED: the sink now reaches different data, which
        // fails like a new sink.
        let empty = Vec::new();
        let b_sinks = b.map_or(&empty, |f| &f.sinks);
        let h_sinks = h.map_or(&empty, |f| &f.sinks);
        let same = |x: &SinkM, y: &SinkM| x.callee == y.callee && x.arg == y.arg && x.arg_expr == y.arg_expr;
        // Validated when loaded, so an unknown name cannot reach here.
        let set = |s: &SinkM| cap_set(&s.requires, "").unwrap_or_else(|_| CapabilitySet::empty());
        let mut unmatched_base: Vec<&SinkM> = b_sinks.iter().collect();
        let mut matched = vec![false; h_sinks.len()];
        let mut changes: Vec<Option<SinkChange>> = h_sinks.iter().map(|_| None).collect();
        for (i, s) in h_sinks.iter().enumerate() {
            // Prefer a base call that already covers this one, so a widened
            // duplicate is never hidden behind its covered twin.
            let covered = unmatched_base.iter().position(|o| same(o, s) && !exceeds(&set(s), &set(o)));
            if let Some(j) = covered.or_else(|| unmatched_base.iter().position(|o| same(o, s))) {
                let o = unmatched_base.remove(j);
                matched[i] = true;
                if exceeds(&set(s), &set(o)) {
                    flag(name, &mut widened);
                    let mut c = sink_change("WIDENED", name, s);
                    c.base_requires = Some(o.requires.clone());
                    changes[i] = Some(c);
                }
            }
        }
        // Leftovers pair as the same call site with different argument text
        // in two passes: the same callee with the same literal first argument
        // (or none on both sides), then the same callee where one side's first
        // argument is literal and the other's dynamic. The second pass runs
        // after the first so it never takes a base call an exact pair needed.
        let exact = |o: &SinkM, s: &SinkM| o.callee == s.callee && o.arg == s.arg;
        let crossed = |o: &SinkM, s: &SinkM| o.callee == s.callee && o.arg.is_none() != s.arg.is_none();
        for pairs in [&exact as &dyn Fn(&SinkM, &SinkM) -> bool, &crossed] {
            for (i, s) in h_sinks.iter().enumerate() {
                if matched[i] {
                    continue;
                }
                if let Some(j) = unmatched_base.iter().position(|o| pairs(o, s)) {
                    let o = unmatched_base.remove(j);
                    matched[i] = true;
                    flag(name, &mut widened);
                    let mut c = sink_change("CHANGED", name, s);
                    c.base_arg = o.arg.clone();
                    c.base_arg_expr = o.arg_expr.clone();
                    if o.requires != s.requires {
                        c.base_requires = Some(o.requires.clone());
                    }
                    changes[i] = Some(c);
                }
            }
        }
        for (i, s) in h_sinks.iter().enumerate() {
            if !matched[i] {
                flag(name, &mut widened);
                changes[i] = Some(sink_change("NEW", name, s));
            }
        }
        sinks.extend(changes.into_iter().flatten());
        for s in unmatched_base {
            sinks.push(sink_change("REMOVED", name, s));
        }
    }
    let mut public = Vec::new();
    let items: std::collections::BTreeSet<&String> = base.public.keys().chain(head.public.keys()).collect();
    for item in items {
        let (b, h) = (base.public.get(item), head.public.get(item));
        let change = match (b, h) {
            (None, Some(_)) => "ADDED",
            (Some(_), None) => "REMOVED",
            (Some(x), Some(y)) if x != y => "CHANGED",
            _ => continue,
        };
        public.push(PublicChange { change, item: item.clone(), base: b.cloned(), head: h.cloned() });
    }
    Report {
        schema: "kryos-manifest-diff-v1",
        fail: !widened.is_empty(),
        capabilities: caps,
        sinks,
        public,
        widened,
    }
}

fn sink_change(change: &'static str, function: &str, s: &SinkM) -> SinkChange {
    SinkChange {
        change,
        function: function.to_string(),
        callee: s.callee.clone(),
        arg: s.arg.clone(),
        arg_expr: s.arg_expr.clone(),
        base_arg: None,
        base_arg_expr: None,
        requires: s.requires.clone(),
        base_requires: None,
        line: s.line,
    }
}

/// How a sink's call reads in the table: a literal argument quoted, a
/// dynamic one as its source text, a pointer cast as `operand as *T`.
fn call_text(callee: &str, arg: Option<&str>, arg_expr: Option<&str>) -> String {
    match (arg, arg_expr) {
        (_, Some(e)) if callee == "as *T" => format!("{e} as *T"),
        (_, Some(e)) => format!("{callee}({e})"),
        (Some(a), None) => format!("{callee}(\"{a}\")"),
        (None, None) => format!("{callee}(..)"),
    }
}

/// A table cell: one line, `|` escaped, so arbitrary call arguments cannot
/// break the table.
fn cell(s: &str) -> String {
    s.replace(['\r', '\n'], " ").replace('|', "\\|")
}

/// A code span no backtick inside `s` can close: fenced by a backtick run
/// longer than any run in `s`, space-padded when `s` touches a backtick
/// (CommonMark strips one space from each side). Inside a code span `<`, `&`
/// and `*` are literal, so an argument cannot inject markup.
fn code(s: &str) -> String {
    let body = cell(s);
    let longest = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    if longest == 0 {
        format!("{fence}{body}{fence}")
    } else {
        format!("{fence} {body} {fence}")
    }
}

fn row(cells: &[String]) -> String {
    format!("| {} |", cells.join(" | "))
}

fn markdown(r: &Report) -> String {
    let mut out = vec!["# Capability manifest diff".to_string(), String::new()];
    out.push("## Capabilities".to_string());
    if r.capabilities.is_empty() {
        out.push("No capability changes.".to_string());
    } else {
        out.push("| Function | Change | Base | Head |".to_string());
        out.push("|---|---|---|---|".to_string());
        for c in &r.capabilities {
            out.push(row(&[cell(&c.function), c.change.to_string(), cell(&c.base.join(", ")), cell(&c.head.join(", "))]));
        }
    }
    out.push(String::new());
    out.push("## Sinks".to_string());
    if r.sinks.is_empty() {
        out.push("No sink changes.".to_string());
    } else {
        out.push("| Change | Function | Call | Capabilities | Line |".to_string());
        out.push("|---|---|---|---|---|".to_string());
        for s in &r.sinks {
            let head_call = code(&call_text(&s.callee, s.arg.as_deref(), s.arg_expr.as_deref()));
            let call = if s.change == "CHANGED" {
                let base = call_text(&s.callee, s.base_arg.as_deref(), s.base_arg_expr.as_deref());
                format!("{} -> {head_call}", code(&base))
            } else {
                head_call
            };
            let line = if s.change == "REMOVED" { String::new() } else { s.line.map(|l| l.to_string()).unwrap_or_default() };
            let caps = match &s.base_requires {
                Some(b) => format!("{} -> {}", b.join(", "), s.requires.join(", ")),
                None => s.requires.join(", "),
            };
            out.push(row(&[s.change.to_string(), cell(&s.function), call, cell(&caps), line]));
        }
    }
    out.push(String::new());
    out.push("## Public API".to_string());
    if r.public.is_empty() {
        out.push("No public API changes.".to_string());
    } else {
        out.push("| Change | Item | Base | Head |".to_string());
        out.push("|---|---|---|---|".to_string());
        for p in &r.public {
            let side = |s: &Option<String>| s.as_deref().map(code).unwrap_or_default();
            out.push(row(&[p.change.to_string(), cell(&p.item), side(&p.base), side(&p.head)]));
        }
    }
    if r.fail {
        out.push(String::new());
        out.push(format!("FAIL: authority widened in: {}", r.widened.join(", ")));
    }
    out.join("\n")
}

fn usage_error(msg: &str) -> ! {
    eprintln!("kryos manifest-diff: {msg}");
    std::process::exit(2)
}

pub fn execute(opts: ManifestDiffOptions) -> Result<(), String> {
    if opts.format != "markdown" && opts.format != "json" {
        usage_error(&format!("unknown --format '{}': expected 'markdown' or 'json'", opts.format));
    }
    let base = load(&opts.base).unwrap_or_else(|e| usage_error(&e));
    let head = load(&opts.head).unwrap_or_else(|e| usage_error(&e));
    if base.is_dir != head.is_dir {
        usage_error("one manifest is for a file and the other for a directory; compare like with like");
    }
    if base.inferred != head.inferred {
        usage_error(
            "one manifest was made with --inferred and the other without; a plain manifest omits \
             unannotated functions and sinks, so regenerate both with `kryos manifest --caps --inferred`",
        );
    }
    if base.minor != head.minor {
        usage_error(&format!(
            "the manifests have different format versions ({SCHEMA}.{} and {SCHEMA}.{}): sinks are recorded \
             differently, so every dynamic sink would read as CHANGED; regenerate both with the same kryos \
             (`kryos manifest --caps --inferred`)",
            base.minor, head.minor
        ));
    }
    let report = diff(&base, &head);
    if opts.format == "json" {
        println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
    } else {
        println!("{}", markdown(&report));
    }
    if report.fail {
        std::process::exit(1);
    }
    Ok(())
}
