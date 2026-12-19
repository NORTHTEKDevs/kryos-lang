//! KryosString - heap-allocated, length-tracked string type.
//!
//! Layout: `{ len: i64, cap: i64, data: *mut u8 }`.
//! Data is always null-terminated for C interop. All functions are
//! `#[no_mangle] extern "C"` for linking from compiled Kryos code.
//!
//! # Unsafe invariants (file-wide)
//!
//! See `docs/17-unsafe-audit.md` patterns 1 (FFI handle reconstruction),
//! 2 (slice::from_raw_parts on `(data, len)`) and 3 (alloc/dealloc).
//!
//! * Handles are `*mut KryosString` cast to `i64`; `0` is null.
//! * `data` is non-null when `len > 0`, allocated for `cap + 1` bytes
//!   (extra byte holds the C nul terminator).
//! * Realloc paths (concat / push) compute the old `Layout` from the
//!   pre-realloc `cap` field before freeing.
//! * Byte content is not assumed UTF-8 internally; conversion to `&str`
//!   always goes through `str::from_utf8(...).unwrap_or("")`.

use std::alloc::{alloc, dealloc, Layout};
use std::ptr;

/// Type-stable freelist for KryosString headers (see HeaderPool in lib.rs).
static STR_HDR_POOL: crate::HeaderPool = crate::HeaderPool::new();

/// Heap-allocated string with explicit length, capacity, and reference count.
///
/// Layout note: `ref_count` is placed AFTER `data` (offset 24) so that codegen
/// that accesses `len` / `cap` / `data` at fixed offsets is unaffected.
/// `kryos_string_new` initializes `ref_count = 1`; `kryos_string_clone`
/// (H19/step 30 -> production hardening) increments and returns the same
/// pointer; `kryos_string_free` (step 37) decrements and deallocates at 0.
#[repr(C)]
pub struct KryosString {
    pub len: i64,
    pub cap: i64,
    pub data: *mut u8,
    pub ref_count: i64,
}

/// Atomic view of a header's `ref_count` (field stays `i64` for layout;
/// see the identical rationale in array.rs -- plain increments/decrements
/// raced across threads and corrupted counts into premature frees).
#[inline(always)]
unsafe fn rc_atomic(s: *mut KryosString) -> &'static std::sync::atomic::AtomicI64 {
    std::sync::atomic::AtomicI64::from_ptr(std::ptr::addr_of_mut!((*s).ref_count))
}

impl KryosString {
    fn layout(cap: usize) -> Layout {
        // +1 for null terminator.
        Layout::from_size_align(cap + 1, 1).unwrap()
    }
}

/// Shared, read-only data buffer of every EMPTY heap string (cap == 0).
///
/// Ownership invariant: `cap > 0` <=> `data` is a heap block of
/// `layout(cap)` that `kryos_string_free` owns; `cap == 0` => `data` is never
/// freed (this static, or a literal's immortal buffer). Before 2026-11-01 an
/// empty string allocated `layout(0)` = 1 byte with `cap = 0`, and the free
/// path (which must not free a cap-0 buffer) leaked it on every `trim("  ")`,
/// unset `env_get`, `"" + ""`, ... Nothing ever writes through the data of an
/// empty string: `len` is 0 and every constructor allocates a fresh buffer.
static EMPTY_DATA: [u8; 1] = [0];

#[inline(always)]
fn empty_data() -> *mut u8 {
    EMPTY_DATA.as_ptr() as *mut u8
}

/// Convert raw bytes to a &str for a TEXT-SEMANTIC operation (contains, trim,
/// case conversion, replace, ...). Panics loudly on invalid UTF-8 rather than
/// silently substituting "" -- the old `unwrap_or("")` made `trim`/`to_upper`/
/// `to_lower`/`replace`/`contains` on ANY string with one invalid byte
/// silently discard the ENTIRE original content (return "" / false) with no
/// diagnostic. A Kryos `str` produced by legitimate paths (literals, `+`
/// concat, the latin-1 `chr()`/`base64_decode()` byte-buffer model) is always
/// valid UTF-8 by construction -- codepoints 0-255 always encode to valid
/// UTF-8 bytes -- so invalid content here is ALWAYS evidence of a boundary
/// bug upstream (most commonly `substr()`/`byte_at()` splitting a multibyte
/// codepoint down the middle), never a legitimate byte-buffer payload.
/// Matches the "fail loudly like the other checked builtins" precedent
/// (`file_read`'s missing-file panic, `kryos_string_slice`'s OOB panic)
/// instead of adding a new, silent failure mode.
unsafe fn bytes_to_str<'a>(ptr: *const u8, len: usize) -> &'a str {
    utf8_or_panic(std::slice::from_raw_parts(ptr, len))
}

/// THE rule for text builtins (finish item A4): a runtime function that reads a
/// Kryos string as TEXT and decides or emits data from it either uses the exact
/// bytes (digests, base64_encode, ed25519 ... read the raw slice) or PANICS here.
/// It never substitutes "", U+FFFD, a "<invalid utf-8>" sentinel, an error code
/// or "does not exist" for the string: each of those answers for different bytes
/// (regex_match("^$", bad) = true, assert_eq(a, b) of two different bad strings
/// passing, file_exists(bad) = 0). The only tolerated lossy decode is the text of
/// a diagnostic for a program that is already failing. Bytes that come from
/// outside the program (stdin lines, environment values, file names, child
/// output, http bodies) are stored EXACTLY in the Kryos string (`os_str_bytes`
/// for OS strings), never rewritten; a later text operation on them panics here.
/// Every reader in kryos-rt and kryos-stdlib-native goes through this function,
/// `panic_invalid_utf8` or `os_str_bytes`.
pub fn utf8_or_panic(bytes: &[u8]) -> &str {
    match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => panic_invalid_utf8(),
    }
}

/// The i-th UNIT of a Kryos string, the ONE definition `char_code` and `byte_at`
/// both read through: a unit is one Unicode codepoint (its scalar value) where the
/// bytes are valid UTF-8, or ONE RAW BYTE (0..=255) for each byte that is not part of
/// any well-formed sequence. A string that is only partly invalid keeps decoding its
/// valid runs (`"é" + <stray 0xC3>`: unit 0 is 233, unit 1 is 195). `None` when `idx`
/// is past the end. Validity is judged per unit, never for the whole string: a
/// whole-string `from_utf8` test made `char_code("é" + stray)` answer 195 (the lead
/// byte) for a first character that is a valid U+00E9, while `byte_at(s, 0)` said 233.
pub fn unit_at(bytes: &[u8], idx: usize) -> Option<i64> {
    if idx == 0 {
        // O(1): only the first (at most 4-byte) sequence matters.
        let first = *bytes.first()?;
        let head = &bytes[..bytes.len().min(4)];
        let valid = match std::str::from_utf8(head) {
            Ok(s) => s,
            Err(e) => std::str::from_utf8(&head[..e.valid_up_to()]).unwrap_or_default(),
        };
        return Some(match valid.chars().next() {
            Some(c) => c as i64,
            None => first as i64,
        });
    }
    let mut remaining = idx;
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            if remaining == 0 {
                return Some(ch as i64);
            }
            remaining -= 1;
        }
        for &b in chunk.invalid() {
            if remaining == 0 {
                return Some(b as i64);
            }
            remaining -= 1;
        }
    }
    None
}

/// Loud failure for a string holding invalid UTF-8 (see `utf8_or_panic`).
pub fn panic_invalid_utf8() -> ! {
    let msg = b"string operation requires valid UTF-8, but the string contains invalid byte sequences (a substr()/byte_at() call likely split a multibyte character mid-codepoint) -- use std::utf8::is_valid(s) to check first";
    crate::panic::kryos_panic(msg.as_ptr(), msg.len())
}

/// Exact bytes of an operating-system string (file name, environment value,
/// working directory) for a Kryos string. On Unix the bytes are the OS bytes,
/// untouched. Elsewhere the name must be valid Unicode; a name that is not
/// panics loudly instead of being rewritten with U+FFFD.
pub fn os_str_bytes(s: &std::ffi::OsStr) -> std::borrow::Cow<'_, [u8]> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::borrow::Cow::Borrowed(s.as_bytes())
    }
    #[cfg(not(unix))]
    {
        match s.to_str() {
            Some(t) => std::borrow::Cow::Borrowed(t.as_bytes()),
            None => panic_invalid_os_str(),
        }
    }
}

/// Loud failure for an operating-system string that cannot be held exactly.
pub fn panic_invalid_os_str() -> ! {
    let msg = b"operating-system string (file name, environment value or directory) is not valid Unicode and cannot be held exactly in a Kryos string on this platform";
    crate::panic::kryos_panic(msg.as_ptr(), msg.len())
}

/// Create a new KryosString by copying `len` bytes from `ptr`.
///
/// The caller retains ownership of `ptr`. The returned string is independently
/// heap-allocated.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_new(ptr: *const u8, len: i64) -> *mut KryosString {
    crate::fault::hang_tick();
    let len_usize = if len < 0 { 0 } else { len as usize };
    let cap = len_usize;
    let layout = KryosString::layout(cap);
    let data = if len_usize == 0 { empty_data() } else { alloc(layout) };
    if data.is_null() {
        return ptr::null_mut();
    }
    if len_usize > 0 {
        if !ptr.is_null() {
            ptr::copy_nonoverlapping(ptr, data, len_usize);
        }
        // Null-terminate.
        *data.add(len_usize) = 0;
    }

    let s = STR_HDR_POOL
        .get()
        .unwrap_or_else(|| alloc(Layout::new::<KryosString>())) as *mut KryosString;
    if s.is_null() {
        if len_usize > 0 {
            dealloc(data, layout);
        }
        return ptr::null_mut();
    }
    (*s).len = len_usize as i64;
    (*s).cap = cap as i64;
    (*s).data = data;
    (*s).ref_count = 1;
    crate::memstats::note_str_new((cap + 1 + 32) as i64);
    s
}

/// Concatenate two strings, returning a new heap-allocated string.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_concat(
    a: *const KryosString,
    b: *const KryosString,
) -> *mut KryosString {
    if a.is_null() && b.is_null() {
        return kryos_string_new(ptr::null(), 0);
    }
    if a.is_null() {
        return kryos_string_new((*b).data, (*b).len);
    }
    if b.is_null() {
        return kryos_string_new((*a).data, (*a).len);
    }

    let a_len = (*a).len as usize;
    let b_len = (*b).len as usize;
    let total = a_len + b_len;

    // NOTE: an in-place "append into a's buffer when ref_count == 1" fast path
    // was tried and REVERTED (2026-06-14). It is unsound under the current
    // compiler: codegen never emits kryos_string_clone when a str is copied,
    // passed to a function, or stored in a container, and kryos_string_free is
    // a no-op (leak-on-zero), so ref_count is effectively always 1 even when
    // multiple live references alias the same KryosString. Mutating `a` in place
    // therefore corrupts every aliased reference (interpolation, `let y = a + b`,
    // fn args, array/map stores) on BOTH backends, plus a non-deterministic UAF
    // in self-concat (`s = s + s`). A sound version requires a liveness-gated
    // consuming-append intrinsic emitted only where the left operand is provably
    // dead. Until then, concat always allocates a fresh string.
    if total == 0 {
        return kryos_string_new(ptr::null(), 0);
    }
    let layout = KryosString::layout(total);
    let data = alloc(layout);
    if data.is_null() {
        return ptr::null_mut();
    }
    ptr::copy_nonoverlapping((*a).data, data, a_len);
    ptr::copy_nonoverlapping((*b).data, data.add(a_len), b_len);
    *data.add(total) = 0;

    let s = STR_HDR_POOL
        .get()
        .unwrap_or_else(|| alloc(Layout::new::<KryosString>())) as *mut KryosString;
    if s.is_null() {
        dealloc(data, layout);
        return ptr::null_mut();
    }
    (*s).len = total as i64;
    (*s).cap = total as i64;
    (*s).data = data;
    (*s).ref_count = 1;
    crate::memstats::note_str_new((total + 1 + 32) as i64);
    s
}

/// Return the length of a string.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_len(s: *const KryosString) -> i64 {
    if s.is_null() {
        return 0;
    }
    (*s).len
}

/// Compute a content-based hash of a KryosString (FNV-1a).
/// A null handle is the empty string (see `kryos_string_eq`), so it hashes
/// like "": a missing `map<_, str>` read used as a map key must find the ""
/// entry (round 26).
#[no_mangle]
pub unsafe extern "C" fn kryos_string_hash(s: *const KryosString) -> i64 {
    // FNV-1a hash
    let mut h: u64 = 0xcbf29ce484222325;
    if s.is_null() {
        return h as i64;
    }
    let len = (*s).len as usize;
    let data = (*s).data;
    for i in 0..len {
        h ^= *data.add(i) as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h as i64
}

/// Compare two strings for equality.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_eq(a: *const KryosString, b: *const KryosString) -> bool {
    crate::fault::hang_tick();
    // A null handle is the empty string everywhere else (len, concat,
    // printing): a zero-valued `str` field (`m["missing"].name`) must equal "".
    let la = if a.is_null() { 0 } else { (*a).len };
    let lb = if b.is_null() { 0 } else { (*b).len };
    if la != lb {
        return false;
    }
    if la == 0 {
        return true;
    }
    let len = la as usize;
    if len == 0 {
        return true;
    }
    let a_slice = std::slice::from_raw_parts((*a).data, len);
    let b_slice = std::slice::from_raw_parts((*b).data, len);
    a_slice == b_slice
}

/// Compare two strings lexicographically by byte content.
/// Returns -1 if a < b, 0 if equal, +1 if a > b.
/// Null pointers sort as the empty string.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_compare(
    a: *const KryosString,
    b: *const KryosString,
) -> i64 {
    let a_slice: &[u8] = if a.is_null() {
        &[]
    } else {
        let len = (*a).len as usize;
        if len == 0 { &[] } else { std::slice::from_raw_parts((*a).data, len) }
    };
    let b_slice: &[u8] = if b.is_null() {
        &[]
    } else {
        let len = (*b).len as usize;
        if len == 0 { &[] } else { std::slice::from_raw_parts((*b).data, len) }
    };
    match a_slice.cmp(b_slice) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

/// Extract a substring [start..end). Returns a new heap-allocated string.
///
/// Panics on out-of-bounds indices.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_slice(
    s: *const KryosString,
    start: i64,
    end: i64,
) -> *mut KryosString {
    if s.is_null() {
        let msg = b"string is null";
        crate::panic::kryos_panic(msg.as_ptr(), msg.len());
    }
    let len = (*s).len;
    if start < 0 || end < 0 || start > len || end > len || start > end {
        let msg = format!(
            "string slice out of bounds: [{}..{}) but length is {}",
            start, end, len
        );
        crate::panic::kryos_panic(msg.as_ptr(), msg.len());
    }
    let start_usize = start as usize;
    let end_usize = end as usize;
    let slice_len = end_usize - start_usize;
    if slice_len == 0 {
        return kryos_string_new(ptr::null(), 0);
    }
    kryos_string_new((*s).data.add(start_usize), slice_len as i64)
}

/// Find the first occurrence of `needle` in `s`. Returns the byte offset,
/// or -1 if not found.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_find(
    s: *const KryosString,
    needle: *const KryosString,
) -> i64 {
    if s.is_null() || needle.is_null() {
        return -1;
    }
    let s_len = (*s).len as usize;
    let n_len = (*needle).len as usize;
    if n_len == 0 {
        return 0;
    }
    if n_len > s_len {
        return -1;
    }
    let haystack = std::slice::from_raw_parts((*s).data, s_len);
    let needle_bytes = std::slice::from_raw_parts((*needle).data, n_len);
    for i in 0..=(s_len - n_len) {
        if &haystack[i..i + n_len] == needle_bytes {
            return i as i64;
        }
    }
    -1
}

/// Clone a KryosString — refcount-based share (H19 + step 37 hardening).
///
/// Kryos strings are immutable, so sharing the underlying pointer is
/// semantically equivalent to deep-cloning. With refcounting, drops
/// balance retains and the memory eventually deallocates -- no leak.
///
/// Null input still returns a fresh empty string (matches old contract).
#[no_mangle]
pub unsafe extern "C" fn kryos_string_clone(s: *const KryosString) -> *mut KryosString {
    if s.is_null() {
        return kryos_string_new(ptr::null(), 0);
    }
    let mut_s = s as *mut KryosString;
    rc_atomic(mut_s).fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    mut_s
}

/// Retain a KryosString — increment its reference count and return the
/// same pointer. Symmetric counterpart to `kryos_string_free` for cases
/// where codegen wants to express "share this string" explicitly.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_retain(s: *mut KryosString) -> *mut KryosString {
    if s.is_null() {
        return kryos_string_new(ptr::null(), 0);
    }
    rc_atomic(s).fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    s
}

/// Borrow-to-own retain for container reads (map-get / array-get / field
/// read / param entry). Unlike `kryos_string_retain`, this NEVER mints a
/// new object for null (null stays null — every consumer is null-safe) and
/// returns nothing: it increments in place. Emitted by codegen so a local
/// that receives a borrowed handle owns its own reference, balancing the
/// release the local's reassignment/drop will later emit. Without this,
/// releasing the local frees the container's own entry (the double-free
/// that corrupted the merged self-host bootstrap, 2026-07-08).
#[no_mangle]
pub unsafe extern "C" fn kryos_string_retain_opt(s: *mut KryosString) -> i64 {
    if !s.is_null() {
        // Immortal literal headers (huge negative rc) increment harmlessly.
        rc_atomic(s).fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    0
}

/// Step 46b: refcounted free. Pairs with the ref_count init fix in
/// kryos_string_concat (constructor wasn't setting ref_count = 1 to
/// the new struct, leaving garbage that triggered spurious dealloc).
#[no_mangle]
pub unsafe extern "C" fn kryos_string_free(s: *mut KryosString) {
    if s.is_null() {
        return;
    }
    if crate::leak_on_zero() {
        // H41 pure no-op for bootstrap reliability.
        return;
    }
    if crate::free_diag() {
        // Diagnostic mode: never dealloc; report over-frees with content.
        let rc = rc_atomic(s).load(std::sync::atomic::Ordering::Relaxed);
        if rc <= 0 {
            // Immortal literal headers carry a huge negative sentinel;
            // releasing them is a by-design no-op, not a bug. Only an exact
            // zero is a real freed-heap-header double-free.
            if rc == 0 {
                let len = ((*s).len as usize).min(120);
                let content = if (*s).data.is_null() {
                    String::from("<data=null>")
                } else {
                    String::from_utf8_lossy(std::slice::from_raw_parts((*s).data, len)).into_owned()
                };
                crate::diag_report(&format!("str DOUBLE-FREE hdr={s:p} rc={rc} len={} content={content:?}", (*s).len));
                if let Some((first, site)) = crate::diag_zeroed_by(s as usize) {
                    eprintln!("  ^ first (rc->0) freed at: site={site}\n{}", first.trim_end());
                }
            }
            return;
        }
        if rc == 1 {
            crate::diag_note_zeroed(s as usize);
        }
        rc_atomic(s).fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        return;
    }
    crate::memstats::note_str_free_call();
    // Race-free guarded decrement (sentinel check + decrement as one atomic
    // step) -- see kryos_array_free for the failure mode this prevents.
    let a = rc_atomic(s);
    let mut rc = a.load(std::sync::atomic::Ordering::Acquire);
    loop {
        if rc <= 0 {
            return;
        }
        match a.compare_exchange_weak(
            rc,
            rc - 1,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(cur) => rc = cur,
        }
    }
    if rc > 1 {
        return;
    }
    let cap = (*s).cap as usize;
    if !(*s).data.is_null() && cap > 0 {
        dealloc((*s).data, KryosString::layout(cap));
    }
    // Recycle the header TYPE-STABLY instead of returning it to the OS heap.
    // Wipe to an inert sentinel first: stale readers see the empty string,
    // stale releases no-op on rc=0, and stale retains at worst bump a
    // recycled header's count. Returning headers to the OS here (fe79f1b)
    // turned the historical tail of forgiven stale releases into ntdll heap
    // corruption (0xC0000374) at merged-bootstrap scale. The pool keeps the
    // soak-test property: memory stays flat on churn (bounded by peak live).
    (*s).len = 0;
    (*s).cap = 0;
    (*s).data = ptr::null_mut();
    a.store(0, std::sync::atomic::Ordering::Release);
    crate::memstats::note_str_free((cap + 1 + 32) as i64);
    STR_HDR_POOL.put(s as *mut u8);
}

// ---------------------------------------------------------------------------
// String utilities
// ---------------------------------------------------------------------------

/// Check if a string starts with a prefix.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_starts_with(
    s: *const KryosString,
    prefix: *const KryosString,
) -> i64 {
    if s.is_null() || prefix.is_null() {
        return 0;
    }
    let s_slice = std::slice::from_raw_parts((*s).data, (*s).len as usize);
    let p_slice = std::slice::from_raw_parts((*prefix).data, (*prefix).len as usize);
    if s_slice.starts_with(p_slice) {
        1
    } else {
        0
    }
}

/// Check if a string ends with a suffix.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_ends_with(
    s: *const KryosString,
    suffix: *const KryosString,
) -> i64 {
    if s.is_null() || suffix.is_null() {
        return 0;
    }
    let s_slice = std::slice::from_raw_parts((*s).data, (*s).len as usize);
    let p_slice = std::slice::from_raw_parts((*suffix).data, (*suffix).len as usize);
    if s_slice.ends_with(p_slice) {
        1
    } else {
        0
    }
}

/// Check if a string contains a needle.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_contains(
    s: *const KryosString,
    needle: *const KryosString,
) -> i64 {
    if s.is_null() || needle.is_null() {
        return 0;
    }
    let s_str = bytes_to_str((*s).data, (*s).len as usize);
    let n_str = bytes_to_str((*needle).data, (*needle).len as usize);
    if s_str.contains(n_str) {
        1
    } else {
        0
    }
}

/// Trim whitespace from both ends.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_trim(s: *const KryosString) -> *mut KryosString {
    if s.is_null() {
        return kryos_string_new(ptr::null(), 0);
    }
    let src = bytes_to_str((*s).data, (*s).len as usize);
    let trimmed = src.trim();
    kryos_string_new(trimmed.as_ptr(), trimmed.len() as i64)
}

/// Convert to uppercase.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_to_upper(s: *const KryosString) -> *mut KryosString {
    if s.is_null() {
        return kryos_string_new(ptr::null(), 0);
    }
    let src = bytes_to_str((*s).data, (*s).len as usize);
    let upper = src.to_uppercase();
    kryos_string_new(upper.as_ptr(), upper.len() as i64)
}

/// Convert to lowercase.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_to_lower(s: *const KryosString) -> *mut KryosString {
    if s.is_null() {
        return kryos_string_new(ptr::null(), 0);
    }
    let src = bytes_to_str((*s).data, (*s).len as usize);
    let lower = src.to_lowercase();
    kryos_string_new(lower.as_ptr(), lower.len() as i64)
}

/// Replace all occurrences of `from` with `to` in `s`.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_replace(
    s: *const KryosString,
    from: *const KryosString,
    to: *const KryosString,
) -> *mut KryosString {
    if s.is_null() || from.is_null() || to.is_null() {
        return kryos_string_new(ptr::null(), 0);
    }
    let s_str = bytes_to_str((*s).data, (*s).len as usize);
    let from_str = bytes_to_str((*from).data, (*from).len as usize);
    let to_str = bytes_to_str((*to).data, (*to).len as usize);
    let result = s_str.replace(from_str, to_str);
    kryos_string_new(result.as_ptr(), result.len() as i64)
}

// Note: kryos_string_char_at is defined in builtins.rs

/// Reassignment release: free `old` unless it is the SAME handle as `new`.
/// Emitted by the compiler before storing a new value into a mutable str
/// local. The pointer-equality guard makes in-place mutation patterns safe
/// (a runtime fn that mutated and returned the same handle must not have its
/// input freed). Null-safe; immortal (rc<=0) strings no-op inside free.
#[no_mangle]
pub unsafe extern "C" fn kryos_string_release_if_ne(
    old: *mut KryosString,
    new: *mut KryosString,
) -> i64 {
    if !old.is_null() && old != new {
        kryos_string_free(old);
    }
    0
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_and_len() {
        unsafe {
            let data = b"hello";
            let s = kryos_string_new(data.as_ptr(), 5);
            assert!(!s.is_null());
            assert_eq!(kryos_string_len(s), 5);
            // Null-terminated.
            assert_eq!(*(*s).data.add(5), 0);
            kryos_string_free(s);
        }
    }

    #[test]
    fn empty_string() {
        unsafe {
            let s = kryos_string_new(std::ptr::null(), 0);
            assert!(!s.is_null());
            assert_eq!(kryos_string_len(s), 0);
            kryos_string_free(s);
        }
    }

    #[test]
    fn concat_two_strings() {
        unsafe {
            let a = kryos_string_new(b"hello".as_ptr(), 5);
            let b = kryos_string_new(b" world".as_ptr(), 6);
            let c = kryos_string_concat(a, b);
            assert!(!c.is_null());
            assert_eq!(kryos_string_len(c), 11);
            let slice = std::slice::from_raw_parts((*c).data, 11);
            assert_eq!(slice, b"hello world");
            kryos_string_free(a);
            kryos_string_free(b);
            kryos_string_free(c);
        }
    }

    #[test]
    fn equality() {
        unsafe {
            let a = kryos_string_new(b"same".as_ptr(), 4);
            let b = kryos_string_new(b"same".as_ptr(), 4);
            let c = kryos_string_new(b"diff".as_ptr(), 4);
            assert!(kryos_string_eq(a, b));
            assert!(!kryos_string_eq(a, c));
            kryos_string_free(a);
            kryos_string_free(b);
            kryos_string_free(c);
        }
    }

    #[test]
    fn slice_substring() {
        unsafe {
            let s = kryos_string_new(b"hello world".as_ptr(), 11);
            let sub = kryos_string_slice(s, 6, 11);
            assert!(!sub.is_null());
            assert_eq!(kryos_string_len(sub), 5);
            let slice = std::slice::from_raw_parts((*sub).data, 5);
            assert_eq!(slice, b"world");
            kryos_string_free(sub);
            kryos_string_free(s);
        }
    }

    #[test]
    fn find_needle() {
        unsafe {
            let s = kryos_string_new(b"hello world".as_ptr(), 11);
            let needle = kryos_string_new(b"world".as_ptr(), 5);
            assert_eq!(kryos_string_find(s, needle), 6);
            let missing = kryos_string_new(b"xyz".as_ptr(), 3);
            assert_eq!(kryos_string_find(s, missing), -1);
            kryos_string_free(s);
            kryos_string_free(needle);
            kryos_string_free(missing);
        }
    }

    #[test]
    fn null_safety() {
        unsafe {
            assert_eq!(kryos_string_len(std::ptr::null()), 0);
            assert!(kryos_string_eq(std::ptr::null(), std::ptr::null()));
            assert!(!kryos_string_eq(
                std::ptr::null(),
                kryos_string_new(b"x".as_ptr(), 1)
            ));
            kryos_string_free(std::ptr::null_mut()); // should not crash
        }
    }
}
