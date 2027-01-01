//! Content-addressed cache of definite Z3 answers:
//! `<dir>/<sha256(z3 version line + "\n" + query)>.json` holds the solver's
//! raw output, re-parsed on a hit. Only `sat` / `unsat` answers are stored.
//!
//! Each entry carries an HMAC-SHA256 tag over its key and output, under a
//! per-user key kept outside the cache directory (the build cache's key):
//! anyone who can write the directory could otherwise turn a refuted
//! contract into `proved`. A missing or bad tag is a miss and the entry is
//! deleted.

use std::path::{Path, PathBuf};

use ring::hmac;

/// Where answers live and the key that signs them.
#[derive(Debug, Clone)]
pub struct ProofCache {
    pub dir: PathBuf,
    pub key: hmac::Key,
}

pub(crate) fn key(version: &str, query: &str) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, format!("{version}\n{query}").as_bytes());
    hex(d.as_ref())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn file(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.json"))
}

/// The signed text: the entry's own key binds the answer to its query, so
/// a valid entry cannot be copied under another query's name.
fn message(key: &str, output: &str) -> Vec<u8> {
    format!("kryos-smt-cache-v1\n{key}\n{output}").into_bytes()
}

pub(crate) fn load(cache: &ProofCache, key: &str) -> Option<String> {
    let path = file(&cache.dir, key);
    let text = std::fs::read_to_string(&path).ok()?;
    let checked = (|| {
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        let output = v.get("output")?.as_str()?.to_string();
        let tag = unhex(v.get("tag")?.as_str()?)?;
        hmac::verify(&cache.key, &message(key, &output), &tag).ok()?;
        Some(output)
    })();
    if checked.is_none() {
        let _ = std::fs::remove_file(&path);
    }
    checked
}

/// Best effort: a cache that cannot be written only costs a re-run.
pub(crate) fn store(cache: &ProofCache, key: &str, version: &str, output: &str) {
    if std::fs::create_dir_all(&cache.dir).is_err() {
        return;
    }
    let tag = hex(hmac::sign(&cache.key, &message(key, output)).as_ref());
    let body = serde_json::json!({ "z3": version, "output": output, "tag": tag }).to_string();
    let tmp = cache.dir.join(format!("{key}.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, file(&cache.dir, key)).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}
