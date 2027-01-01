//! Capability model - types and sets for compile-time capability enforcement.

use std::collections::HashSet;
use std::fmt;

use kryos_ast::Annotation;

/// All capabilities recognized by Kryos.
///
/// Capabilities are compile-time markers that restrict what a function, actor,
/// or scope is allowed to do. They cannot be widened at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    /// Network access (TCP, UDP, DNS). Coarse: grants every `net:*` sub-cap.
    Net,
    /// Network - HTTP(S) client/server only (`net:http`).
    NetHttp,
    /// Network - raw TCP / sockets / TLS (`net:tcp`).
    NetTcp,
    /// File I/O (read, write, seek, stat). Coarse: grants every `fs:*` sub-cap.
    /// Spelled `io` (legacy) or `fs`; both map here for back-compat.
    Io,
    /// Filesystem - read / stat only (`fs:read`).
    FsRead,
    /// Filesystem - write / create / mutate (`fs:write`).
    FsWrite,
    /// Foreign function interface - calling into C, Rust, etc.
    Ffi,
    /// Heavy computation (GPU dispatch, SIMD intrinsics).
    Compute,
    /// Cryptographic operations (hashing, signing, encrypting).
    Crypto,
    /// Process spawning (exec, fork).
    Process,
    /// Environment variable access.
    Env,
    /// Terminal control (raw mode, cursor, colors).
    Term,
    /// Database access (query, transaction).
    Db,
    /// System clock access (wall time, monotonic).
    Time,
    /// Special: grants every capability. Dangerous - should be audited.
    All,
}

impl Capability {
    /// Parse a capability name (case-insensitive) from an annotation argument.
    ///
    /// Sub-capabilities use a `family:scope` form (`net:http`, `fs:write`). The
    /// coarse families remain valid (`net`, `io`/`fs`) and grant all their
    /// sub-caps via [`Capability::satisfies`]. `io` and `fs` are aliases for the
    /// coarse filesystem capability (back-compat: `io` is the legacy spelling).
    pub fn from_str(s: &str) -> Option<Self> {
        // Capability names are single tokens, but the annotation tokenizer pads
        // the `:` sub-scope separator with spaces (`net : http`). Strip all
        // internal whitespace so both `net:http` and `net : http` parse.
        let normalized: String = s
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        match normalized.as_str() {
            "net" => Some(Self::Net),
            "net:http" => Some(Self::NetHttp),
            "net:tcp" => Some(Self::NetTcp),
            "io" | "fs" => Some(Self::Io),
            "fs:read" => Some(Self::FsRead),
            "fs:write" => Some(Self::FsWrite),
            "ffi" => Some(Self::Ffi),
            "compute" => Some(Self::Compute),
            "crypto" => Some(Self::Crypto),
            "process" => Some(Self::Process),
            "env" => Some(Self::Env),
            "term" => Some(Self::Term),
            "db" => Some(Self::Db),
            "time" => Some(Self::Time),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    /// All concrete coarse capabilities (excludes `All` and the `*:scope`
    /// sub-capabilities, which are always implied by their coarse family).
    pub fn all_concrete() -> &'static [Capability] {
        &[
            Self::Net,
            Self::Io,
            Self::Ffi,
            Self::Compute,
            Self::Crypto,
            Self::Process,
            Self::Env,
            Self::Term,
            Self::Db,
            Self::Time,
        ]
    }

    /// Whether holding `self` grants (is sufficient for) a `required` capability.
    ///
    /// Containment rules:
    /// - `All` satisfies everything.
    /// - An exact match satisfies.
    /// - A coarse family satisfies each of its sub-capabilities
    ///   (`net` ⊇ `net:http`/`net:tcp`, `io`/`fs` ⊇ `fs:read`/`fs:write`).
    /// - A sub-capability does NOT satisfy a sibling sub-cap or the coarse
    ///   family (`fs:read` does not grant `fs:write`, nor full `io`).
    pub fn satisfies(&self, required: &Capability) -> bool {
        use Capability::*;
        if *self == All || self == required {
            return true;
        }
        matches!(
            (self, required),
            (Net, NetHttp) | (Net, NetTcp) | (Io, FsRead) | (Io, FsWrite)
        )
    }

    /// Whether `self` and `other` share any access — symmetric containment.
    ///
    /// Used by the manifest `--deny` gate: denying a coarse family (`net`)
    /// must trip a function declaring only a sub-cap (`net:http`), and denying
    /// a sub-cap (`net:tcp`) must trip a function declaring the coarse family.
    pub fn overlaps(&self, other: &Capability) -> bool {
        self.satisfies(other) || other.satisfies(self)
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Net => "net",
            Self::NetHttp => "net:http",
            Self::NetTcp => "net:tcp",
            Self::Io => "io",
            Self::FsRead => "fs:read",
            Self::FsWrite => "fs:write",
            Self::Ffi => "ffi",
            Self::Compute => "compute",
            Self::Crypto => "crypto",
            Self::Process => "process",
            Self::Env => "env",
            Self::Term => "term",
            Self::Db => "db",
            Self::Time => "time",
            Self::All => "all",
        };
        write!(f, "{}", name)
    }
}

/// A set of capabilities for a scope.
///
/// If the set contains `All`, every capability check succeeds.
/// Otherwise, only explicitly granted capabilities are available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitySet {
    capabilities: HashSet<Capability>,
}

impl CapabilitySet {
    /// An empty capability set - no capabilities granted.
    pub fn empty() -> Self {
        Self {
            capabilities: HashSet::new(),
        }
    }

    /// Build a capability set from `@capabilities(...)` annotations.
    ///
    /// Scans the annotation list for annotations named `"capabilities"` and
    /// parses each argument as a capability name. Unknown names are silently
    /// ignored (the checker reports them as diagnostics separately).
    pub fn from_annotations(annotations: &[Annotation]) -> Self {
        let mut caps = HashSet::new();
        for ann in annotations {
            if ann.name == "capabilities" {
                for arg in &ann.args {
                    if let Some(cap) = Capability::from_str(arg) {
                        caps.insert(cap);
                    }
                }
            }
        }
        Self { capabilities: caps }
    }

    /// Check whether a specific capability is granted by exact match.
    ///
    /// Returns `true` if the set contains `cap` or contains `All`. This is the
    /// historical exact-membership test; for sub-capability containment
    /// (a coarse declaration granting a required sub-cap) use
    /// [`CapabilitySet::satisfies_required`].
    pub fn has(&self, cap: Capability) -> bool {
        self.capabilities.contains(&Capability::All) || self.capabilities.contains(&cap)
    }

    /// Check whether this set grants a `required` capability, honouring
    /// sub-capability containment (e.g. a declared coarse `net` satisfies a
    /// required `net:http`; `all` satisfies everything).
    pub fn satisfies_required(&self, required: &Capability) -> bool {
        self.capabilities.iter().any(|c| c.satisfies(required))
    }

    /// Whether any declared capability overlaps `cap` (symmetric containment).
    /// Used by the manifest `--deny` gate so denying `net` also trips `net:http`.
    pub fn overlaps_capability(&self, cap: Capability) -> bool {
        self.capabilities.iter().any(|c| c.overlaps(&cap))
    }

    /// Check whether `self` is a subset of `other`, honouring sub-capability
    /// containment: every capability in `self` must be satisfied by some
    /// capability in `other`. A coarse `net` in `other` therefore covers a
    /// `net:http` in `self`; `all` in `other` covers everything.
    pub fn is_subset_of(&self, other: &CapabilitySet) -> bool {
        self.capabilities.iter().all(|c| other.satisfies_required(c))
    }

    /// Compute the union of two capability sets.
    pub fn union(&self, other: &CapabilitySet) -> CapabilitySet {
        CapabilitySet {
            capabilities: self
                .capabilities
                .union(&other.capabilities)
                .copied()
                .collect(),
        }
    }

    /// Narrow the set by removing every capability that overlaps any of the
    /// `denied` capabilities. Used by `deny!(...)` blocks: denying coarse `net`
    /// removes `net`, `net:http`, and `net:tcp`; denying a sub-cap `net:http`
    /// removes `net:http` (and, conservatively, a coarse `net` that overlaps it).
    /// `all` is removed if anything is denied, since `all` overlaps everything.
    pub fn without(&self, denied: &[Capability]) -> CapabilitySet {
        CapabilitySet {
            capabilities: self
                .capabilities
                .iter()
                .filter(|c| !denied.iter().any(|d| c.overlaps(d)))
                .copied()
                .collect(),
        }
    }

    /// Iterate over the capabilities in this set.
    pub fn iter(&self) -> impl Iterator<Item = &Capability> {
        self.capabilities.iter()
    }

    /// Returns `true` if no capabilities are granted.
    pub fn is_empty(&self) -> bool {
        self.capabilities.is_empty()
    }

    /// Number of capabilities in the set.
    pub fn len(&self) -> usize {
        self.capabilities.len()
    }

    /// Insert a single capability.
    pub fn insert(&mut self, cap: Capability) {
        self.capabilities.insert(cap);
    }

    /// The excess capabilities that `self` has over `other`.
    ///
    /// Returns the set of capabilities present in `self` but not granted by `other`.
    pub fn excess_over(&self, other: &CapabilitySet) -> Vec<Capability> {
        let mut excess: Vec<Capability> = self
            .capabilities
            .iter()
            .filter(|c| !other.satisfies_required(c))
            .copied()
            .collect();
        excess.sort_by_key(|c| format!("{c}"));
        excess
    }
}

/// Self-heal actions that are prohibited because they would escalate capabilities.
pub const PROHIBITED_SELF_HEAL_ACTIONS: &[&str] = &[
    "add_capability",
    "widen_sandbox",
    "increase_budget",
    "remove_spawn_limit",
    "modify_annotations",
    "escalate_tier",
];

/// Check if a function/method name is a prohibited self-heal escalation.
pub fn is_escalation_action(name: &str) -> bool {
    PROHIBITED_SELF_HEAL_ACTIONS.contains(&name)
}

thread_local! {
    /// When set, `required_capability_for_builtin` also gates the raw-memory
    /// builtins. Off by default ON PURPOSE.
    ///
    /// These primitives fabricate and dereference pointers into memory the
    /// runtime owns, so unguarded they defeat capability attenuation outright:
    /// a tool granted ZERO authority can `str_to_ptr` a secret it was never
    /// given and walk it byte by byte (verified exploit:
    /// tests/security/cap_escape_raw_memory.kry).
    ///
    /// They cannot simply be added to the table below, because capability
    /// requirements PROPAGATE through the call graph and the stdlib is built
    /// on them -- `alloc` appears in 14 stdlib modules, `ptr_read_i64` in 7,
    /// `str_to_ptr` in crypto/db/fs/io/net. Gating them unconditionally makes
    /// `std::json::parse` demand `ffi` from every caller (measured), which
    /// "closes" the hole by making the language unusable.
    ///
    /// So the rule is a trusted-computing-base split: raw memory is gated at
    /// DIRECT USE IN USER CODE and the requirement does not propagate. The
    /// stdlib may use these internally; your program may not, unless it says
    /// `@capabilities(ffi)`. The driver switches this on for the ROOT module
    /// only -- see `check_raw_memory_direct`.
    static GATE_RAW_MEMORY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Raw-memory primitives: pointer fabrication and arbitrary dereference.
pub const RAW_MEMORY_BUILTINS: &[&str] = &[
    "alloc", "free_bytes", "ptr_read_i64", "ptr_write_i64", "ptr_byte_at",
    "ptr_set_byte", "str_to_ptr", "arr_to_ptr",
    // Ledger G4-N2: each of these turns an integer into an address it reads
    // or writes (`handle_to_str(4096)` is a str at address 4096, `buf_to_str`
    // reads `len` bytes at its first argument), or is a raw kernel call. They
    // are self-host and stdlib plumbing; in a user module they need `ffi`.
    "handle_to_str", "buf_to_str", "mem_copy", "mem_read_byte", "mem_write_byte",
    "mem_read_i64", "mem_write_i64", "str_data_ptr", "str_from_bytes",
    "syscall1", "syscall2", "syscall3", "syscall6",
    // 1.4.1: `str_byte_len` accepts an integer handle and reads the length
    // word at that address; it links now, so it is gated like `str_data_ptr`.
    "str_byte_len",
];

/// Run `f` with raw-memory gating enabled. Restores the previous value.
pub fn with_raw_memory_gate<T>(f: impl FnOnce() -> T) -> T {
    GATE_RAW_MEMORY.with(|g| g.set(true));
    let out = f();
    GATE_RAW_MEMORY.with(|g| g.set(false));
    out
}

thread_local! {
    /// Extra names the raw-memory gate treats exactly like
    /// [`RAW_MEMORY_BUILTINS`] for ONE scan: the names a user module imports
    /// from `std::ffi` (bypass class B3). `std::ffi` is the one stdlib module
    /// whose exports ARE the authority (`cstr`, `read_i8`, `dlopen` ...), not
    /// a safe API built on it, so the stdlib's exemption from the gate must
    /// not cover a user module that calls them.
    static GATE_RAW_MEMORY_NAMES: std::cell::RefCell<HashSet<String>> =
        std::cell::RefCell::new(HashSet::new());
}

/// [`with_raw_memory_gate`], additionally gating `extra_names` (see
/// `GATE_RAW_MEMORY_NAMES`). Clears the names afterwards.
pub fn with_raw_memory_gate_for<T>(extra_names: HashSet<String>, f: impl FnOnce() -> T) -> T {
    GATE_RAW_MEMORY_NAMES.with(|n| *n.borrow_mut() = extra_names);
    let out = with_raw_memory_gate(f);
    GATE_RAW_MEMORY_NAMES.with(|n| n.borrow_mut().clear());
    out
}

fn raw_memory_extra_gated(name: &str) -> bool {
    GATE_RAW_MEMORY_NAMES.with(|n| n.borrow().contains(name))
}

/// Stdlib-INTERNAL helpers that dereference an address their caller supplies
/// (`tensor::arr_data_ptr(header)` reads the word at `header + 32`,
/// `crypto::_bytes_to_hex(data, n)` hex-dumps `n` bytes at `data`). They are
/// not part of any module's API, but the flat namespace puts every helper an
/// import pulls in within reach of the importing program (`_` hides a name
/// from an explicit import list only), so in a user module a call to one is
/// raw memory like `ptr_byte_at` and needs `ffi`. Inside the stdlib they stay
/// ungated, as every other use of the primitives does.
/// `tests/stdlib_raw_exports.rs` fails if another stdlib function starts
/// dereferencing a parameter without being listed here or in
/// [`STD_FFI_EXPORTS`].
pub const STD_RAW_MEMORY_HELPERS: &[&str] = &["arr_data_ptr", "_bytes_to_hex"];

/// Every function `compiler/stdlib/ffi.kry` exports. Each hands its caller
/// raw memory or an arbitrary C call, and each is declared
/// `@capabilities(ffi)` there; `tests/std_ffi_exports.rs` keeps this list and
/// that file in step.
pub const STD_FFI_EXPORTS: &[&str] = &[
    "open", "sym", "close",
    "call0", "call1", "call2", "call3", "call4", "call5", "call6",
    "callv0", "callv1", "callv2", "callv3", "callv4", "callv_4f",
    "cstr", "from_ptr", "alloc", "free",
    "read_i8", "read_i16", "read_i32", "read_i64", "read_f32", "read_f64",
    "write_i8", "write_i16", "write_i32", "write_i64", "write_f32", "write_f64",
];

pub fn raw_memory_gated() -> bool {
    GATE_RAW_MEMORY.with(|g| g.get())
}

/// Every runtime-intrinsic builtin name the compiler recognizes - the union
/// of every capability-GATED name (`required_capability_for_builtin`'s
/// `Some(..)` arms), every AMBIENT (no-capability) name, and the raw-memory
/// primitives, mirrored from the type checker's own builtin registry
/// (`kryos-types/src/check.rs`'s `define_function` calls, which must be
/// exhaustive for the language to type-check at all - this list tracks that
/// existing source of truth rather than inventing a new one).
///
/// Used by the capability checker's fail-closed default (see
/// `resolve_direct_invoke_caps` in `checker.rs`) to distinguish "this callee
/// is a genuine compiler builtin, ambient or gated" from "this callee is an
/// unrecognized first-class fn-value (a local/parameter/container element)
/// whose authority cannot be assumed empty". Getting a name WRONG here is
/// one-sided: omitting an ambient builtin causes over-rejection (safe,
/// measurable), never a soundness hole - a gated name omitted here would
/// still be caught by `required_capability_for_builtin` at the same call
/// site regardless of this list's completeness.
const KNOWN_BUILTIN_NAMES: &[&str] = &[
    // Ambient, no capability (see `required_capability_for_builtin`'s
    // explicit `None` arms and its final wildcard).
    "println", "print", "eprintln", "len", "range", "Range", "to_string", "abs", "abs_f",
    "type_of", "parse_int", "parse_float", "str", "int", "float", "sqrt", "sin", "cos", "tan",
    "log", "log2", "log10", "pow", "floor", "ceil", "round", "min", "min_f", "max", "max_f",
    "assert", "assert_eq", "panic", "push", "pop", "sort", "reverse", "substr", "contains",
    "char_code", "byte_at", "char_from", "chr", "index_of", "starts_with", "ends_with", "trim",
    "to_upper", "to_lower", "replace", "split", "join", "keys", "exit", "abort", "time_now",
    "time_now_secs", "time_now_millis", "time_millis", "sleep", "sleep_ms", "file_exists",
    "args", "read_line", "__get_process_args", "__int_to_float", "__builtin_len",
    "__builtin_pop", "__builtin_push", "__builtin_range",
    // JSON constructors/accessors (own module, but callable as bare native
    // handles too - see the `json_stringify` vs `std::json::stringify` gotcha).
    "json_object", "json_array", "json_string", "json_number", "json_bool", "json_null",
    "json_get", "json_get_index", "json_set", "json_length", "json_type", "json_is_null",
    "json_to_int", "json_to_float", "json_to_str", "json_parse", "json_stringify",
    "map_has", "map_delete", "map_keys", "__builtin_map_has", "__builtin_map_has_str",
    "__builtin_map_delete", "__builtin_map_delete_str", "__builtin_map_keys",
    "__builtin_map_keys_str",
    // Buffer / base64 / regex / channel / coop / mutex / misc runtime plumbing
    // (all ambient - pure data transforms or in-process concurrency, not I/O).
    "buf_new", "buf_free", "buf_len", "buf_get_byte", "buf_set_byte", "buf_write_byte",
    "buf_write_bytes", "buf_write_str", "buf_write_zeros", "buf_write_i16_le",
    "buf_write_i32_le", "buf_write_i64_le", "buf_patch_i32_le", "buf_patch_i64_le", "buf_str",
    "buf_to_str", "base64_encode", "base64_decode", "base64url_to_hex", "hex_to_base64url",
    "regex_new", "regex_drop", "regex_match", "regex_find", "regex_find_end", "regex_find_pos",
    "regex_replace_all", "chan", "close_chan", "send", "recv", "chan_try_recv",
    "chan_is_closed", "chan_last_recv", "coop_spawn", "coop_yield", "coop_run", "coop_reset",
    "coop_order", "coop_record", "mutex_new", "mutex_lock", "mutex_unlock", "mutex_drop",
    "handle_to_str", "mem_copy", "mem_read_byte", "mem_write_byte", "mem_read_i64",
    "mem_write_i64", "str_data_ptr", "str_byte_len", "str_from_bytes",
    "wrapping_add", "wrapping_sub", "wrapping_mul", "add_overflows", "sub_overflows",
    "mul_overflows", "saturating_add", "saturating_sub", "saturating_mul",
    "syscall1", "syscall2", "syscall3", "syscall6",
    "dom_get_value", "dom_set_text", "alert", "canvas_clear", "canvas_fill_rect",
    // Gated builtins (`required_capability_for_builtin`'s `Some(..)` arms) - 
    // included here too so ONE membership test covers both.
    "file_read", "read_file", "path_exists", "is_file", "is_dir", "file_size", "list_dir",
    "walk_dir", "file_write", "write_file", "append_file", "buf_write_to_file", "create_dir",
    "remove_file", "remove_dir", "copy_file", "rename_file", "env_get", "env_set", "exec",
    "spawn_process", "http_get", "http_post", "http_request", "https_get", "fetch_text",
    "http2_get", "http2_post", "http2_request", "tcp_connect", "tcp_listen", "tcp_accept",
    "tcp_send", "tcp_recv", "tcp_close", "tcp_bind", "tcp_set_nonblocking", "tcp_try_accept",
    "tcp_try_recv", "tls_server_config", "tls_accept", "tls_send", "tls_recv", "tls_close",
    "uds_connect", "uds_bind", "uds_accept", "uds_send", "uds_recv", "uds_close", "pg_connect",
    "pg_exec", "pg_query", "pg_close", "ws_accept_key", "ws_encode_text", "ws_encode_binary",
    "ws_encode_close", "ws_encode_ping", "ws_encode_pong", "ws_unmask", "ws_read_frame",
    "term_clear", "term_raw_mode", "term_size", "sha256", "sha512", "sha1_hex", "sha1_base64",
    "hmac_sha256", "pbkdf2_sha256", "random_bytes", "ed25519_generate", "ed25519_public",
    "ed25519_sign", "ed25519_verify",
];

/// Whether `name` is ANY compiler-intrinsic builtin (ambient or gated) - 
/// see `KNOWN_BUILTIN_NAMES`. Includes the raw-memory primitives too.
pub fn is_known_builtin_name(name: &str) -> bool {
    KNOWN_BUILTIN_NAMES.contains(&name) || RAW_MEMORY_BUILTINS.contains(&name)
}

/// Map a bare builtin function name to its required capability.
///
/// This catches calls like `file_write("out.txt", data)` where the caller
/// doesn't use a qualified `std.io.write_file(...)` path.
///
/// Returns `None` for functions that don't require any capability
/// (e.g. `println`, `print`, `len`, `push`, `to_string`).
pub fn required_capability_for_builtin(name: &str) -> Option<Capability> {
    if raw_memory_gated() && (RAW_MEMORY_BUILTINS.contains(&name) || raw_memory_extra_gated(name)) {
        return Some(Capability::Ffi);
    }
    match name {
        // Filesystem - read / stat (fs:read)
        "file_read" | "read_file" => Some(Capability::FsRead),
        // `file_exists` is a documented global builtin (stat/existence probe) and
        // leaks the presence of secrets/config/other-user files; it belongs with
        // the other fs:read stat ops, which it was missing from (gate-enumeration gap).
        "path_exists" | "file_exists" | "is_file" | "is_dir" | "file_size" | "list_dir"
        | "walk_dir" => Some(Capability::FsRead),

        // Filesystem - write / create / mutate (fs:write). `append_file` (creates
        // and appends) and `buf_write_to_file` (writes a byte buffer to a path)
        // are real write authority that were UNGATED - a deny-by-default escape.
        "file_write" | "write_file" | "append_file" | "buf_write_to_file" | "create_dir"
        | "remove_file" | "remove_dir" | "copy_file" | "rename_file" => Some(Capability::FsWrite),

        // Process - running OTHER programs (exec/spawn) and reading/writing the
        // environment (which can exfiltrate secrets) are real authority.
        "env_get" | "env_set" | "exec" | "spawn_process" => Some(Capability::Process),

        // `exit` / `abort` terminate the CURRENT process. That is control flow,
        // not authority: it cannot read data, reach other systems, or escalate
        // -- it just stops. Gating it made strict-capabilities impractical
        // (every test assert-helper and CLI error path calls exit). Ambient,
        // like Rust's process::exit and WASI's proc_exit.
        "exit" | "abort" => None,

        // Network - HTTP(S) client/server (net:http). `http_request` /
        // `https_get` are real callable builtins that were UNGATED.
        // `fetch_text` is a convenience wrapper that calls `https_get` on native - 
        // identical outbound-HTTP authority under a different bare name the gate
        // never checked (SSRF/exfiltration escape). Gated with the rest of net:http.
        "http_get" | "http_post" | "http_request" | "https_get" | "fetch_text"
        | "http2_get" | "http2_post" | "http2_request" => Some(Capability::NetHttp),

        // Network - raw TCP / sockets / TLS / unix-domain sockets (net:tcp).
        // The non-blocking variants (tcp_bind/set_nonblocking/try_accept/
        // try_recv) are network authority too and were UNGATED.
        // `tcp_close` closes an OS socket fd - real net:tcp authority that was
        // ungated even though its siblings `tls_close`/`uds_close` were gated.
        "tcp_connect" | "tcp_listen" | "tcp_accept" | "tcp_send" | "tcp_recv" | "tcp_close"
        | "tcp_bind" | "tcp_set_nonblocking" | "tcp_try_accept" | "tcp_try_recv"
        | "tls_server_config" | "tls_accept" | "tls_send" | "tls_recv" | "tls_close"
        | "uds_connect" | "uds_bind" | "uds_accept" | "uds_send" | "uds_recv"
        | "uds_close" => Some(Capability::NetTcp),

        // Network - postgres wire + websocket framing helpers stay coarse `net`
        // (pg straddles connect+query; ws_* are pure byte (de)framing used by
        // net code). A coarse `net` declaration covers all of the above.
        "pg_connect" | "pg_exec" | "pg_query" | "pg_close"
        | "ws_accept_key" | "ws_encode_text" | "ws_encode_binary" | "ws_encode_close"
        | "ws_encode_ping" | "ws_encode_pong" | "ws_unmask" | "ws_read_frame" => Some(Capability::Net),

        // Terminal
        "term_clear" | "term_raw_mode" | "term_size" => Some(Capability::Term),

        // Crypto - hashing, key derivation, signing, key generation, and CSPRNG
        // bytes. All require `crypto`: signing/keygen (ed25519_*) is authority
        // over key material; hashing is gated for consistency + audit (you want
        // to KNOW when code does crypto). Previously only sha256/sha512/
        // random_bytes/hmac_sha256 were gated -- ed25519_sign/generate/public/
        // verify, pbkdf2, and the sha1 helpers were UNGATED, so an unannotated
        // function could sign or mint keys without declaring `crypto`.
        // (base64/hex encoders are pure data transforms, NOT crypto -- ungated.)
        "sha256" | "sha512" | "sha1_hex" | "sha1_base64" | "hmac_sha256"
        | "pbkdf2_sha256" | "random_bytes" | "ed25519_generate" | "ed25519_public"
        | "ed25519_sign" | "ed25519_verify" => Some(Capability::Crypto),

        // Time - reading the wall clock and pausing your OWN execution are
        // self-scoped: they cannot read your data, reach other systems, or
        // take unauthorized action, so they are ambient (not gated). An
        // agent that stalls is bounded by `@budget`, not a compile-time cap.
        // The `Capability::Time` variant is kept for a future deterministic-
        // execution / reproducible-clock mode, where it would re-gate these.
        "time_now" | "time_millis" | "sleep" => None,

        // println, print, eprintln, to_string, len, push, etc. - NO capability needed
        _ => None,
    }
}

/// The capability a RAW NATIVE runtime symbol requires, for an `extern { fn
/// kryos_<sym> }` call (`sym` is the name with the `kryos_` prefix already
/// stripped). The native symbol vocabulary is LARGER and spelled differently
/// from the language-builtin vocabulary [`required_capability_for_builtin`]
/// checks: natives carry a `_ks` (kryos-string ABI) suffix or a `builtin_`
/// prefix, and some use a different verb order (`dir_create` vs the builtin
/// `create_dir`, `file_remove` vs `remove_file`, `process_exec` vs `exec`).
/// Because a program can hand-declare `extern { fn kryos_process_exec_simple }`
/// and call it (marshalling args via the ungated `str_to_ptr`/`len`
/// primitives), mapping ONLY the builtin names left every authority-bearing
/// native ambient -- a full bypass of deny-by-default (arbitrary process
/// exec / fs write / outbound HTTP from a zero-capability `main`). This maps
/// the natives to the SAME authority as the builtin they back.
///
/// FAILS CLOSED (bypass class B4). The answer is, in order:
/// 1. the explicit per-symbol classification in [`crate::native_symbols`]
///    (every symbol the runtime exports is listed there, enforced by
///    `tests/native_symbols.rs`): `Ambient` -> `None`, `Requires(c)` -> `Some(c)`;
/// 2. the builtin-spelling derivation in [`spelled_native_symbol_capability`],
///    for a name the table does not list (a hand-declared host import spelled
///    like a builtin);
/// 3. otherwise `Some(Ffi)`. A native nobody classified used to be ambient
///    here (`_ => None`), which is how `kryos_ffi_cstr` + `kryos_ffi_read_i8`
///    read arbitrary memory from a program that declared nothing.
pub fn required_capability_for_native_symbol(sym: &str) -> Option<Capability> {
    match crate::native_symbols::classify_native_symbol(sym) {
        Some(crate::native_symbols::NativeClass::Ambient) => return None,
        Some(crate::native_symbols::NativeClass::Requires(c)) => return Some(c),
        None => {}
    }
    if let Some(c) = spelled_native_symbol_capability(sym) {
        return Some(c);
    }
    Some(Capability::Ffi)
}

/// The capability a native symbol's SPELLING maps to through the builtin
/// vocabulary, or `None` if the spelling maps to nothing. `None` is NOT
/// "ambient": [`required_capability_for_native_symbol`] fails closed on it.
/// Kept as a match so every gated spelling stays visible to
/// `tests/authority_surface_gate.sh`, which reads the arms of this file.
#[doc(hidden)]
pub fn spelled_native_symbol_capability(sym: &str) -> Option<Capability> {
    // 1. Exact language-builtin spelling (file_read, create_dir, exec, ...).
    if let Some(c) = required_capability_for_builtin(sym) {
        return Some(c);
    }
    // 2. Normalize the ABI-variant spellings and retry the builtin table: strip
    //    a `_ks` suffix and/or a `builtin_` prefix (http_request_ks -> http_request,
    //    https_get_ks -> https_get, tcp_connect_ks -> tcp_connect, builtin_http_get
    //    -> http_get, builtin_file_write -> file_write).
    let norm = sym.strip_suffix("_ks").unwrap_or(sym);
    let norm = norm.strip_prefix("builtin_").unwrap_or(norm);
    if norm != sym {
        if let Some(c) = required_capability_for_builtin(norm) {
            return Some(c);
        }
    }
    // 3. Native symbols whose name differs from the builtin (verb order /
    //    distinct spelling) and therefore never matched the table. These are the
    //    raw runtime entry points registered in the JIT (kryos-codegen-cranelift
    //    jit.rs) behind the documented fs/process/net builtins.
    match norm {
        // process - spawn/run other programs
        "process_exec" | "process_exec_simple" => Some(Capability::Process),
        // fs:write - create/remove/delete on disk
        "dir_create" | "dir_remove" | "file_remove" | "fs_delete" | "file_append" => {
            Some(Capability::FsWrite)
        }
        // fs:read - enumerate/stat on disk
        "dir_list" | "dir_walk" | "fs_exists" => Some(Capability::FsRead),
        // NOTE: `file_open` is NEUTRAL and stays ambient. Opening a file handle
        // (with a read/write/append mode arg) carries no authority by itself --
        // the actual read is `kryos_file_read` (fs:read) and the actual write is
        // `kryos_file_write` (fs:write), both gated above. Mapping file_open to
        // fs:read made std::fs::write_file / append_file (which open with a
        // WRITE mode) demand fs:read, so a caller declaring fs:write could not
        // use them at all (they were uncallable under every declaration,
        // including a shipped example).
        // net:http - the outbound-HTTP natives whose bare name isn't in the table
        "https_get" | "http_request" | "http2_get" | "http2_post" | "http2_request" => {
            Some(Capability::NetHttp)
        }
        // net:tcp - raw sockets / TLS / unix-domain sockets closing helpers whose
        // bare native name isn't in the table (their connect/send/recv siblings
        // normalize into the table above).
        "socket_close" | "tls_server_config" | "tls_accept" | "uds_accept" | "uds_close" => {
            Some(Capability::NetTcp)
        }
        // Genuine ambient plumbing (allocators, pointer/string helpers, stdout/
        // stderr/stdin, process_exit/argc/argv, file_close, socket handles) - 
        // no authority, stays ungated.
        _ => None,
    }
}

/// Map a stdlib module path prefix to its required capability.
///
/// For example, `std::net` requires `Net`, `std::io` requires `Io`, etc.
pub fn required_capability_for_path(segments: &[String]) -> Option<Capability> {
    if segments.len() < 2 || segments[0] != "std" {
        return None;
    }
    match segments[1].as_str() {
        "net" => Some(Capability::Net),
        "io" | "fs" => Some(Capability::Io),
        "ffi" => Some(Capability::Ffi),
        "compute" => Some(Capability::Compute),
        "crypto" => Some(Capability::Crypto),
        "process" => Some(Capability::Process),
        "env" => Some(Capability::Env),
        "term" => Some(Capability::Term),
        "db" => Some(Capability::Db),
        "time" => Some(Capability::Time),
        _ => None,
    }
}

/// Budget annotation value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub limit: u64,
}

impl Budget {
    /// Parse a `@budget(N)` annotation. Returns `None` if not a budget annotation
    /// or if the argument is not a valid integer.
    pub fn from_annotations(annotations: &[Annotation]) -> Option<Self> {
        for ann in annotations {
            if ann.name == "budget" {
                if let Some(arg) = ann.args.first() {
                    if let Ok(limit) = arg.parse::<u64>() {
                        return Some(Budget { limit });
                    }
                }
            }
        }
        None
    }
}

/// Sandbox annotation presence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sandbox {
    pub enabled: bool,
}

impl Sandbox {
    /// Check for `@sandbox` annotation presence.
    pub fn from_annotations(annotations: &[Annotation]) -> Self {
        let enabled = annotations.iter().any(|a| a.name == "sandbox");
        Sandbox { enabled }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kryos_errors::Span;

    fn make_annotation(name: &str, args: Vec<&str>) -> Annotation {
        Annotation {
            name: name.to_string(),
            args: args.into_iter().map(|s| s.to_string()).collect(),
            span: Span::DUMMY,
            expr: None,
        }
    }

    #[test]
    fn parse_capability_names() {
        assert_eq!(Capability::from_str("net"), Some(Capability::Net));
        assert_eq!(Capability::from_str("IO"), Some(Capability::Io));
        assert_eq!(Capability::from_str("Ffi"), Some(Capability::Ffi));
        assert_eq!(Capability::from_str("unknown"), None);
    }

    #[test]
    fn empty_set_has_nothing() {
        let set = CapabilitySet::empty();
        assert!(!set.has(Capability::Net));
        assert!(!set.has(Capability::Io));
        assert!(set.is_empty());
    }

    #[test]
    fn all_grants_everything() {
        let mut set = CapabilitySet::empty();
        set.insert(Capability::All);
        for cap in Capability::all_concrete() {
            assert!(set.has(*cap));
        }
    }

    #[test]
    fn from_annotations_basic() {
        let anns = vec![make_annotation("capabilities", vec!["net", "io"])];
        let set = CapabilitySet::from_annotations(&anns);
        assert!(set.has(Capability::Net));
        assert!(set.has(Capability::Io));
        assert!(!set.has(Capability::Ffi));
    }

    #[test]
    fn subset_checks() {
        let parent = {
            let anns = vec![make_annotation("capabilities", vec!["net", "io", "time"])];
            CapabilitySet::from_annotations(&anns)
        };
        let child = {
            let anns = vec![make_annotation("capabilities", vec!["net"])];
            CapabilitySet::from_annotations(&anns)
        };
        assert!(child.is_subset_of(&parent));
        assert!(!parent.is_subset_of(&child));
    }

    #[test]
    fn all_is_superset_of_everything() {
        let all = {
            let anns = vec![make_annotation("capabilities", vec!["all"])];
            CapabilitySet::from_annotations(&anns)
        };
        let some = {
            let anns = vec![make_annotation("capabilities", vec!["net", "io"])];
            CapabilitySet::from_annotations(&anns)
        };
        assert!(some.is_subset_of(&all));
        assert!(!all.is_subset_of(&some));
    }

    #[test]
    fn excess_over_reports_extras() {
        let parent = {
            let anns = vec![make_annotation("capabilities", vec!["net"])];
            CapabilitySet::from_annotations(&anns)
        };
        let child = {
            let anns = vec![make_annotation("capabilities", vec!["net", "io"])];
            CapabilitySet::from_annotations(&anns)
        };
        let excess = child.excess_over(&parent);
        assert_eq!(excess, vec![Capability::Io]);
    }

    #[test]
    fn budget_from_annotations() {
        let anns = vec![make_annotation("budget", vec!["1000"])];
        let budget = Budget::from_annotations(&anns);
        assert_eq!(budget, Some(Budget { limit: 1000 }));
    }

    #[test]
    fn sandbox_from_annotations() {
        let anns = vec![make_annotation("sandbox", vec![])];
        let sandbox = Sandbox::from_annotations(&anns);
        assert!(sandbox.enabled);

        let no_sandbox = Sandbox::from_annotations(&[]);
        assert!(!no_sandbox.enabled);
    }

    #[test]
    fn escalation_detection() {
        assert!(is_escalation_action("add_capability"));
        assert!(is_escalation_action("widen_sandbox"));
        assert!(is_escalation_action("escalate_tier"));
        assert!(!is_escalation_action("handle_error"));
        assert!(!is_escalation_action("process_data"));
    }

    #[test]
    fn required_capability_mapping() {
        let path = vec!["std".into(), "net".into(), "TcpStream".into()];
        assert_eq!(required_capability_for_path(&path), Some(Capability::Net));

        let path = vec!["std".into(), "io".into(), "File".into()];
        assert_eq!(required_capability_for_path(&path), Some(Capability::Io));

        let path = vec!["mylib".into(), "net".into()];
        assert_eq!(required_capability_for_path(&path), None);
    }

    #[test]
    fn builtin_filesystem_functions_require_fs_subcaps() {
        // Read / stat ops require fs:read.
        assert_eq!(
            required_capability_for_builtin("file_read"),
            Some(Capability::FsRead)
        );
        assert_eq!(
            required_capability_for_builtin("read_file"),
            Some(Capability::FsRead)
        );
        assert_eq!(
            required_capability_for_builtin("path_exists"),
            Some(Capability::FsRead)
        );
        assert_eq!(
            required_capability_for_builtin("list_dir"),
            Some(Capability::FsRead)
        );
        assert_eq!(
            required_capability_for_builtin("walk_dir"),
            Some(Capability::FsRead)
        );
        // Write / mutate ops require fs:write.
        assert_eq!(
            required_capability_for_builtin("file_write"),
            Some(Capability::FsWrite)
        );
        assert_eq!(
            required_capability_for_builtin("write_file"),
            Some(Capability::FsWrite)
        );
        assert_eq!(
            required_capability_for_builtin("create_dir"),
            Some(Capability::FsWrite)
        );
        assert_eq!(
            required_capability_for_builtin("remove_file"),
            Some(Capability::FsWrite)
        );
    }

    #[test]
    fn builtin_net_functions_require_net_subcaps() {
        // HTTP ops require net:http.
        assert_eq!(
            required_capability_for_builtin("http_get"),
            Some(Capability::NetHttp)
        );
        assert_eq!(
            required_capability_for_builtin("http_post"),
            Some(Capability::NetHttp)
        );
        // Raw socket ops require net:tcp.
        assert_eq!(
            required_capability_for_builtin("tcp_connect"),
            Some(Capability::NetTcp)
        );
        assert_eq!(
            required_capability_for_builtin("tcp_listen"),
            Some(Capability::NetTcp)
        );
    }

    #[test]
    fn parse_subcapability_names() {
        assert_eq!(Capability::from_str("net:http"), Some(Capability::NetHttp));
        assert_eq!(Capability::from_str("NET:HTTP"), Some(Capability::NetHttp));
        assert_eq!(Capability::from_str("net:tcp"), Some(Capability::NetTcp));
        assert_eq!(Capability::from_str("fs:read"), Some(Capability::FsRead));
        assert_eq!(Capability::from_str("fs:write"), Some(Capability::FsWrite));
        // Coarse aliases: both `io` (legacy) and `fs` map to the coarse fs cap.
        assert_eq!(Capability::from_str("io"), Some(Capability::Io));
        assert_eq!(Capability::from_str("fs"), Some(Capability::Io));
        // Unknown scope is rejected.
        assert_eq!(Capability::from_str("net:bogus"), None);
        assert_eq!(Capability::from_str("fs:append"), None);
    }

    #[test]
    fn subcapability_display() {
        assert_eq!(Capability::NetHttp.to_string(), "net:http");
        assert_eq!(Capability::NetTcp.to_string(), "net:tcp");
        assert_eq!(Capability::FsRead.to_string(), "fs:read");
        assert_eq!(Capability::FsWrite.to_string(), "fs:write");
        // Coarse fs still displays as `io` (back-compat with existing manifests).
        assert_eq!(Capability::Io.to_string(), "io");
    }

    #[test]
    fn coarse_satisfies_subcaps_but_not_vice_versa() {
        // Coarse grants its sub-caps.
        assert!(Capability::Net.satisfies(&Capability::NetHttp));
        assert!(Capability::Net.satisfies(&Capability::NetTcp));
        assert!(Capability::Io.satisfies(&Capability::FsRead));
        assert!(Capability::Io.satisfies(&Capability::FsWrite));
        // All grants everything.
        assert!(Capability::All.satisfies(&Capability::FsWrite));
        assert!(Capability::All.satisfies(&Capability::NetTcp));
        // Sub-cap does not grant sibling, nor the coarse family.
        assert!(!Capability::FsRead.satisfies(&Capability::FsWrite));
        assert!(!Capability::FsWrite.satisfies(&Capability::FsRead));
        assert!(!Capability::NetHttp.satisfies(&Capability::NetTcp));
        assert!(!Capability::NetHttp.satisfies(&Capability::Net));
        assert!(!Capability::FsRead.satisfies(&Capability::Io));
        // Exact match satisfies.
        assert!(Capability::FsWrite.satisfies(&Capability::FsWrite));
        // Different families never satisfy.
        assert!(!Capability::Net.satisfies(&Capability::FsRead));
    }

    #[test]
    fn capset_satisfies_required_containment() {
        let io = CapabilitySet::from_annotations(&[make_annotation("capabilities", vec!["io"])]);
        assert!(io.satisfies_required(&Capability::FsWrite));
        assert!(io.satisfies_required(&Capability::FsRead));

        let ro =
            CapabilitySet::from_annotations(&[make_annotation("capabilities", vec!["fs:read"])]);
        assert!(ro.satisfies_required(&Capability::FsRead));
        assert!(!ro.satisfies_required(&Capability::FsWrite));

        let net = CapabilitySet::from_annotations(&[make_annotation("capabilities", vec!["net"])]);
        assert!(net.satisfies_required(&Capability::NetHttp));
        assert!(net.satisfies_required(&Capability::NetTcp));
    }

    #[test]
    fn deny_overlap_is_symmetric_within_family() {
        // Declaring net:http overlaps a coarse `net` deny.
        let http =
            CapabilitySet::from_annotations(&[make_annotation("capabilities", vec!["net:http"])]);
        assert!(http.overlaps_capability(Capability::Net));
        // Declaring coarse net overlaps a `net:tcp` deny.
        let net = CapabilitySet::from_annotations(&[make_annotation("capabilities", vec!["net"])]);
        assert!(net.overlaps_capability(Capability::NetTcp));
        // But net:http does not overlap an unrelated fs deny.
        assert!(!http.overlaps_capability(Capability::Io));
        // ...and net:http does not overlap a net:tcp deny (disjoint siblings).
        assert!(!http.overlaps_capability(Capability::NetTcp));
    }

    #[test]
    fn builtin_process_functions_require_process() {
        assert_eq!(
            required_capability_for_builtin("env_get"),
            Some(Capability::Process)
        );
        assert_eq!(
            required_capability_for_builtin("env_set"),
            Some(Capability::Process)
        );
        // exit/abort terminate the current process only -- ambient control
        // flow, not a gated authority (see required_capability_for_builtin).
        assert_eq!(required_capability_for_builtin("exit"), None);
        assert_eq!(required_capability_for_builtin("abort"), None);
        assert_eq!(
            required_capability_for_builtin("exec"),
            Some(Capability::Process)
        );
        assert_eq!(
            required_capability_for_builtin("spawn_process"),
            Some(Capability::Process)
        );
    }

    #[test]
    fn builtin_term_functions_require_term() {
        assert_eq!(
            required_capability_for_builtin("term_clear"),
            Some(Capability::Term)
        );
        assert_eq!(
            required_capability_for_builtin("term_raw_mode"),
            Some(Capability::Term)
        );
        assert_eq!(
            required_capability_for_builtin("term_size"),
            Some(Capability::Term)
        );
    }

    #[test]
    fn builtin_crypto_functions_require_crypto() {
        assert_eq!(
            required_capability_for_builtin("sha256"),
            Some(Capability::Crypto)
        );
        assert_eq!(
            required_capability_for_builtin("sha512"),
            Some(Capability::Crypto)
        );
        assert_eq!(
            required_capability_for_builtin("random_bytes"),
            Some(Capability::Crypto)
        );
        assert_eq!(
            required_capability_for_builtin("hmac_sha256"),
            Some(Capability::Crypto)
        );
    }

    #[test]
    fn builtin_time_functions_are_ambient() {
        // Clock reads and self-pause are self-scoped -> ambient (see the
        // Time arm in required_capability_for_builtin). The Time variant is
        // retained for a future deterministic-clock mode.
        assert_eq!(required_capability_for_builtin("time_now"), None);
        assert_eq!(required_capability_for_builtin("time_millis"), None);
        assert_eq!(required_capability_for_builtin("sleep"), None);
    }

    #[test]
    fn previously_ungated_authority_builtins_are_gated() {
        // Regression: these 5 authority builtins are dispatched by codegen but
        // were MISSING from the gate, so unannotated code could call them under
        // deny-by-default (inferred) mode -- a capability escape. (launch-hardening
        // 2026-07-13: fetch_text=SSRF/exfil, append_file/buf_write_to_file=fs:write,
        // file_exists=fs:read probe, tcp_close=net:tcp.)
        assert_eq!(
            required_capability_for_builtin("fetch_text"),
            Some(Capability::NetHttp)
        );
        assert_eq!(
            required_capability_for_builtin("append_file"),
            Some(Capability::FsWrite)
        );
        assert_eq!(
            required_capability_for_builtin("buf_write_to_file"),
            Some(Capability::FsWrite)
        );
        assert_eq!(
            required_capability_for_builtin("file_exists"),
            Some(Capability::FsRead)
        );
        assert_eq!(
            required_capability_for_builtin("tcp_close"),
            Some(Capability::NetTcp)
        );
    }

    #[test]
    fn safe_builtins_require_no_capability() {
        assert_eq!(required_capability_for_builtin("println"), None);
        assert_eq!(required_capability_for_builtin("print"), None);
        assert_eq!(required_capability_for_builtin("eprintln"), None);
        assert_eq!(required_capability_for_builtin("to_string"), None);
        assert_eq!(required_capability_for_builtin("len"), None);
        assert_eq!(required_capability_for_builtin("push"), None);
        assert_eq!(required_capability_for_builtin("my_custom_func"), None);
    }
}
