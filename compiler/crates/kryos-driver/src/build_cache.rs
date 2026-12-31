//! Cross-build artifact cache.
//!
//! Stores the final compiled output (binary, object, or library) for each
//! `(source content, target triple, build mode, compiler version)` tuple so
//! that repeated `kryos build` invocations on the same source produce the
//! same artifact without generating code again (analysis still runs; see below).
//!
//! # Cache directory layout
//!
//! ```text
//! <cache_root>/
//!   build/
//!     <key>.bin      # the cached artifact, byte-for-byte
//!     <key>.meta     # one-line metadata: <length> <triple> <mode> <version>
//! ```
//!
//! `<cache_root>` is, in order of preference:
//! 1. The `KRYOS_CACHE_DIR` env var if set,
//! 2. `$XDG_CACHE_HOME/kryos`,
//! 3. `$HOME/.cache/kryos`,
//! 4. `%USERPROFILE%\AppData\Local\kryos`.
//!
//! With none of these there is no cache (never the working directory: a
//! project could ship a `.kryos-cache` holding artifacts of its choosing).
//!
//! # Key construction
//!
//! The cache key is `"{src_hash}-{ctx_hash}"`, two hex SHA-256 digests, where:
//! - `src_hash` is the SHA-256 of the build's INPUTS, framed as
//!   `"<byte length>\0<text>"`. The driver
//!   passes the root source text followed by the path and content hash of every
//!   module file the compile read (imported user modules and the stdlib files
//!   alike), so editing an imported module is a different key.
//! - `ctx_hash` is the same hash applied to the concatenation of
//!   `target_triple`, `build_mode`, `output_type`, `compiler_version`, and
//!   `pipeline` (the capability mode, the strict flag, the backend and its
//!   options, the stdlib directory).
//!
//! The cache is only ever consulted AFTER the capability checker (and every
//! other analysis pass) accepted the program in the mode the current build
//! asked for (LEDGER bypass class B8): a hit can speed a build up, never change
//! its verdict. Keying on the capability mode is defence in depth on top of
//! that, so an artifact built under `--capabilities-mode=permissive` is a
//! different entry from the same source built in the default mode.
//!
//! A cryptographic key matters: the inputs include module files a package
//! author writes, and with a 64-bit hash (used until v1.5 SEC-5) a crafted
//! module could be made to collide with another build's inputs and be handed
//! that build's artifact.
//!
//! Entries live in `build/v<SCHEMA_VERSION>/`, so an entry any older format
//! wrote is never read.
//!
//! # Failure semantics
//!
//! All cache operations are best-effort. Any I/O error is silently swallowed
//! at the boundary; the caller treats it as a cache miss and proceeds with
//! the normal build path. This keeps the cache strictly an optimization -
//! it can never make a build fail.

use std::env;
use std::fs;
use std::path::PathBuf;

// 2: the B8 fix (keyed on the capability mode too).
// 3: SEC-5, SHA-256 keys and a per-version entry directory.
const SCHEMA_VERSION: u32 = 3;

/// Build-time inputs that together identify a unique cache entry.
#[derive(Debug, Clone)]
pub struct CacheKey {
    src_hash: String,
    ctx_hash: String,
}

impl CacheKey {
    /// Build a cache key from the raw source text and the context strings
    /// that influence codegen. Pass in deterministic values for the context
    /// (target triple, normalised build mode, etc) - see `CacheContext`.
    ///
    /// `source` is the text that identifies the build's inputs: for a file build
    /// the driver passes the root source plus every module file the compile read
    /// (path and content hash), not the root source alone.
    pub fn new(source: &str, ctx: &CacheContext) -> Self {
        Self {
            src_hash: hash_str(source),
            ctx_hash: hash_str(&ctx.fingerprint()),
        }
    }

    /// Render the key as a stable directory-safe filename stem.
    pub fn as_filename(&self) -> String {
        format!("{}-{}", self.src_hash, self.ctx_hash)
    }
}

/// Everything *other* than source content that influences the produced
/// artifact. Anything missing here would let a stale entry be served.
#[derive(Debug, Clone)]
pub struct CacheContext<'a> {
    pub target_triple: &'a str,
    pub build_mode: &'a str,
    pub output_type: &'a str,
    pub compiler_version: &'a str,
    /// The rest of what decides what the pipeline accepts and emits, as one
    /// fingerprint built by the driver: the capability mode, the strict flag,
    /// the backend and its options, the stdlib directory.
    pub pipeline: &'a str,
}

impl<'a> CacheContext<'a> {
    fn fingerprint(&self) -> String {
        format!(
            "v{SCHEMA_VERSION}|{}|{}|{}|{}|{}",
            self.target_triple,
            self.build_mode,
            self.output_type,
            self.compiler_version,
            self.pipeline
        )
    }
}

/// Try to find an existing cached artifact for `key`. Returns the byte
/// contents on hit, `None` on miss or any I/O error.
pub fn lookup(key: &CacheKey) -> Option<Vec<u8>> {
    let root = entry_dir()?;
    let stem = key.as_filename();
    let bin_path = root.join(format!("{stem}.bin"));
    let meta_path = root.join(format!("{stem}.meta"));
    // We require both files to exist, otherwise the entry is incomplete
    // and unsafe to serve.
    if !bin_path.is_file() || !meta_path.is_file() {
        return None;
    }
    fs::read(&bin_path).ok()
}

/// Store `bytes` under `key` along with a small metadata file. Errors are
/// swallowed: a failed write just means the next build won't be a cache
/// hit, which is harmless.
pub fn store(key: &CacheKey, bytes: &[u8], ctx: &CacheContext) {
    let Some(root) = entry_dir() else {
        return;
    };
    if fs::create_dir_all(&root).is_err() {
        return;
    }
    let stem = key.as_filename();
    let bin_path = root.join(format!("{stem}.bin"));
    let meta_path = root.join(format!("{stem}.meta"));
    // Write artifact first; only write meta on success so a half-populated
    // entry is treated as a miss.
    if fs::write(&bin_path, bytes).is_err() {
        return;
    }
    let meta = format!("{} {}", bytes.len(), ctx.fingerprint());
    let _ = fs::write(&meta_path, meta);
}

/// Best-effort: wipe everything in the cache directory. Intended for the
/// `--no-cache` path and for tests.
pub fn purge_all() -> std::io::Result<()> {
    if let Some(root) = cache_root() {
        if root.is_dir() {
            fs::remove_dir_all(&root)?;
        }
    }
    Ok(())
}

/// Resolve the cache directory, creating *no* directories yet. Returns
/// `None` only if the platform exposes no writable home - vanishingly rare,
/// but we'd rather skip caching than panic.
fn cache_root() -> Option<PathBuf> {
    cache_root_from(|k| env::var(k).ok())
}

/// `cache_root` over an explicit environment lookup.
fn cache_root_from(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(explicit) = var("KRYOS_CACHE_DIR") {
        return Some(PathBuf::from(explicit).join("build"));
    }
    if let Some(xdg) = var("XDG_CACHE_HOME") {
        return Some(PathBuf::from(xdg).join("kryos").join("build"));
    }
    if let Some(home) = var("HOME") {
        return Some(PathBuf::from(home).join(".cache").join("kryos").join("build"));
    }
    // Windows fallback.
    if let Some(home) = var("USERPROFILE") {
        return Some(
            PathBuf::from(home)
                .join("AppData")
                .join("Local")
                .join("kryos")
                .join("build"),
        );
    }
    // No per-user location: no cache. A working-directory `.kryos-cache`
    // could have been put there by the project itself.
    None
}

/// Where this format's entries live: `<cache_root>/v<SCHEMA_VERSION>`.
fn entry_dir() -> Option<PathBuf> {
    Some(cache_root()?.join(format!("v{SCHEMA_VERSION}")))
}

/// Hex SHA-256 of `"<byte length>\0<s>"` (the length frames the text).
fn hash_str(s: &str) -> String {
    let framed = format!("{}\0{s}", s.len());
    kryos_package::sha256::sha256_hex(framed.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Tests that mutate `KRYOS_CACHE_DIR` must run serially because env vars
    // are process-global and `cargo test` defaults to a thread pool. Pure
    // key-derivation tests are unaffected and run in parallel.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn ctx<'a>() -> CacheContext<'a> {
        CacheContext {
            target_triple: "x86_64-unknown-linux-gnu",
            build_mode: "release",
            output_type: "binary",
            compiler_version: "2.2.0",
            pipeline: "cap=inferred|strict=false|backend=llvm",
        }
    }

    #[test]
    fn same_inputs_same_key() {
        let k1 = CacheKey::new("fn main() {}", &ctx());
        let k2 = CacheKey::new("fn main() {}", &ctx());
        assert_eq!(k1.as_filename(), k2.as_filename());
    }

    #[test]
    fn source_change_changes_key() {
        let k1 = CacheKey::new("fn main() {}", &ctx());
        let k2 = CacheKey::new("fn main() { 1 }", &ctx());
        assert_ne!(k1.as_filename(), k2.as_filename());
    }

    #[test]
    fn target_change_changes_key() {
        let c1 = ctx();
        let mut c2 = ctx();
        c2.target_triple = "aarch64-apple-darwin";
        let k1 = CacheKey::new("fn main() {}", &c1);
        let k2 = CacheKey::new("fn main() {}", &c2);
        assert_ne!(k1.as_filename(), k2.as_filename());
    }

    #[test]
    fn mode_change_changes_key() {
        let c1 = ctx();
        let mut c2 = ctx();
        c2.build_mode = "debug";
        let k1 = CacheKey::new("x", &c1);
        let k2 = CacheKey::new("x", &c2);
        assert_ne!(k1.as_filename(), k2.as_filename());
    }

    #[test]
    fn output_type_change_changes_key() {
        let c1 = ctx();
        let mut c2 = ctx();
        c2.output_type = "object";
        let k1 = CacheKey::new("x", &c1);
        let k2 = CacheKey::new("x", &c2);
        assert_ne!(k1.as_filename(), k2.as_filename());
    }

    #[test]
    fn pipeline_change_changes_key() {
        // B8: the same source built under another capability mode (or another
        // backend, or another stdlib) must not share an entry.
        let base = CacheKey::new("fn main() {}", &ctx()).as_filename();
        for other in [
            "cap=permissive|strict=false|backend=llvm",
            "cap=strict|strict=true|backend=llvm",
            "cap=inferred|strict=false|backend=cranelift",
            "cap=inferred|strict=false|backend=llvm|stdlib=/elsewhere",
        ] {
            let mut c = ctx();
            c.pipeline = other;
            assert_ne!(
                CacheKey::new("fn main() {}", &c).as_filename(),
                base,
                "pipeline `{other}` must change the key"
            );
        }
    }

    #[test]
    fn compiler_version_change_changes_key() {
        let c1 = ctx();
        let mut c2 = ctx();
        c2.compiler_version = "2.3.0";
        let k1 = CacheKey::new("x", &c1);
        let k2 = CacheKey::new("x", &c2);
        assert_ne!(k1.as_filename(), k2.as_filename());
    }

    #[test]
    fn roundtrip_via_tmpdir() {
        let _guard = ENV_LOCK.lock().unwrap();
        // Point the cache at a fresh temp dir so we don't trample the
        // user's real cache.
        let tmp = std::env::temp_dir().join(format!(
            "kryos-cache-test-roundtrip-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        std::env::set_var("KRYOS_CACHE_DIR", &tmp);

        let key = CacheKey::new("fn main() { 42 }", &ctx());
        assert!(lookup(&key).is_none(), "fresh cache should miss");

        let payload = b"\x7fELF FAKE ARTIFACT".to_vec();
        store(&key, &payload, &ctx());

        let got = lookup(&key).expect("should hit after store");
        assert_eq!(got, payload);

        // Different key should still miss.
        let other = CacheKey::new("fn main() { 43 }", &ctx());
        assert!(lookup(&other).is_none());

        // Cleanup.
        std::env::remove_var("KRYOS_CACHE_DIR");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn missing_meta_is_a_miss() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!(
            "kryos-cache-test-meta-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        std::env::set_var("KRYOS_CACHE_DIR", &tmp);

        // entry_dir() is <KRYOS_CACHE_DIR>/build/v<N>, so write directly there.
        let key = CacheKey::new("x", &ctx());
        let bin_dir = tmp.join("build").join(format!("v{SCHEMA_VERSION}"));
        fs::create_dir_all(&bin_dir).unwrap();
        let bin_path = bin_dir.join(format!("{}.bin", key.as_filename()));
        fs::write(&bin_path, b"orphan").unwrap();

        // No .meta file - should be treated as miss.
        assert!(lookup(&key).is_none());

        std::env::remove_var("KRYOS_CACHE_DIR");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn purge_clears_cache() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!(
            "kryos-cache-test-purge-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        std::env::set_var("KRYOS_CACHE_DIR", &tmp);

        let key = CacheKey::new("fn x() {}", &ctx());
        store(&key, b"bytes", &ctx());
        assert!(lookup(&key).is_some());

        purge_all().unwrap();
        assert!(lookup(&key).is_none());

        std::env::remove_var("KRYOS_CACHE_DIR");
        let _ = fs::remove_dir_all(&tmp);
    }

    fn is_hex(s: &str, n: usize) -> bool {
        s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit())
    }

    /// SEC-5: the key is two SHA-256 digests, not two 64-bit hashes.
    #[test]
    fn key_is_two_sha256_digests() {
        let name = CacheKey::new("fn main() {}", &ctx()).as_filename();
        let (src, ctx_part) = name.split_once('-').expect("src-ctx");
        assert!(is_hex(src, 64) && is_hex(ctx_part, 64), "not 256-bit: {name}");
        let framed = format!("12\0fn main() {{}}");
        assert_eq!(src, kryos_package::sha256::sha256_hex(framed.as_bytes()));
    }

    /// SEC-5: entries live under a directory named for the format version,
    /// so every entry an older format wrote is ignored, never read.
    #[test]
    fn entries_live_under_the_format_version_dir() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!("kryos-cache-test-ver-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        std::env::set_var("KRYOS_CACHE_DIR", &tmp);

        let key = CacheKey::new("fn v() {}", &ctx());
        store(&key, b"bytes", &ctx());
        let dir = tmp.join("build").join(format!("v{SCHEMA_VERSION}"));
        assert!(dir.join(format!("{}.bin", key.as_filename())).is_file());
        assert!(dir.join(format!("{}.meta", key.as_filename())).is_file());

        // A same-named entry outside the version dir (an older layout) is a miss.
        let other = CacheKey::new("fn w() {}", &ctx());
        fs::write(tmp.join("build").join(format!("{}.bin", other.as_filename())), b"old").unwrap();
        fs::write(tmp.join("build").join(format!("{}.meta", other.as_filename())), b"3 old").unwrap();
        assert!(lookup(&other).is_none());

        std::env::remove_var("KRYOS_CACHE_DIR");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// Security review C1: with no per-user cache location there is no
    /// cache. A `.kryos-cache` in the working directory is whatever the
    /// project (or a checked-out repo) put there, so serving it would hand
    /// out artifacts nobody on this machine built.
    #[test]
    fn no_user_cache_location_means_no_cache() {
        assert_eq!(cache_root_from(|_| None), None);
        let home = cache_root_from(|k| (k == "HOME").then(|| "/h".to_string()));
        assert_eq!(home, Some(PathBuf::from("/h").join(".cache").join("kryos").join("build")));
    }
}
