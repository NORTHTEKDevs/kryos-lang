//! Runtime hash map for Kryos map literals.
//!
//! Open-addressing hash map with i64 keys and i64 values.
//! The header is a stable allocation (the external handle); entries live
//! in a separate allocation that can be resized without invalidating
//! the handle.
//!
//! Exposed as `extern "C"` functions for linking from compiled code.
//!
//! # Unsafe invariants (file-wide)
//!
//! See `docs/17-unsafe-audit.md` patterns 1 (FFI handle reconstruction) and 3
//! (alloc/dealloc). Map handles are `*mut MapHeader` cast to `i64`. Entry
//! storage is a separate `Layout` based on the live `capacity` field;
//! resize swaps the buffer atomically (handle stays stable so generated code
//! can cache it across operations).

use std::alloc::{alloc_zeroed, dealloc, Layout};

/// Type-stable freelist for MapHeader blocks (see HeaderPool in lib.rs).
static MAP_HDR_POOL: crate::HeaderPool = crate::HeaderPool::new();

const INITIAL_CAPACITY: usize = 16;
const LOAD_FACTOR: f64 = 0.75;

/// Entry in the hash map: key, value, and occupied flag.
#[repr(C)]
struct MapEntry {
    key: i64,
    value: i64,
    occupied: bool,
}

/// Hash map header - stable allocation that serves as the external handle.
/// Entries are stored in a separate allocation pointed to by `entries`.
///
/// Step 37 production hardening: `ref_count` placed AFTER `entries` so the
/// header stays at the same offset for any consumer that reads `len` /
/// `capacity` / `entries` at fixed positions. `kryos_map_new` initializes
/// `ref_count = 1`; `kryos_map_clone` increments + returns same pointer;
/// `kryos_map_free` decrements and deallocates at 0.
#[repr(C)]
struct MapHeader {
    len: i64,
    capacity: i64,
    entries: *mut MapEntry,
    ref_count: i64,
}

/// Atomic view of a header's `ref_count` (field stays `i64` for layout; see
/// array.rs for the cross-thread race this closes).
#[inline(always)]
unsafe fn rc_atomic(header: *mut MapHeader) -> &'static std::sync::atomic::AtomicI64 {
    std::sync::atomic::AtomicI64::from_ptr(std::ptr::addr_of_mut!((*header).ref_count))
}

// `capacity` is ALWAYS a power of two (INITIAL_CAPACITY = 16, resize doubles),
// so `x % capacity` is equivalent to `x & (capacity - 1)` and compiles to a
// single AND instead of going through the division unit. Applied to hash_key
// and every linear-probe step below.
fn hash_key(key: i64, capacity: usize) -> usize {
    let h = (key as u64).wrapping_mul(0x9E3779B97F4A7C15);
    (h as usize) & (capacity - 1)
}

unsafe fn alloc_entries(capacity: usize) -> *mut MapEntry {
    let layout = Layout::from_size_align_unchecked(capacity * std::mem::size_of::<MapEntry>(), 8);
    let ptr = alloc_zeroed(layout);
    ptr as *mut MapEntry
}

unsafe fn free_entries(entries: *mut MapEntry, capacity: usize) {
    if entries.is_null() {
        return;
    }
    let layout = Layout::from_size_align_unchecked(capacity * std::mem::size_of::<MapEntry>(), 8);
    dealloc(entries as *mut u8, layout);
}

/// Resize the map to double its current capacity.
unsafe fn resize(header: *mut MapHeader) {
    let old_cap = (*header).capacity as usize;
    let new_cap = old_cap * 2;
    let new_entries = alloc_entries(new_cap);
    if new_entries.is_null() {
        return; // OOM — leave existing map intact
    }

    let old_entries = (*header).entries;

    // Rehash all occupied entries into the new table.
    for i in 0..old_cap {
        let entry = &*old_entries.add(i);
        if entry.occupied {
            let mut idx = hash_key(entry.key, new_cap);
            loop {
                let slot = &mut *new_entries.add(idx);
                if !slot.occupied {
                    slot.key = entry.key;
                    slot.value = entry.value;
                    slot.occupied = true;
                    break;
                }
                idx = (idx + 1) & (new_cap - 1);
            }
        }
    }

    free_entries(old_entries, old_cap);
    (*header).entries = new_entries;
    (*header).capacity = new_cap as i64;
}

/// Create a new empty map. Returns an opaque pointer as i64.
#[no_mangle]
pub extern "C" fn kryos_map_new() -> i64 {
    unsafe {
        let layout = Layout::from_size_align_unchecked(std::mem::size_of::<MapHeader>(), 8);
        let ptr = MAP_HDR_POOL.get().unwrap_or_else(|| alloc_zeroed(layout));
        if ptr.is_null() {
            return 0;
        }
        let header = ptr as *mut MapHeader;
        let entries = alloc_entries(INITIAL_CAPACITY);
        if entries.is_null() {
            dealloc(ptr, layout);
            return 0;
        }
        (*header).len = 0;
        (*header).capacity = INITIAL_CAPACITY as i64;
        (*header).entries = entries;
        (*header).ref_count = 1;
        ptr as i64
    }
}

/// Insert a key-value pair into the map.
#[no_mangle]
pub extern "C" fn kryos_map_insert(map: i64, key: i64, value: i64) {
    if map == 0 {
        return;
    }
    unsafe {
        let header = map as *mut MapHeader;
        // Stale-handle safety (see kryos_map_get): dead handle -> no-op.
        if (*header).capacity == 0 {
            return;
        }

        // Resize if load factor exceeded.
        if ((*header).len + 1) as f64 > (*header).capacity as f64 * LOAD_FACTOR {
            resize(header);
        }

        let capacity = (*header).capacity as usize;
        let entries = (*header).entries;

        let mut idx = hash_key(key, capacity);
        for _ in 0..capacity {
            let entry = &mut *entries.add(idx);
            if !entry.occupied || entry.key == key {
                entry.key = key;
                entry.value = value;
                if !entry.occupied {
                    entry.occupied = true;
                    (*header).len += 1;
                }
                return;
            }
            idx = (idx + 1) & (capacity - 1);
        }
    }
}

/// Get a value from the map. Returns the value, or 0 if not found.
#[no_mangle]
pub extern "C" fn kryos_map_get(map: i64, key: i64) -> i64 {
    if map == 0 {
        return 0;
    }
    unsafe {
        let header = map as *const MapHeader;
        // Stale-handle safety: a recycled/wiped header has capacity 0 and
        // null entries; probing it would index through null. Empty-map
        // semantics are the correct answer for a dead handle.
        if (*header).capacity == 0 {
            return 0;
        }
        let capacity = (*header).capacity as usize;
        let entries = (*header).entries;

        let mut idx = hash_key(key, capacity);
        for _ in 0..capacity {
            let entry = &*entries.add(idx);
            if !entry.occupied {
                return 0;
            }
            if entry.key == key {
                return entry.value;
            }
            idx = (idx + 1) & (capacity - 1);
        }
        0
    }
}

/// Insert a key-value pair where the key is a KryosString pointer.
/// Uses content-based hashing and comparison for string keys.
#[no_mangle]
pub extern "C" fn kryos_map_insert_str(map: i64, key: i64, value: i64) {
    if map == 0 {
        return;
    }
    unsafe {
        let header = map as *mut MapHeader;
        // Stale-handle safety (see kryos_map_get): dead handle -> no-op.
        if (*header).capacity == 0 {
            return;
        }

        // Resize if load factor exceeded.
        if ((*header).len + 1) as f64 > (*header).capacity as f64 * LOAD_FACTOR {
            resize_str(header);
        }

        let capacity = (*header).capacity as usize;
        let entries = (*header).entries;

        let str_hash = crate::string::kryos_string_hash(key as *const crate::string::KryosString);
        let mut idx = hash_key(str_hash, capacity);
        for _ in 0..capacity {
            let entry = &mut *entries.add(idx);
            if !entry.occupied {
                // The map must OWN its key: store an independent copy, not the
                // caller's pointer. A key produced per loop iteration (e.g.
                // `let k = make_key(w); m[k] = v`) is freed when its local
                // goes out of scope, which left the stored key dangling and
                // made every subsequent lookup miss (word-count / group-by
                // pattern silently returned empty).
                // A null key is "" (round 26: it was dereferenced).
                let ks = key as *const crate::string::KryosString;
                entry.key = if ks.is_null() {
                    crate::string::kryos_string_new(std::ptr::null(), 0) as i64
                } else {
                    crate::string::kryos_string_new((*ks).data, (*ks).len) as i64
                };
                entry.value = value;
                entry.occupied = true;
                (*header).len += 1;
                return;
            }
            // Compare by content for string keys.
            if crate::string::kryos_string_eq(
                entry.key as *const crate::string::KryosString,
                key as *const crate::string::KryosString,
            ) {
                entry.value = value;
                return;
            }
            idx = (idx + 1) & (capacity - 1);
        }
    }
}

/// Get a value from the map where the key is a KryosString pointer.
/// Uses content-based hashing and comparison for string keys.
#[no_mangle]
pub extern "C" fn kryos_map_get_str(map: i64, key: i64) -> i64 {
    if map == 0 {
        return 0;
    }
    unsafe {
        let header = map as *const MapHeader;
        // Stale-handle safety: a recycled/wiped header has capacity 0 and
        // null entries; probing it would index through null. Empty-map
        // semantics are the correct answer for a dead handle.
        if (*header).capacity == 0 {
            return 0;
        }
        let capacity = (*header).capacity as usize;
        let entries = (*header).entries;

        let str_hash = crate::string::kryos_string_hash(key as *const crate::string::KryosString);
        let mut idx = hash_key(str_hash, capacity);
        for _ in 0..capacity {
            let entry = &*entries.add(idx);
            if !entry.occupied {
                return 0;
            }
            if crate::string::kryos_string_eq(
                entry.key as *const crate::string::KryosString,
                key as *const crate::string::KryosString,
            ) {
                return entry.value;
            }
            idx = (idx + 1) & (capacity - 1);
        }
        0
    }
}

/// Resize helper for string-keyed maps (uses content-based hashing).
unsafe fn resize_str(header: *mut MapHeader) {
    let old_cap = (*header).capacity as usize;
    let new_cap = old_cap * 2;
    let new_entries = alloc_entries(new_cap);
    if new_entries.is_null() {
        return;
    }

    let old_entries = (*header).entries;

    for i in 0..old_cap {
        let entry = &*old_entries.add(i);
        if entry.occupied {
            let str_hash =
                crate::string::kryos_string_hash(entry.key as *const crate::string::KryosString);
            let mut idx = hash_key(str_hash, new_cap);
            loop {
                let slot = &mut *new_entries.add(idx);
                if !slot.occupied {
                    slot.key = entry.key;
                    slot.value = entry.value;
                    slot.occupied = true;
                    break;
                }
                idx = (idx + 1) & (new_cap - 1);
            }
        }
    }

    free_entries(old_entries, old_cap);
    (*header).entries = new_entries;
    (*header).capacity = new_cap as i64;
}

/// Get the number of entries in the map.
#[no_mangle]
pub extern "C" fn kryos_map_len(map: i64) -> i64 {
    if map == 0 {
        return 0;
    }
    unsafe {
        let header = map as *const MapHeader;
        (*header).len
    }
}

/// Check if a key exists in the map. Returns 1 if found, 0 otherwise.
#[no_mangle]
pub extern "C" fn kryos_map_has(map: i64, key: i64) -> i64 {
    if map == 0 {
        return 0;
    }
    unsafe {
        let header = map as *const MapHeader;
        let capacity = (*header).capacity as usize;
        let entries = (*header).entries;

        let mut idx = hash_key(key, capacity);
        for _ in 0..capacity {
            let entry = &*entries.add(idx);
            if !entry.occupied {
                return 0;
            }
            if entry.key == key {
                return 1;
            }
            idx = (idx + 1) & (capacity - 1);
        }
        0
    }
}

/// A fresh empty container for a missing-key read of an array-valued
/// (`kind == 1`) or map-valued (`kind == 2`) map. Its refcount is 0: the
/// compiler retains every container read immediately (borrow-to-own), which
/// makes the reader its sole owner -- so writes through it are real and the
/// reader's drop frees it.
fn fresh_empty_container(kind: i64) -> i64 {
    unsafe {
        if kind == 2 {
            let m = kryos_map_new();
            rc_atomic(m as *mut MapHeader).store(0, std::sync::atomic::Ordering::Relaxed);
            m
        } else {
            let a = crate::array::kryos_array_new(8, 0);
            crate::array::kryos_array_set_refcount(a, 0);
            a as i64
        }
    }
}

/// `m[k]` of an array- or map-valued map: the entry, or (missing key) a fresh
/// empty container -- not a null handle, through which writes were lost.
#[no_mangle]
pub extern "C" fn kryos_map_get_or_empty(map: i64, key: i64, kind: i64) -> i64 {
    if kryos_map_has(map, key) != 0 {
        return kryos_map_get(map, key);
    }
    fresh_empty_container(kind)
}

/// String-keyed twin of `kryos_map_get_or_empty`.
#[no_mangle]
pub extern "C" fn kryos_map_get_str_or_empty(map: i64, key: i64, kind: i64) -> i64 {
    if kryos_map_has_str(map, key) != 0 {
        return kryos_map_get_str(map, key);
    }
    fresh_empty_container(kind)
}

/// Check if a string key exists in the map. Returns 1 if found, 0 otherwise.
#[no_mangle]
pub extern "C" fn kryos_map_has_str(map: i64, key: i64) -> i64 {
    if map == 0 {
        return 0;
    }
    unsafe {
        let header = map as *const MapHeader;
        // Stale-handle safety: a recycled/wiped header has capacity 0 and
        // null entries; probing it would index through null. Empty-map
        // semantics are the correct answer for a dead handle.
        if (*header).capacity == 0 {
            return 0;
        }
        let capacity = (*header).capacity as usize;
        let entries = (*header).entries;

        let str_hash = crate::string::kryos_string_hash(key as *const crate::string::KryosString);
        let mut idx = hash_key(str_hash, capacity);
        for _ in 0..capacity {
            let entry = &*entries.add(idx);
            if !entry.occupied {
                return 0;
            }
            if crate::string::kryos_string_eq(
                entry.key as *const crate::string::KryosString,
                key as *const crate::string::KryosString,
            ) {
                return 1;
            }
            idx = (idx + 1) & (capacity - 1);
        }
        0
    }
}

/// Delete a key from the map. Returns the old value, or 0 if not found.
/// Uses tombstone-free backward-shift deletion for open-addressing.
#[no_mangle]
pub extern "C" fn kryos_map_delete(map: i64, key: i64) -> i64 {
    // Deletes in place and RETURNS THE MAP HANDLE (the checker types
    // `map_delete(m, k) -> map`, and idiomatic use is `m = map_delete(m, k)`).
    // Returning the old value here made `m = map_delete(m, k)` overwrite `m`
    // with an i64, and the next map op dereferenced it -> segfault.
    if map == 0 {
        return map;
    }
    unsafe {
        let header = map as *mut MapHeader;
        let capacity = (*header).capacity as usize;
        let entries = (*header).entries;

        let mut idx = hash_key(key, capacity);
        for _ in 0..capacity {
            let entry = &*entries.add(idx);
            if !entry.occupied {
                return map;
            }
            if entry.key == key {
                // Mark as empty and backward-shift subsequent entries.
                (*entries.add(idx)).occupied = false;
                (*header).len -= 1;
                // Shift entries that may have been displaced by this slot.
                let mut j = (idx + 1) & (capacity - 1);
                for _ in 0..capacity {
                    let next = &*entries.add(j);
                    if !next.occupied {
                        break;
                    }
                    let natural = hash_key(next.key, capacity);
                    // Check if `next` belongs before the empty slot we created.
                    if (j > idx && (natural <= idx || natural > j))
                        || (j < idx && natural <= idx && natural > j)
                    {
                        let k = next.key;
                        let v = next.value;
                        (*entries.add(j)).occupied = false;
                        (*entries.add(idx)).key = k;
                        (*entries.add(idx)).value = v;
                        (*entries.add(idx)).occupied = true;
                        idx = j;
                    }
                    j = (j + 1) & (capacity - 1);
                }
                return map;
            }
            idx = (idx + 1) & (capacity - 1);
        }
        map
    }
}

/// Delete a string key from the map. Returns the old value, or 0 if not found.
#[no_mangle]
pub extern "C" fn kryos_map_delete_str(map: i64, key: i64) -> i64 {
    // Deletes in place and RETURNS THE MAP HANDLE (see kryos_map_delete).
    if map == 0 {
        return map;
    }
    unsafe {
        let header = map as *mut MapHeader;
        let capacity = (*header).capacity as usize;
        let entries = (*header).entries;

        let str_hash = crate::string::kryos_string_hash(key as *const crate::string::KryosString);
        let mut idx = hash_key(str_hash, capacity);
        for _ in 0..capacity {
            let entry = &*entries.add(idx);
            if !entry.occupied {
                return map;
            }
            if crate::string::kryos_string_eq(
                entry.key as *const crate::string::KryosString,
                key as *const crate::string::KryosString,
            ) {
                // The map owns its str keys (kryos_map_insert_str stores its own
                // copy; keys() hands out retained references): release the
                // removed one. The value is released by the caller, which
                // knows its type (1.4.1 leak map_delete).
                crate::string::kryos_string_free(entry.key as *mut crate::string::KryosString);
                (*entries.add(idx)).occupied = false;
                (*header).len -= 1;
                // Backward-shift for string-keyed entries.
                let mut j = (idx + 1) & (capacity - 1);
                for _ in 0..capacity {
                    let next = &*entries.add(j);
                    if !next.occupied {
                        break;
                    }
                    let next_hash = crate::string::kryos_string_hash(
                        next.key as *const crate::string::KryosString,
                    );
                    let natural = hash_key(next_hash, capacity);
                    if (j > idx && (natural <= idx || natural > j))
                        || (j < idx && natural <= idx && natural > j)
                    {
                        let k = next.key;
                        let v = next.value;
                        (*entries.add(j)).occupied = false;
                        (*entries.add(idx)).key = k;
                        (*entries.add(idx)).value = v;
                        (*entries.add(idx)).occupied = true;
                        idx = j;
                    }
                    j = (j + 1) & (capacity - 1);
                }
                return map;
            }
            idx = (idx + 1) & (capacity - 1);
        }
        map
    }
}

/// Return all keys as a KryosArray of i64 values.
#[no_mangle]
pub unsafe extern "C" fn kryos_map_keys(map: i64) -> i64 {
    if map == 0 {
        return crate::array::kryos_array_new(8, 0) as i64;
    }
    {
        let header = map as *const MapHeader;
        let capacity = (*header).capacity as usize;
        let entries = (*header).entries;
        let arr = crate::array::kryos_array_new(8, (*header).len);

        for i in 0..capacity {
            let entry = &*entries.add(i);
            if entry.occupied {
                crate::array::kryos_array_push(arr, entry.key);
            }
        }
        arr as i64
    }
}

/// Return all string keys as a KryosArray of KryosString handles.
#[no_mangle]
pub unsafe extern "C" fn kryos_map_keys_str(map: i64) -> i64 {
    // The array owns its elements (its drop frees each string), so each key
    // gets one more reference; the map keeps its own. Handing out the map's
    // handles bare let `let ks = keys(m)`'s drop free the map's keys.
    let arr = kryos_map_keys(map);
    let a = arr as *mut crate::array::KryosArray;
    if !a.is_null() && !(*a).data.is_null() {
        let data = (*a).data as *const i64;
        for i in 0..(*a).len as usize {
            crate::string::kryos_string_retain_opt(*data.add(i) as *mut crate::string::KryosString);
        }
    }
    arr
}

/// Clone a map - H20 (shift step 30) shares the underlying pointer.
///
/// Clone a map - refcount-based share (step 37 production hardening).
///
/// Maps share entry tables across @copy struct clones via ref_count.
/// Trade-off: mutation post-clone visible across all aliases. Stage-1
/// coding style replaces locals via function returns rather than mutating
/// shared state, so this is safe in practice. With refcounted free,
/// memory is bounded (no leak).
#[no_mangle]
pub extern "C" fn kryos_map_clone(map: i64) -> i64 {
    if map == 0 {
        return kryos_map_new();
    }
    unsafe {
        let header = map as *mut MapHeader;
        rc_atomic(header).fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    map
}

/// Retain a map - increment ref_count, return same pointer.
#[no_mangle]
pub extern "C" fn kryos_map_retain(map: i64) -> i64 {
    if map == 0 {
        return kryos_map_new();
    }
    unsafe {
        let header = map as *mut MapHeader;
        rc_atomic(header).fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    map
}

/// Borrow-to-own retain for container reads. Never mints on 0; in-place
/// increment only (see kryos_string_retain_opt).
#[no_mangle]
pub extern "C" fn kryos_map_retain_opt(map: i64) -> i64 {
    if map != 0 {
        unsafe {
            rc_atomic(map as *mut MapHeader).fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    0
}

/// Step 46c: refcounted free for maps. Retest after string_concat fix
/// to confirm whether map flakes were similar uninitialized-ref_count
/// bugs.
#[no_mangle]
pub extern "C" fn kryos_map_free(map: i64) {
    if map == 0 {
        return;
    }
    if crate::leak_on_zero() {
        // H41 pure no-op for bootstrap reliability.
        return;
    }
    unsafe {
        let header = map as *mut MapHeader;
        if crate::free_diag() {
            // Diagnostic mode: never dealloc; report over-frees.
            let rc = rc_atomic(header).load(std::sync::atomic::Ordering::Relaxed);
            if rc <= 0 {
                crate::diag_report(&format!(
                    "map DOUBLE-FREE rc={rc} len={} cap={}", (*header).len, (*header).capacity));
                return;
            }
            rc_atomic(header).fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        // Race-free guarded decrement -- see kryos_array_free.
        let a = rc_atomic(header);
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
        let capacity = (*header).capacity as usize;
        free_entries((*header).entries, capacity);
        // Recycle the header TYPE-STABLY (wiped to an inert sentinel; see
        // HeaderPool in lib.rs). Stale readers see an empty 0-capacity map
        // (all accessors guard capacity == 0); stale releases no-op on rc=0.
        (*header).len = 0;
        (*header).capacity = 0;
        (*header).entries = std::ptr::null_mut();
        rc_atomic(header).store(0, std::sync::atomic::Ordering::Release);
        MAP_HDR_POOL.put(header as *mut u8);
    }
}

/// Type-aware free for a map whose key and/or value is itself a heap type
/// (str/array/map). `kryos_map_free` above is fully type-erased -- an
/// occupied `MapEntry`'s `key`/`value` are opaque `i64`s to it, so even
/// though it correctly frees the entries buffer + header, it has NO WAY to
/// know one of those i64s is actually a pointer to heap data (e.g. the
/// per-entry deep-copied key string `kryos_map_insert_str` stores). That
/// content leaked unconditionally -- measured on a str-keyed `map<str,i64>`
/// rebuilt fresh every loop iteration: ~470 bytes/iter even after the map's
/// OWN header+entries were correctly freed every iteration.
///
/// Codegen calls this instead of `kryos_map_free` when the MIR-declared key
/// or value type is heap-typed, passing simple kind flags resolved at
/// compile time (0=scalar, 1=str, 2=array, 3=map). One level deep only --
/// matches `retain_struct_heap_fields`'s established scope: a nested
/// container's OWN heap-typed contents (e.g. a `map<str, [str]>` value's
/// string elements) are not walked recursively here.
///
/// Maps only ever have a scalar or Str key (the `_str`-suffixed runtime
/// entry points are the only two shapes `kryos_map_insert*`/`kryos_map_get*`
/// come in), so `key_kind` is effectively boolean (0 or 1) in practice, but
/// takes the same 0..=3 encoding as `value_kind` for symmetry with the
/// caller's dispatch.
///
/// `value_elem_kind` is consulted ONLY when `value_kind == 2` (the value is
/// itself an Array): it names the ARRAY'S element kind (same 0..=3 encoding)
/// so an array-of-heap-typed-elements value (`map<K, [str]>`, `map<K,
/// [[i64]]>`, ...) routes through the element-aware `kryos_array_free_typed`
/// instead of the type-erased `kryos_array_free`, which only freed the
/// array's own flat data buffer + header and leaked every element's heap
/// content unconditionally (measured: `map<i64, [str]>` leaked ~130MB/2M
/// iters on both backends even though the map's own header+entries were
/// freed correctly every iteration -- a plain named `[str]` local's own
/// scope-end drop already used an element-aware path on both backends;
/// only a map ENTRY's array value skipped it). Ignored (pass 0) for any
/// other `value_kind`.
#[no_mangle]
pub extern "C" fn kryos_map_free_typed(map: i64, key_kind: i64, value_kind: i64, value_elem_kind: i64) {
    if map == 0 {
        return;
    }
    if crate::leak_on_zero() {
        return;
    }
    unsafe {
        let header = map as *mut MapHeader;
        if crate::free_diag() {
            // Diagnostic mode: never dealloc; report over-frees. Mirrors
            // kryos_map_free's diag branch exactly -- entry content is not
            // walked in diag mode either (nothing is ever freed in this
            // mode, so there is nothing to leak-check here beyond the
            // header's own rc, which is already covered by kryos_map_free's
            // reporting path when this same map is also dropped there).
            let rc = rc_atomic(header).load(std::sync::atomic::Ordering::Relaxed);
            if rc <= 0 {
                crate::diag_report(&format!(
                    "map DOUBLE-FREE rc={rc} len={} cap={}", (*header).len, (*header).capacity));
                return;
            }
            // The last reference releases its entries' heap keys/values here
            // too (the releases only decrement in this mode), so an
            // over-release of a key, value or inner map is REPORTED instead of
            // never exercised.
            if rc == 1 {
                let capacity = (*header).capacity as usize;
                let entries = (*header).entries;
                for i in 0..capacity {
                    let entry = &*entries.add(i);
                    if entry.occupied {
                        free_entry_slot(entry.key, key_kind, 0);
                        free_entry_slot(entry.value, value_kind, value_elem_kind);
                    }
                }
            }
            rc_atomic(header).fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        // Race-free guarded decrement -- see kryos_array_free.
        let a = rc_atomic(header);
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
        // Last reference: free each occupied entry's heap-typed key/value
        // BEFORE the entries buffer itself is deallocated below.
        if key_kind != 0 || value_kind != 0 {
            let capacity = (*header).capacity as usize;
            let entries = (*header).entries;
            for i in 0..capacity {
                let entry = &*entries.add(i);
                if entry.occupied {
                    free_entry_slot(entry.key, key_kind, 0);
                    free_entry_slot(entry.value, value_kind, value_elem_kind);
                }
            }
        }
        let capacity = (*header).capacity as usize;
        free_entries((*header).entries, capacity);
        (*header).len = 0;
        (*header).capacity = 0;
        (*header).entries = std::ptr::null_mut();
        rc_atomic(header).store(0, std::sync::atomic::Ordering::Release);
        MAP_HDR_POOL.put(header as *mut u8);
    }
}

/// Free a `map<K, S>` / `map<K, E>` whose values are struct or enum boxes:
/// on the LAST reference, each value is released through `value_drop`, the
/// value type's own `__kryos_drop_<T>` helper (owner-aware), and each key per
/// `key_kind` as in `kryos_map_free_typed`. The type-erased runtime cannot
/// drop a struct by itself, so `kryos_map_free_typed` left every struct/enum
/// value behind (~200 bytes per one-entry map built and dropped). Under
/// KRYOS_FREE_DIAG the values are released too (nothing is deallocated in
/// that mode), so the diag harness sees an over-release here.
#[no_mangle]
pub extern "C" fn kryos_map_free_with(map: i64, key_kind: i64, value_drop: extern "C" fn(i64)) {
    map_free_releasing(map, key_kind, &|v| value_drop(v));
}

/// A `map<K, (..)>` with TUPLE values: release each value's str/array/map
/// elements (`kinds`: 4 bits per element, element 0 lowest -- 1 str, 2 array,
/// 3 map), then the value itself. `boxed` 1 = the LLVM layout (a
/// `kryos_calloc` box, the array element's, holding the inline tuple, every
/// element one 8-byte slot -- the compiler
/// only selects this for such tuples), 0 = the Cranelift layout (a tuple
/// KryosArray handle). Tuple values were never released.
#[no_mangle]
pub extern "C" fn kryos_map_free_tuple_values(map: i64, key_kind: i64, kinds: i64, boxed: i64) {
    map_free_releasing(map, key_kind, &|v| unsafe {
        if boxed == 1 {
            release_tuple_box(v, kinds);
        } else {
            crate::array::kryos_tuple_release(v as *mut crate::array::KryosArray, kinds);
        }
    });
}

/// One owner of an LLVM tuple map value (v1.5: a `kryos_calloc` box with an
/// owner word, the array element's box; inline 8-byte slots): the elements
/// and the box go with the last owner.
unsafe fn release_tuple_box(v: i64, kinds: i64) {
    let p = v as *mut u8;
    if crate::alloc::kryos_struct_release_shared(p) != 0 {
        return;
    }
    let slots = v as *const i64;
    for i in 0..16 {
        let k = (kinds >> (i * 4)) & 0xF;
        if k != 0 {
            free_entry_slot(*slots.add(i), k, 0);
        }
    }
    crate::alloc::kryos_free(p);
}

/// The value a tuple-valued map slot held before `m[k] = v` replaced it:
/// release it unless the store put the same handle back. LLVM layout (calloc
/// box); `kryos_tuple_handle_release_if_ne` is the Cranelift one. MIR emits
/// the handle name and the LLVM backend renames it.
#[no_mangle]
pub unsafe extern "C" fn kryos_tuple_box_release_if_ne(old: i64, new: i64, kinds: i64) -> i64 {
    if old != 0 && old != new {
        release_tuple_box(old, kinds);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn kryos_tuple_handle_release_if_ne(old: i64, new: i64, kinds: i64) -> i64 {
    if old != 0 && old != new {
        crate::array::kryos_tuple_release(old as *mut crate::array::KryosArray, kinds);
    }
    0
}

fn map_free_releasing(map: i64, key_kind: i64, value_release: &dyn Fn(i64)) {
    if map == 0 {
        return;
    }
    if crate::leak_on_zero() {
        return;
    }
    unsafe {
        let header = map as *mut MapHeader;
        let release_values = |header: *mut MapHeader| {
            let capacity = (*header).capacity as usize;
            let entries = (*header).entries;
            for i in 0..capacity {
                let entry = &*entries.add(i);
                if entry.occupied && entry.value != 0 {
                    value_release(entry.value);
                }
            }
        };
        if crate::free_diag() {
            let rc = rc_atomic(header).load(std::sync::atomic::Ordering::Relaxed);
            if rc <= 0 {
                crate::diag_report(&format!(
                    "map DOUBLE-FREE rc={rc} len={} cap={}", (*header).len, (*header).capacity));
                return;
            }
            if rc == 1 {
                release_values(header);
            }
            rc_atomic(header).fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        let a = rc_atomic(header);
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
        release_values(header);
        if key_kind != 0 {
            let capacity = (*header).capacity as usize;
            let entries = (*header).entries;
            for i in 0..capacity {
                let entry = &*entries.add(i);
                if entry.occupied {
                    free_entry_slot(entry.key, key_kind, 0);
                }
            }
        }
        let capacity = (*header).capacity as usize;
        free_entries((*header).entries, capacity);
        (*header).len = 0;
        (*header).capacity = 0;
        (*header).entries = std::ptr::null_mut();
        rc_atomic(header).store(0, std::sync::atomic::Ordering::Release);
        MAP_HDR_POOL.put(header as *mut u8);
    }
}

/// Free one entry slot's key or value handle according to its compile-time
/// kind (0=scalar: no-op, 1=str, 2=array, 3=map). Used only by
/// `kryos_map_free_typed`, which has already confirmed the map itself is
/// dropping its LAST reference before calling this. `elem_kind` is the
/// array's element kind (see `kryos_map_free_typed`'s doc comment); only
/// meaningful when `kind == 2`, ignored otherwise (the key call site always
/// passes 0).
pub(crate) unsafe fn free_entry_slot(handle: i64, kind: i64, elem_kind: i64) {
    match kind {
        1 => crate::string::kryos_string_free(handle as *mut crate::string::KryosString),
        2 => {
            if elem_kind != 0 {
                crate::array::kryos_array_free_typed(
                    handle as *mut crate::array::KryosArray,
                    elem_kind,
                )
            } else {
                crate::array::kryos_array_free(handle as *mut crate::array::KryosArray)
            }
        }
        // A map-valued entry: `elem_kind` packs the inner map's key kind
        // (bits 4-7) and value kind (bits 0-3), so its own heap keys and
        // values are released too (a `map<str, map<str, T>>` leaked every
        // inner key), and above them, from bit 8, the inner map's own
        // `value_elem_kind` -- one level per 8 bits, so a third level down is
        // freed typed as well (it leaked every key).
        3 => {
            if elem_kind != 0 {
                kryos_map_free_typed(handle, (elem_kind >> 4) & 0xF, elem_kind & 0xF, elem_kind >> 8)
            } else {
                kryos_map_free(handle)
            }
        }
        // A closure value: one reference, released like any arc object (a
        // `map<_, fn>` never released its closures).
        5 => crate::arc::kryos_arc_release(handle as *mut u8),
        _ => {}
    }
}

/// Independent top-level COPY of a map for the `spawn` capture boundary.
/// `kryos_map_clone` is a retain (shared handle) -- adequate everywhere the
/// language's shared-map semantics apply, but a map captured by a real OS
/// thread must be a SNAPSHOT: the doc contract is that a spawn block's
/// assignments do not mutate the parent, and a shared bucket table mutated
/// from two threads is also a data race (the rc is atomic; the entries are
/// not). Copies the entry table; heap-typed keys/values are RETAINED
/// (shared sub-objects, same depth as every other capture boundary), so
/// insert/delete/set on either side stays local to that side.
/// Kinds: 0=scalar, 1=str, 2=array, 3=map (same encoding as
/// `kryos_map_free_typed`).
#[no_mangle]
pub extern "C" fn kryos_map_snapshot(map: i64, key_kind: i64, value_kind: i64) -> i64 {
    if map == 0 {
        return kryos_map_new();
    }
    unsafe {
        let src = map as *mut MapHeader;
        let capacity = (*src).capacity as usize;
        if capacity == 0 {
            return kryos_map_new();
        }
        let layout = Layout::from_size_align_unchecked(std::mem::size_of::<MapHeader>(), 8);
        let ptr = MAP_HDR_POOL.get().unwrap_or_else(|| alloc_zeroed(layout));
        if ptr.is_null() {
            return 0;
        }
        let dst = ptr as *mut MapHeader;
        // The copy must keep the EXACT source capacity: entries are copied at
        // their existing bucket indices, and probe sequences are a function
        // of (hash mod capacity) -- a different table size would orphan them.
        let entries = alloc_entries(capacity);
        if entries.is_null() {
            dealloc(ptr, layout);
            return 0;
        }
        (*dst).len = (*src).len;
        (*dst).capacity = capacity as i64;
        (*dst).entries = entries;
        (*dst).ref_count = 1;
        let src_entries = (*src).entries;
        for i in 0..capacity {
            let e = &*src_entries.add(i);
            if e.occupied {
                retain_entry_slot(e.key, key_kind);
                retain_entry_slot(e.value, value_kind);
                *entries.add(i) = MapEntry {
                    key: e.key,
                    value: e.value,
                    occupied: true,
                };
            }
        }
        ptr as i64
    }
}

/// Retain one entry slot's key or value handle according to its
/// compile-time kind (0=scalar: no-op, 1=str, 2=array, 3=map). The retain
/// mirror of `free_entry_slot`, used by `kryos_map_snapshot`.
unsafe fn retain_entry_slot(handle: i64, kind: i64) {
    if handle == 0 {
        return;
    }
    match kind {
        1 => {
            crate::string::kryos_string_retain_opt(handle as *mut crate::string::KryosString);
        }
        2 => {
            crate::array::kryos_array_retain_opt(handle as *mut crate::array::KryosArray);
        }
        3 => {
            kryos_map_retain(handle);
        }
        5 => {
            crate::arc::kryos_arc_retain(handle as *mut u8);
        }
        _ => {}
    }
}

/// Reassignment release: free `old` unless it is the SAME handle as `new`.
/// Map handles are i64; 0 = uninitialized. Emitted by the compiler before
/// storing a new value into a mutable map local.
#[no_mangle]
pub extern "C" fn kryos_map_release_if_ne(old: i64, new: i64) -> i64 {
    if old != 0 && old != new {
        kryos_map_free(old);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_and_insert() {
        let map = kryos_map_new();
        assert_ne!(map, 0);
        kryos_map_insert(map, 1, 100);
        kryos_map_insert(map, 2, 200);
        assert_eq!(kryos_map_len(map), 2);
        assert_eq!(kryos_map_get(map, 1), 100);
        assert_eq!(kryos_map_get(map, 2), 200);
        assert_eq!(kryos_map_get(map, 3), 0); // not found
        kryos_map_free(map);
    }

    #[test]
    fn overwrite_key() {
        let map = kryos_map_new();
        kryos_map_insert(map, 1, 100);
        kryos_map_insert(map, 1, 999);
        assert_eq!(kryos_map_len(map), 1);
        assert_eq!(kryos_map_get(map, 1), 999);
        kryos_map_free(map);
    }

    #[test]
    fn empty_map() {
        let map = kryos_map_new();
        assert_eq!(kryos_map_len(map), 0);
        assert_eq!(kryos_map_get(map, 42), 0);
        kryos_map_free(map);
    }

    #[test]
    fn null_safety() {
        kryos_map_insert(0, 1, 1);
        assert_eq!(kryos_map_get(0, 1), 0);
        assert_eq!(kryos_map_len(0), 0);
        kryos_map_free(0);
    }

    #[test]
    fn resize_under_load() {
        let map = kryos_map_new();
        // Insert enough entries to trigger multiple resizes.
        // Initial capacity is 16, load factor 0.75 → resize at 13.
        for i in 0..100 {
            kryos_map_insert(map, i, i * 10);
        }
        assert_eq!(kryos_map_len(map), 100);
        // Verify all entries survived the resizes.
        for i in 0..100 {
            assert_eq!(kryos_map_get(map, i), i * 10);
        }
        kryos_map_free(map);
    }

    #[test]
    fn resize_preserves_overwrites() {
        let map = kryos_map_new();
        for i in 0..50 {
            kryos_map_insert(map, i, i);
        }
        // Overwrite all values.
        for i in 0..50 {
            kryos_map_insert(map, i, i + 1000);
        }
        assert_eq!(kryos_map_len(map), 50);
        for i in 0..50 {
            assert_eq!(kryos_map_get(map, i), i + 1000);
        }
        kryos_map_free(map);
    }

    #[test]
    fn clone_map() {
        // Step 37+ semantics: kryos_map_clone is a refcount retain, not a
        // deep copy. The returned handle is the same pointer as the source,
        // sharing the underlying entry table. Reflects the share-everywhere
        // model that unblocked stage-1 self-compile.
        let map = kryos_map_new();
        kryos_map_insert(map, 1, 100);
        kryos_map_insert(map, 2, 200);
        kryos_map_insert(map, 3, 300);

        let cloned = kryos_map_clone(map);
        assert_eq!(map, cloned, "clone returns same pointer (share semantics)");
        assert_eq!(kryos_map_len(cloned), 3);
        assert_eq!(kryos_map_get(cloned, 1), 100);
        assert_eq!(kryos_map_get(cloned, 2), 200);
        assert_eq!(kryos_map_get(cloned, 3), 300);

        // Mutating "original" also mutates "clone" -- they alias the same
        // entry table. This is the trade-off accepted for stage-1's coding
        // style (functions return new structs rather than mutating shared
        // state).
        kryos_map_insert(map, 1, 999);
        assert_eq!(kryos_map_get(cloned, 1), 999, "mutation visible across aliases");

        kryos_map_free(map);
        kryos_map_free(cloned);
    }

    #[test]
    fn clone_null_map() {
        let cloned = kryos_map_clone(0);
        assert_ne!(cloned, 0);
        assert_eq!(kryos_map_len(cloned), 0);
        kryos_map_free(cloned);
    }
}
