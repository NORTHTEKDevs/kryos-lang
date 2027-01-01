//! Runs one obligation through Z3 (`-in -smt2`, the query on stdin, no
//! shell) and reads back `sat` / `unsat` / anything else.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::cache;
use crate::encode::Obligation;

#[derive(Debug, Clone, PartialEq)]
pub enum ModelValue {
    Int(i64),
    Bool(bool),
}

impl std::fmt::Display for ModelValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ModelValue::Int(v) => write!(f, "{v}"),
            ModelValue::Bool(b) => write!(f, "{b}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Proved,
    /// A counterexample: (source parameter name, value).
    Refuted(Vec<(String, ModelValue)>),
    Unknown(String),
}

#[derive(Debug, Clone)]
pub struct SolverConfig {
    pub z3: Option<PathBuf>,
    pub timeout_ms: u64,
    /// None: no caching (no signing key, or no cache directory).
    pub cache: Option<cache::ProofCache>,
}

/// `KRYOS_Z3` when set, else `z3` on PATH. Only absolute paths count: a
/// relative `KRYOS_Z3` or PATH entry (`.`, or the empty entry a trailing
/// `;` makes) names the current directory, which may be the project being
/// checked, so a planted `z3` there would run.
pub fn find_z3() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("KRYOS_Z3").filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        return p.is_absolute().then_some(p);
    }
    let exe = if cfg!(windows) { "z3.exe" } else { "z3" };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(exe))
        .find(|p| p.is_file())
}

fn version(z3: &PathBuf) -> Result<String, String> {
    let out = Command::new(z3)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not run z3 at `{}`: {e}", z3.display()))?;
    let line = String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or("").trim().to_string();
    if !out.status.success() || line.is_empty() {
        return Err(format!("`{}` did not report a Z3 version", z3.display()));
    }
    Ok(line)
}

fn solve(z3: &PathBuf, query: &str, timeout_ms: u64) -> Result<String, String> {
    let hard = timeout_ms.div_ceil(1000) + 1;
    let mut child = Command::new(z3)
        .args(["-in", "-smt2", &format!("-t:{timeout_ms}"), &format!("-T:{hard}")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run z3 at `{}`: {e}", z3.display()))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(query.as_bytes()).map_err(|e| format!("could not send the query to z3: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("z3 did not finish: {e}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn first_line(output: &str) -> &str {
    output.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

fn parse_value(v: &str) -> Option<ModelValue> {
    if let Some(h) = v.strip_prefix("#x") {
        return u64::from_str_radix(h, 16).ok().map(|u| ModelValue::Int(u as i64));
    }
    if let Some(b) = v.strip_prefix("#b") {
        return u64::from_str_radix(b, 2).ok().map(|u| ModelValue::Int(u as i64));
    }
    match v {
        "true" => Some(ModelValue::Bool(true)),
        "false" => Some(ModelValue::Bool(false)),
        _ => None,
    }
}

/// `((p_a #x..) (p_b true))` -> values by symbol.
fn parse_model(output: &str) -> Vec<(String, ModelValue)> {
    let spaced = output.replace('(', " ( ").replace(')', " ) ");
    let toks: Vec<&str> = spaced.split_whitespace().collect();
    let mut out = Vec::new();
    for w in toks.windows(4) {
        if w[0] == "(" && w[3] == ")" && w[1] != "(" && w[2] != "(" {
            if let Some(v) = parse_value(w[2]) {
                out.push((w[1].to_string(), v));
            }
        }
    }
    out
}

fn verdict(o: &Obligation, output: &str) -> Verdict {
    match first_line(output) {
        "unsat" => Verdict::Proved,
        "sat" if o.approximate => Verdict::Unknown("the counterexample depends on a value --verify does not model".to_string()),
        "sat" => {
            let vals = parse_model(output);
            Verdict::Refuted(
                o.model_vars
                    .iter()
                    .filter_map(|(name, sym)| vals.iter().find(|v| &v.0 == sym).map(|v| (name.clone(), v.1.clone())))
                    .collect(),
            )
        }
        "unknown" | "timeout" => Verdict::Unknown("z3 gave up (timeout or unknown)".to_string()),
        "" => Verdict::Unknown("z3 produced no answer".to_string()),
        other => Verdict::Unknown(format!("z3 answered `{other}`")),
    }
}

pub fn run_obligation(o: &Obligation, cfg: &SolverConfig) -> Verdict {
    let Some(z3) = &cfg.z3 else {
        return Verdict::Unknown("z3 not found; install Z3 or set KRYOS_Z3 (an absolute path)".to_string());
    };
    let version = match version(z3) {
        Ok(v) => v,
        Err(e) => return Verdict::Unknown(e),
    };
    let key = cache::key(&version, &o.query);
    if let Some(c) = &cfg.cache {
        if let Some(output) = cache::load(c, &key) {
            return verdict(o, &output);
        }
    }
    let output = match solve(z3, &o.query, cfg.timeout_ms) {
        Ok(out) => out,
        Err(e) => return Verdict::Unknown(e),
    };
    let v = verdict(o, &output);
    if let (Some(c), Verdict::Proved | Verdict::Refuted(_)) = (&cfg.cache, &v) {
        cache::store(c, &key, &version, &output);
    }
    v
}
