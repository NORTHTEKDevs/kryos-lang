//! Content-addressed cache of definite Z3 answers:
//! `<dir>/<sha256(z3 version line + "\n" + query)>.json` holds the solver's
//! raw output, re-parsed on a hit. Only `sat` / `unsat` answers are stored.

use std::path::{Path, PathBuf};

pub(crate) fn key(version: &str, query: &str) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, format!("{version}\n{query}").as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn file(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.json"))
}

pub(crate) fn load(dir: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(file(dir, key)).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("output")?.as_str().map(str::to_string)
}

/// Best effort: a cache that cannot be written only costs a re-run.
pub(crate) fn store(dir: &Path, key: &str, version: &str, output: &str) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let body = serde_json::json!({ "z3": version, "output": output }).to_string();
    let tmp = dir.join(format!("{key}.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, file(dir, key)).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}
