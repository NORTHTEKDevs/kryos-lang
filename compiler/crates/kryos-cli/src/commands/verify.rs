//! `kryos check --verify` (v1.6 P2): after a clean check, lower the file
//! with its contracts kept, encode each contracted function as SMT
//! obligations and ask Z3. A refuted contract is E0560 (exit 1); one Z3
//! cannot decide, or that the encoder cannot model, is W0560 (exit code
//! unaffected). Z3 answers are cached under the per-user cache root.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use kryos_driver::{compile_file, BuildConfig, BuildMode, CapabilityMode, OutputType};
use kryos_lexer::{Lexer, TokenKind};
use kryos_verify::{find_z3, obligations, run_obligation, ModelValue, ObligationKind, ProofCache, SolverConfig, Verdict};

pub struct VerifyOptions {
    pub timeout_ms: u64,
    pub json: bool,
    pub cap_mode: CapabilityMode,
}

#[derive(Clone)]
struct Contract {
    text: String,
    line: u32,
}

#[derive(Default)]
struct FnContracts {
    line: u32,
    requires: Vec<Contract>,
    ensures: Vec<Contract>,
    invariants: Vec<Contract>,
}

struct Row {
    function: String,
    kind: ObligationKind,
    contract: String,
    line: u32,
    status: Status,
    counterexample: Vec<(String, ModelValue)>,
    reason: Option<String>,
    /// Refuted from values only invariants or callee contracts fix.
    relative: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Proved,
    Unknown,
    Refuted,
}

fn line_of(src: &str, offset: usize) -> u32 {
    src[..offset.min(src.len())].bytes().filter(|b| *b == b'\n').count() as u32 + 1
}

/// Every top-level function of the file with its contracts in source
/// order, read from tokens (comments and strings cannot fake one).
fn scan(src: &str) -> HashMap<String, FnContracts> {
    let toks = Lexer::new(src, 0).tokenize();
    let mut fns: HashMap<String, FnContracts> = HashMap::new();
    let mut pending: Vec<(bool, Contract)> = Vec::new();
    let mut current: Option<String> = None;
    let mut depth = 0i32;
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        match t.kind {
            TokenKind::LBrace => depth += 1,
            TokenKind::RBrace => depth -= 1,
            TokenKind::Fn if depth == 0 => {
                if let Some(name) = toks.get(i + 1).filter(|n| n.kind == TokenKind::Ident) {
                    let e = fns.entry(name.text.clone()).or_default();
                    e.line = line_of(src, t.span.start as usize);
                    for (is_req, c) in pending.drain(..) {
                        if is_req { e.requires.push(c) } else { e.ensures.push(c) }
                    }
                    current = Some(name.text.clone());
                }
            }
            TokenKind::At => {
                let word = toks.get(i + 1).map(|n| n.text.as_str()).unwrap_or("");
                if matches!(word, "requires" | "ensures" | "invariant") && toks.get(i + 2).is_some_and(|n| n.kind == TokenKind::LParen) {
                    let mut parens = 0;
                    let mut j = i + 2;
                    while j < toks.len() {
                        match toks[j].kind {
                            TokenKind::LParen => parens += 1,
                            TokenKind::RParen => {
                                parens -= 1;
                                if parens == 0 {
                                    break;
                                }
                            }
                            TokenKind::Eof => break,
                            _ => {}
                        }
                        j += 1;
                    }
                    let end = toks.get(j).map(|c| c.span.end as usize).unwrap_or(src.len()).min(src.len());
                    let c = Contract { text: src[t.span.start as usize..end].to_string(), line: line_of(src, t.span.start as usize) };
                    if word == "invariant" {
                        if let Some(f) = current.as_ref().and_then(|n| fns.get_mut(n)) {
                            f.invariants.push(c);
                        }
                    } else {
                        pending.push((word == "requires", c));
                    }
                    i = j;
                }
            }
            _ => {}
        }
        i += 1;
    }
    fns
}

fn kind_name(k: ObligationKind) -> &'static str {
    match k {
        ObligationKind::RequiresAtCall => "requires-at-call",
        ObligationKind::Ensures => "ensures",
        ObligationKind::InvariantEntry => "invariant-entry",
        ObligationKind::InvariantPreserved => "invariant-preserved",
    }
}

fn status_name(s: Status) -> &'static str {
    match s {
        Status::Proved => "proved",
        Status::Refuted => "refuted",
        Status::Unknown => "unknown",
    }
}

/// (the contract, where it is checked): "`@ensures(..)` of `f`" and
/// " on entry to the loop".
fn what(r: &Row, callee: Option<&str>) -> (String, String) {
    match r.kind {
        ObligationKind::Ensures => (format!("`{}` of `{}`", r.contract, r.function), String::new()),
        ObligationKind::RequiresAtCall => match callee {
            Some(c) if !r.contract.is_empty() => (format!("`{}` of `{c}`", r.contract), format!(" at a call in `{}`", r.function)),
            _ => (format!("the `@requires` of the calls in `{}`", r.function), String::new()),
        },
        ObligationKind::InvariantEntry => (format!("`{}` in `{}`", r.contract, r.function), " on entry to the loop".to_string()),
        ObligationKind::InvariantPreserved => (format!("`{}` in `{}`", r.contract, r.function), " after an iteration".to_string()),
    }
}

fn at(file: &str, line: u32) -> String {
    if line == 0 { file.to_string() } else { format!("{file}:{line}") }
}

fn entry_file(path: &str) -> Result<PathBuf, String> {
    let p = Path::new(path);
    if p.is_file() {
        return Ok(p.to_path_buf());
    }
    let main = p.join("src").join("main.kry");
    if p.is_dir() && main.is_file() {
        return Ok(main);
    }
    Err(format!("--verify needs a .kry file or a project with src/main.kry, not `{path}`"))
}

/// Returns whether any contract was refuted.
pub fn execute(path: &str, opts: &VerifyOptions) -> Result<bool, String> {
    let file = entry_file(path)?;
    let src = std::fs::read_to_string(&file).map_err(|e| format!("cannot read `{}`: {e}", file.display()))?;
    let decls = scan(&src);
    let shown = file.display().to_string();

    let config = BuildConfig {
        input: file.to_string_lossy().to_string(),
        output: None,
        mode: BuildMode::Debug,
        output_type: OutputType::Mir,
        target: None,
        capabilities: Vec::new(),
        verbose: false,
        skip_ownership: false,
        lto: false,
        debug_info: false,
        // The lowering cache holds contract-free MIR.
        use_cache: false,
        split_async_awaits: true,
        strict_capabilities: matches!(opts.cap_mode, CapabilityMode::Strict),
        capability_mode: opts.cap_mode,
    };
    kryos_mir::set_verify_contracts(true);
    kryos_mir::debug_lines::request_debug_instrument(true);
    let compiled = compile_file(&file, &config);
    kryos_mir::debug_lines::request_debug_instrument(false);
    kryos_mir::set_verify_contracts(false);
    if !compiled.success {
        return Err("--verify: the program did not compile with its contracts".to_string());
    }
    let mir = compiled.mir.ok_or("--verify: no MIR was produced")?;

    let cache = kryos_driver::build_cache::smt_proof_cache().map(|(dir, key)| ProofCache { dir, key });
    let solver = SolverConfig { z3: find_z3(), timeout_ms: opts.timeout_ms, cache };
    let mut rows: Vec<(Row, Option<String>)> = Vec::new();
    let mut fos = obligations(&mir, &[]);
    fos.sort_by_key(|f| decls.get(&f.function).map_or(u32::MAX, |d| d.line));
    // A scanned function with contracts that produced no obligations
    // (a generic function is lowered only per instance).
    let mut unseen: Vec<(&String, &FnContracts)> = decls
        .iter()
        .filter(|(n, d)| !(d.requires.is_empty() && d.ensures.is_empty() && d.invariants.is_empty()) && !fos.iter().any(|f| &f.function == *n))
        .collect();
    unseen.sort_by_key(|(_, d)| d.line);
    for (name, d) in unseen {
        let mine = d.ensures.iter().chain(&d.invariants).chain(&d.requires);
        for c in mine {
            let reason = format!("no code was generated for `{name}` to check (a generic function is checked only through its instances)");
            let row = Row { function: name.clone(), kind: ObligationKind::Ensures, contract: c.text.clone(), line: c.line, status: Status::Unknown, counterexample: Vec::new(), reason: Some(reason), relative: false };
            rows.push((row, None));
        }
    }
    let outside = FnContracts::default();
    for fo in fos {
        let scanned = decls.get(&fo.function);
        let own = scanned.unwrap_or(&outside);
        if scanned.is_none() && fo.has_own {
            // Methods, closures, generic instances and imported functions:
            // their contract text is not in this file's scan, so they are
            // reported, never dropped. Their calls' @requires are checked.
            let line = fo.items.iter().find_map(|o| o.line).unwrap_or(0);
            let reason = format!("--verify checks the contracts of the top-level functions of the file it is given; `{}` is a method, closure, generic instance or imported function", fo.function);
            let row = Row { function: fo.function.clone(), kind: ObligationKind::Ensures, contract: "its contracts".to_string(), line, status: Status::Unknown, counterexample: Vec::new(), reason: Some(reason), relative: false };
            rows.push((row, None));
        }
        if let Some(why) = fo.unknown {
            let mut mine: Vec<(ObligationKind, Contract)> = own.ensures.iter().map(|c| (ObligationKind::Ensures, c.clone())).collect();
            mine.extend(own.invariants.iter().map(|c| (ObligationKind::InvariantPreserved, c.clone())));
            if mine.is_empty() {
                mine.push((ObligationKind::RequiresAtCall, Contract { text: String::new(), line: own.line }));
            }
            for (kind, c) in mine {
                let row = Row { function: fo.function.clone(), kind, contract: c.text, line: c.line, status: Status::Unknown, counterexample: Vec::new(), reason: Some(why.clone()), relative: false };
                rows.push((row, None));
            }
            continue;
        }
        for o in &fo.items {
            if scanned.is_none() && o.kind != ObligationKind::RequiresAtCall {
                continue;
            }
            let (contract, line) = match o.kind {
                ObligationKind::Ensures => own.ensures.get(o.contract_index).map(|c| (c.text.clone(), c.line)),
                ObligationKind::InvariantEntry | ObligationKind::InvariantPreserved => own.invariants.get(o.contract_index).map(|c| (c.text.clone(), c.line)),
                ObligationKind::RequiresAtCall => {
                    let text = o
                        .callee
                        .as_ref()
                        .and_then(|c| decls.get(c))
                        .and_then(|d| d.requires.get(o.contract_index))
                        .map(|c| c.text.clone())
                        .unwrap_or_else(|| format!("@requires #{}", o.contract_index + 1));
                    Some((text, o.line.unwrap_or(own.line)))
                }
            }
            .unwrap_or_else(|| (String::new(), own.line));
            let (status, counterexample, reason) = match run_obligation(o, &solver) {
                Verdict::Proved => (Status::Proved, Vec::new(), None),
                Verdict::Refuted(m) => (Status::Refuted, m, None),
                Verdict::Unknown(why) => (Status::Unknown, Vec::new(), Some(why)),
            };
            let row = Row { function: fo.function.clone(), kind: o.kind, contract, line, status, counterexample, reason, relative: o.relative };
            // One row per contract and place: several returns or paths keep
            // the worst answer.
            match rows.iter_mut().find(|(r, c)| r.function == row.function && r.kind == row.kind && r.contract == row.contract && r.line == row.line && *c == o.callee) {
                Some((r, _)) if row.status > r.status => *r = row,
                Some(_) => {}
                None => rows.push((row, o.callee.clone())),
            }
        }
    }

    let count = |s: Status| rows.iter().filter(|(r, _)| r.status == s).count();
    let (proved, refuted, unknown) = (count(Status::Proved), count(Status::Refuted), count(Status::Unknown));
    if opts.json {
        let items: Vec<serde_json::Value> = rows
            .iter()
            .map(|(r, _)| {
                let cex: serde_json::Map<String, serde_json::Value> = r
                    .counterexample
                    .iter()
                    .map(|(k, v)| {
                        let j = match v {
                            ModelValue::Int(i) => serde_json::json!(i),
                            ModelValue::Bool(b) => serde_json::json!(b),
                        };
                        (k.clone(), j)
                    })
                    .collect();
                serde_json::json!({
                    "function": r.function,
                    "kind": kind_name(r.kind),
                    "contract": r.contract,
                    "file": shown,
                    "line": r.line,
                    "status": status_name(r.status),
                    "counterexample": if r.status == Status::Refuted { serde_json::Value::Object(cex) } else { serde_json::Value::Null },
                    "reason": r.reason,
                })
            })
            .collect();
        println!("{}", serde_json::Value::Array(items));
    } else {
        for (r, callee) in &rows {
            match r.status {
                Status::Refuted => {
                    let (subject, place) = what(r, callee.as_deref());
                    let verb = if r.relative { "is not proved" } else { "does not hold" };
                    eprintln!("error[E0560]: {subject} {verb}{place}");
                    eprintln!("  --> {}", at(&shown, r.line));
                    if !r.counterexample.is_empty() {
                        let vals: Vec<String> = r.counterexample.iter().map(|(k, v)| format!("{k} = {v}")).collect();
                        eprintln!("  = counterexample: {}", vals.join(", "));
                    }
                    if r.relative {
                        eprintln!("  = note: the counterexample is a state the loop invariants and callee contracts allow; strengthen them or fix the code");
                    }
                }
                Status::Unknown => {
                    let (subject, place) = what(r, callee.as_deref());
                    eprintln!("warning[W0560]: could not verify {subject}{place}: {}", r.reason.as_deref().unwrap_or("unknown"));
                    eprintln!("  --> {}", at(&shown, r.line));
                }
                Status::Proved => {}
            }
        }
    }
    if rows.is_empty() {
        eprintln!("verify: no contracts in {shown}");
    } else {
        eprintln!("verify: {proved} proved, {refuted} refuted, {unknown} unknown");
    }
    Ok(refuted > 0)
}
