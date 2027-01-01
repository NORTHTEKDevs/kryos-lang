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
//! # Entry integrity
//!
//! Every `.bin` is `<32-byte tag><artifact>`, the tag an HMAC-SHA256 over
//! the entry's name and the artifact under a per-user key. Whoever can write
//! the cache dir (a shared `KRYOS_CACHE_DIR`, another local account) still
//! cannot plant an artifact: an entry whose tag does not verify is a miss and
//! is deleted. The key is 32 random bytes in the user's CONFIG dir (see
//! `key_path_from`), never the cache dir, created owner-only on first use.
//! With no usable key nothing is stored and nothing is served. On Unix a key
//! file with any group or world permission is not usable (whoever can read it
//! can forge tags).
//!
//! Entry names are predictable, so a store never writes to one in place: it
//! writes a freshly created file (exclusive create, which fails on a planted
//! link instead of following it) and renames it over the entry, which replaces
//! a link rather than writing through it. An entry directory that is a
//! symlink, or on Unix one another user owns, is not used.
//!
//! # Failure semantics
//!
//! All cache operations are best-effort. Any I/O error is silently swallowed
//! at the boundary; the caller treats it as a cache miss and proceeds with
//! the normal build path. This keeps the cache strictly an optimization -
//! it can never make a build fail.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use ring::hmac;

// 2: the B8 fix (keyed on the capability mode too).
// 3: SEC-5, SHA-256 keys and a per-version entry directory.
// 4: v1.6 P0, every entry carries an HMAC tag under a per-user key.
const SCHEMA_VERSION: u32 = 4;

const KEY_LEN: usize = 32;
const TAG_LEN: usize = 32;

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
        frame(&[
            &format!("v{SCHEMA_VERSION}"),
            self.target_triple,
            self.build_mode,
            self.output_type,
            self.compiler_version,
            self.pipeline,
        ])
    }
}

/// Key text for a list of fields, each as `<byte length>:<text>`, so no
/// field's content (a path holding `|` or a newline) can shift into its
/// neighbour and make two different field lists read the same (review M7).
pub(crate) fn frame(fields: &[&str]) -> String {
    fields.iter().map(|f| format!("{}:{f}", f.len())).collect()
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
    let mac_key = existing_key()?;
    let mut bytes = fs::read(&bin_path).ok()?;
    let verified = bytes.len() >= TAG_LEN && {
        let (tag, payload) = bytes.split_at(TAG_LEN);
        hmac::verify(&mac_key, &tagged_message(&stem, payload), tag).is_ok()
    };
    if !verified {
        // Not written by this user's toolchain (or damaged): never served,
        // and removed so it is not read again.
        let _ = fs::remove_file(&bin_path);
        let _ = fs::remove_file(&meta_path);
        return None;
    }
    bytes.drain(..TAG_LEN);
    Some(bytes)
}

/// Store `bytes` under `key` along with a small metadata file. Errors are
/// swallowed: a failed write just means the next build won't be a cache
/// hit, which is harmless.
pub fn store(key: &CacheKey, bytes: &[u8], ctx: &CacheContext) {
    let Some(root) = entry_dir() else {
        return;
    };
    let Some(mac_key) = key_for_store() else {
        return;
    };
    // Judge an existing `build` dir before creating anything: create_dir_all
    // would otherwise make the version dir wherever a linked one points.
    let Some(build_dir) = root.parent() else {
        return;
    };
    if fs::symlink_metadata(build_dir).is_ok() && !is_real_dir(build_dir) {
        return;
    }
    if fs::create_dir_all(&root).is_err() || !is_real_dir(&root) || !is_real_dir(build_dir) {
        return;
    }
    let stem = key.as_filename();
    let bin_path = root.join(format!("{stem}.bin"));
    let meta_path = root.join(format!("{stem}.meta"));
    let tag = hmac::sign(&mac_key, &tagged_message(&stem, bytes));
    let mut entry = Vec::with_capacity(TAG_LEN + bytes.len());
    entry.extend_from_slice(tag.as_ref());
    entry.extend_from_slice(bytes);
    // Write artifact first; only write meta on success so a half-populated
    // entry is treated as a miss.
    if replace_file(&bin_path, &entry).is_err() {
        return;
    }
    let meta = format!("{} {}", bytes.len(), ctx.fingerprint());
    let _ = replace_file(&meta_path, meta.as_bytes());
}

/// A directory itself, not a symlink to one.
fn is_real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// Put `bytes` at `path` without ever opening `path`: write a new file beside
/// it and rename that over it (review R1).
fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp{}-{n}", std::process::id()));
    let result = write_new(&tmp, bytes, false)
        .and_then(|()| check_dir_owner(path, &tmp))
        .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// On Unix the entry directory must belong to whoever owns the file this
/// process just created in it, i.e. to this user.
fn check_dir_owner(path: &Path, ours: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dir = path.parent().unwrap_or(Path::new("."));
        if fs::symlink_metadata(dir)?.uid() != fs::metadata(ours)?.uid() {
            return Err(std::io::Error::other("cache dir owned by another user"));
        }
    }
    let _ = (path, ours);
    Ok(())
}

/// What the tag covers: the entry's name, framed, then the artifact, so an
/// entry copied to another key's name does not verify.
fn tagged_message(stem: &str, payload: &[u8]) -> Vec<u8> {
    let mut m = format!("{}\0{stem}", stem.len()).into_bytes();
    m.extend_from_slice(payload);
    m
}

/// Where the per-user integrity key lives: `KRYOS_CACHE_KEY_FILE`, else the
/// user's config dir (`$XDG_CONFIG_HOME/kryos`, `%APPDATA%\kryos`,
/// `$HOME/.config/kryos`). Never the cache dir: whoever can write that is
/// exactly who the key keeps out.
fn key_path_from(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(explicit) = var("KRYOS_CACHE_KEY_FILE") {
        return Some(PathBuf::from(explicit));
    }
    let dir = var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| var("APPDATA").map(PathBuf::from))
        .or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(dir.join("kryos").join("cache.key"))
}

fn key_path() -> Option<PathBuf> {
    key_path_from(|k| env::var(k).ok())
}

/// The key, if one exists and is well formed (exactly `KEY_LEN` bytes).
fn existing_key() -> Option<hmac::Key> {
    read_key(&key_path()?)
}

fn read_key(path: &Path) -> Option<hmac::Key> {
    #[cfg(unix)]
    {
        // Review R5: a key anyone else can read is a key anyone can sign with.
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(path).ok()?.permissions().mode() & 0o077 != 0 {
            return None;
        }
    }
    let bytes = fs::read(path).ok()?;
    (bytes.len() == KEY_LEN).then(|| hmac::Key::new(hmac::HMAC_SHA256, &bytes))
}

/// The key for a store: the existing one, or a new random key when there
/// is no key file yet. A key file that exists but is malformed is left
/// alone and caching stays off.
fn key_for_store() -> Option<hmac::Key> {
    let path = key_path()?;
    if path.exists() {
        return read_key(&path);
    }
    let mut fresh = [0u8; KEY_LEN];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut fresh).ok()?;
    fs::create_dir_all(path.parent()?).ok()?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    write_new(&tmp, &fresh, true).ok()?;
    // Another process may have created the key meanwhile: keep theirs.
    if path.exists() || fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
    read_key(&path)
}

/// Create `path` (never an existing file or link: exclusive create), owner-only
/// on Unix, and write `bytes`; `sync` also flushes it to disk.
fn write_new(path: &Path, bytes: &[u8], sync: bool) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(bytes)?;
    if sync {
        f.sync_all()?;
    }
    Ok(())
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

/// Where `kryos check --verify` keeps Z3 answers: `smt/` beside the build
/// cache, under the same per-user root (never the project directory, which
/// could ship forged `unsat` answers).
/// The `--verify` proof cache: its directory and the per-user key that
/// signs its entries (the build cache's key, created if missing). None
/// when either is unavailable: the verifier then runs without a cache.
pub fn smt_proof_cache() -> Option<(PathBuf, hmac::Key)> {
    let dir = smt_cache_dir()?;
    Some((dir, key_for_store()?))
}

pub fn smt_cache_dir() -> Option<PathBuf> {
    Some(cache_root()?.parent()?.join("smt"))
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
        let _guard = lock();
        // A fresh temp cache and key so we don't trample the user's real ones.
        let (tmp, key_file) = isolated("roundtrip");

        let key = CacheKey::new("fn main() { 42 }", &ctx());
        assert!(lookup(&key).is_none(), "fresh cache should miss");

        let payload = b"\x7fELF FAKE ARTIFACT".to_vec();
        store(&key, &payload, &ctx());

        let got = lookup(&key).expect("should hit after store");
        assert_eq!(got, payload);

        // Different key should still miss.
        let other = CacheKey::new("fn main() { 43 }", &ctx());
        assert!(lookup(&other).is_none());

        release(&tmp, &key_file);
    }

    #[test]
    fn missing_meta_is_a_miss() {
        let _guard = lock();
        let (tmp, key_file) = isolated("meta");

        // A properly tagged artifact with no .meta beside it is still a miss.
        let key = CacheKey::new("x", &ctx());
        store(&key, b"orphan", &ctx());
        fs::remove_file(bin_path(&tmp, &key).with_extension("meta")).unwrap();
        assert!(lookup(&key).is_none());

        release(&tmp, &key_file);
    }

    #[test]
    fn purge_clears_cache() {
        let _guard = lock();
        let (tmp, key_file) = isolated("purge");

        let key = CacheKey::new("fn x() {}", &ctx());
        store(&key, b"bytes", &ctx());
        assert!(lookup(&key).is_some());

        purge_all().unwrap();
        assert!(lookup(&key).is_none());

        release(&tmp, &key_file);
    }

    /// One failing env test must not poison the lock for the rest.
    fn lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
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
        let framed = "12\0fn main() {}";
        assert_eq!(src, kryos_package::sha256::sha256_hex(framed.as_bytes()));
    }

    /// SEC-5: entries live under a directory named for the format version,
    /// so every entry an older format wrote is ignored, never read.
    #[test]
    fn entries_live_under_the_format_version_dir() {
        let _guard = lock();
        let (tmp, key_file) = isolated("ver");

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

        release(&tmp, &key_file);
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

    /// A temp cache dir and a temp key file outside it, both set in the env.
    fn isolated(name: &str) -> (PathBuf, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("kryos-cache-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let key = std::env::temp_dir().join(format!("kryos-cache-key-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&key);
        fs::create_dir_all(&key).unwrap();
        let key_file = key.join("cache.key");
        std::env::set_var("KRYOS_CACHE_DIR", &tmp);
        std::env::set_var("KRYOS_CACHE_KEY_FILE", &key_file);
        (tmp, key_file)
    }

    fn release(tmp: &Path, key_file: &Path) {
        std::env::remove_var("KRYOS_CACHE_DIR");
        std::env::remove_var("KRYOS_CACHE_KEY_FILE");
        let _ = fs::remove_dir_all(tmp);
        let _ = fs::remove_dir_all(key_file.parent().unwrap());
    }

    fn bin_path(tmp: &std::path::Path, key: &CacheKey) -> PathBuf {
        tmp.join("build").join(format!("v{SCHEMA_VERSION}")).join(format!("{}.bin", key.as_filename()))
    }

    /// Security audit C1: anyone who can write the cache dir must not be
    /// able to plant an artifact. A changed entry is a miss and is removed.
    #[test]
    fn a_tampered_entry_is_a_miss_and_is_removed() {
        let _guard = lock();
        let (tmp, key_file) = isolated("tamper");
        let key = CacheKey::new("fn t() {}", &ctx());
        store(&key, b"GOOD ARTIFACT", &ctx());
        assert_eq!(lookup(&key).as_deref(), Some(&b"GOOD ARTIFACT"[..]));

        let path = bin_path(&tmp, &key);
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&path, &bytes).unwrap();
        assert!(lookup(&key).is_none(), "a tampered entry was served");
        assert!(!path.exists(), "a tampered entry was left behind");

        // A planted entry written as plain bytes (the old format) is a miss too.
        fs::write(&path, b"EVIL ARTIFACT").unwrap();
        assert!(lookup(&key).is_none(), "a planted untagged entry was served");
        release(&tmp, &key_file);
    }

    /// An entry tagged under another key (another user's) is a miss, and
    /// so is an entry copied to another key's name.
    #[test]
    fn an_entry_from_another_key_or_name_is_a_miss() {
        let _guard = lock();
        let (tmp, key_file) = isolated("otherkey");
        let k1 = CacheKey::new("fn a() {}", &ctx());
        let k2 = CacheKey::new("fn b() {}", &ctx());
        store(&k1, b"A", &ctx());
        fs::copy(bin_path(&tmp, &k1), bin_path(&tmp, &k2)).unwrap();
        let meta = |k: &CacheKey| bin_path(&tmp, k).with_extension("meta");
        fs::copy(meta(&k1), meta(&k2)).unwrap();
        assert!(lookup(&k2).is_none(), "an entry renamed to another key was served");

        fs::write(&key_file, [7u8; 32]).unwrap();
        assert!(lookup(&k1).is_none(), "an entry tagged under another key was served");
        release(&tmp, &key_file);
    }

    /// No usable key: nothing is stored and nothing is served.
    #[test]
    fn an_unusable_key_means_no_cache() {
        let _guard = lock();
        let (tmp, key_file) = isolated("badkey");
        fs::write(&key_file, b"short").unwrap();
        let key = CacheKey::new("fn k() {}", &ctx());
        store(&key, b"bytes", &ctx());
        assert!(!bin_path(&tmp, &key).exists(), "stored without a usable key");
        assert!(lookup(&key).is_none());
        assert_eq!(fs::read(&key_file).unwrap(), b"short", "an existing key file is never overwritten");
        release(&tmp, &key_file);
    }

    /// The key is created on first use: 32 bytes, owner-only on Unix.
    #[test]
    fn the_key_is_created_on_first_store() {
        let _guard = lock();
        let (tmp, key_file) = isolated("newkey");
        let key = CacheKey::new("fn n() {}", &ctx());
        store(&key, b"bytes", &ctx());
        assert_eq!(fs::read(&key_file).unwrap().len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "key file mode {mode:o}");
        }
        assert_eq!(lookup(&key).as_deref(), Some(&b"bytes"[..]));
        release(&tmp, &key_file);
    }

    /// Review M7: a field holding the separator must not shift text into
    /// its neighbour and land on another build's key.
    #[test]
    fn a_separator_inside_a_field_does_not_collide() {
        let mut a = ctx();
        a.target_triple = "x|release";
        a.build_mode = "binary";
        let mut b = ctx();
        b.target_triple = "x";
        b.build_mode = "release|binary";
        assert_ne!(CacheKey::new("s", &a).as_filename(), CacheKey::new("s", &b).as_filename());
        assert_ne!(frame(&["a|b", "c"]), frame(&["a", "b|c"]));
        assert_ne!(frame(&["a\nb", "c"]), frame(&["a", "b\nc"]));
        assert_ne!(frame(&["ab", ""]), frame(&["a", "b"]));
    }

    /// Review R1: an entry path is predictable, so whoever can write the
    /// cache dir can put a link there. A store must replace the link, never
    /// write through it into the file it points at.
    #[test]
    fn a_store_never_writes_through_a_hard_link_at_the_entry_path() {
        let _guard = lock();
        let (tmp, key_file) = isolated("hardlink");
        let key = CacheKey::new("fn h() {}", &ctx());
        let bin = bin_path(&tmp, &key);
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        let victim = key_file.parent().unwrap().join("victim.txt");
        fs::write(&victim, b"VICTIM").unwrap();
        fs::hard_link(&victim, &bin).unwrap();
        fs::hard_link(&victim, bin.with_extension("meta")).unwrap();
        store(&key, b"ARTIFACT", &ctx());
        assert_eq!(fs::read(&victim).unwrap(), b"VICTIM", "the store wrote through a hard link");
        assert_eq!(lookup(&key).as_deref(), Some(&b"ARTIFACT"[..]));
        release(&tmp, &key_file);
    }

    #[cfg(unix)]
    #[test]
    fn a_store_never_writes_through_a_symlink_at_the_entry_path() {
        let _guard = lock();
        let (tmp, key_file) = isolated("symlink");
        let key = CacheKey::new("fn s() {}", &ctx());
        let bin = bin_path(&tmp, &key);
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        let victim = key_file.parent().unwrap().join("victim.txt");
        fs::write(&victim, b"VICTIM").unwrap();
        std::os::unix::fs::symlink(&victim, &bin).unwrap();
        std::os::unix::fs::symlink(&victim, bin.with_extension("meta")).unwrap();
        store(&key, b"ARTIFACT", &ctx());
        assert_eq!(fs::read(&victim).unwrap(), b"VICTIM", "the store wrote through a symlink");
        release(&tmp, &key_file);
    }

    /// A cache dir that is a symlink (planted in a shared location) is not
    /// used: nothing lands where it points.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_entry_dir_is_not_used() {
        let _guard = lock();
        let (tmp, key_file) = isolated("symdir");
        let elsewhere = key_file.parent().unwrap().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::create_dir_all(tmp.join("build")).unwrap();
        let dir = tmp.join("build").join(format!("v{SCHEMA_VERSION}"));
        std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
        let key = CacheKey::new("fn d() {}", &ctx());
        store(&key, b"ARTIFACT", &ctx());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0, "stored through a symlinked dir");
        assert!(lookup(&key).is_none());
        release(&tmp, &key_file);
    }

    /// Review R5: a key others can read lets them forge tags, so a key file
    /// with any group or world permission turns the cache off.
    #[cfg(unix)]
    #[test]
    fn a_key_readable_by_others_means_no_cache() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = lock();
        let (tmp, key_file) = isolated("openkey");
        fs::write(&key_file, [9u8; 32]).unwrap();
        fs::set_permissions(&key_file, fs::Permissions::from_mode(0o644)).unwrap();
        let key = CacheKey::new("fn o() {}", &ctx());
        store(&key, b"bytes", &ctx());
        assert!(!bin_path(&tmp, &key).exists(), "stored under a key others can read");
        assert!(lookup(&key).is_none());
        release(&tmp, &key_file);
    }

    /// Generalization probe: a `build` dir that is a link (a junction on
    /// Windows, a symlink elsewhere) gets nothing created through it, not even
    /// the empty version directory.
    #[test]
    fn a_linked_build_dir_gets_nothing_created_through_it() {
        let _guard = lock();
        let (tmp, key_file) = isolated("linkbuild");
        let elsewhere = key_file.parent().unwrap().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::create_dir_all(&tmp).unwrap();
        let link = tmp.join("build");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&elsewhere)
            .output()
            .unwrap()
            .status
            .success());
        let key = CacheKey::new("fn j() {}", &ctx());
        store(&key, b"ARTIFACT", &ctx());
        let made: Vec<_> = fs::read_dir(&elsewhere).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(made.is_empty(), "created through a linked build dir: {made:?}");
        release(&tmp, &key_file);
    }

    #[test]
    fn the_key_lives_in_the_config_dir_not_the_cache_dir() {
        let xdg = key_path_from(|k| (k == "XDG_CONFIG_HOME").then(|| "/c".to_string()));
        assert_eq!(xdg, Some(PathBuf::from("/c").join("kryos").join("cache.key")));
        let home = key_path_from(|k| (k == "HOME").then(|| "/h".to_string()));
        assert_eq!(home, Some(PathBuf::from("/h").join(".config").join("kryos").join("cache.key")));
        assert_eq!(key_path_from(|_| None), None);
    }
}
