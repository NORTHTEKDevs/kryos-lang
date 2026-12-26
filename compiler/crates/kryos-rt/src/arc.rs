//! Atomic Reference Counting runtime for Kryos.
//!
//! Every ARC-managed object has an ArcHeader prepended to the user data.
//! The pointer returned to Kryos user code points past the header to the
//! payload. All bookkeeping (retain, release, drop) operates via the header.
//!
//! Memory layout:
//!   [ArcHeader | user data ... ]
//!   ^                ^
//!   |                |-- ptr returned to user
//!   |-- actual allocation start

use std::alloc::Layout;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

/// Sentinel value used to detect valid ArcHeaders. Helps the runtime avoid
/// dereferencing non-ARC pointers (e.g. static function pointers wrapped
/// as closures) when retain/release is called defensively.
pub const ARC_MAGIC: u64 = 0xA7C0_DEAD_BEEF_CAFEu64;

/// Sentinel written over `magic` when KRYOS_FREE_DIAG=1 quarantines a block
/// at refcount zero (instead of deallocating). A retain/release that later
/// sees this magic is a use-after-free the normal allocator would have
/// turned into silent heap corruption.
pub const ARC_FREED_MAGIC: u64 = 0xF7EE_DEAD_0000_0001u64;

/// False until the first thread other than the main one can run (a `spawn`
/// block, an actor, a cooperative task: each calls `note_thread_start` before
/// it starts the thread). While false nothing else can touch a reference
/// count, so retain / release use a plain load + store instead of an atomic
/// read-modify-write -- the count of an arc that never crosses a thread needs
/// no atomicity, and a `lock xadd` per retain and release dominated programs
/// that build and free millions of `shared` nodes.
static MULTI_THREADED: AtomicBool = AtomicBool::new(false);

/// Called by every runtime path that starts an OS thread, BEFORE the thread
/// exists: the spawn itself orders this store before anything the new thread
/// reads, and every later retain / release is atomic.
pub fn note_thread_start() {
    MULTI_THREADED.store(true, Ordering::SeqCst);
}

/// 0 = not probed, 1 = plain (the fast retain / release), 2 = a diagnostic
/// mode (`KRYOS_LEAK_ON_ZERO`, `KRYOS_FREE_DIAG`) wants the checked path.
static ARC_MODE: AtomicU8 = AtomicU8::new(0);

#[inline(always)]
fn plain_mode() -> bool {
    match ARC_MODE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let diag = crate::leak_on_zero() || crate::free_diag();
            ARC_MODE.store(if diag { 2 } else { 1 }, Ordering::Relaxed);
            !diag
        }
    }
}

/// Header prepended to every ARC-managed allocation.
#[repr(C)]
pub struct ArcHeader {
    /// Sentinel - must equal ARC_MAGIC. Checked by retain/release to avoid
    /// touching non-ARC memory (e.g. static fn pointers wrapped as closures).
    pub magic: u64,
    /// Current reference count (starts at 1).
    pub ref_count: AtomicUsize,
    /// Optional destructor called when ref_count reaches 0.
    /// Receives the user-data pointer (NOT the header pointer).
    pub drop_fn: Option<extern "C" fn(*mut u8)>,
    /// Size of the user data region (excluding the header).
    pub size: usize,
    /// Alignment of the user data region.
    pub align: usize,
}

/// Compute the combined Layout for ArcHeader + payload and the offset to the
/// payload start.
fn arc_layout(size: usize, align: usize) -> Option<(Layout, usize)> {
    let header_layout = Layout::new::<ArcHeader>();
    let payload_layout = Layout::from_size_align(size, align).ok()?;
    let (combined, offset) = header_layout.extend(payload_layout).ok()?;
    Some((combined.pad_to_align(), offset))
}

/// Recover the ArcHeader pointer from a user-data pointer and the alignment
/// that was used when allocating.
///
/// # Safety
/// `ptr` must have been returned by `kryos_arc_alloc`.
unsafe fn header_from_user_ptr(ptr: *mut u8, align: usize) -> *mut ArcHeader {
    let header_layout = Layout::new::<ArcHeader>();
    // We only need the offset, so we use size=1 -- the offset depends only
    // on the alignment, not the payload size.
    let payload_layout = Layout::from_size_align(1, align).unwrap();
    let (_, offset) = header_layout.extend(payload_layout).unwrap();
    ptr.sub(offset) as *mut ArcHeader
}

/// Recover the ArcHeader from a user pointer.
///
/// Since we enforce align >= align_of::<ArcHeader>() in kryos_arc_alloc,
/// and for all such alignments Layout::extend produces a deterministic offset,
/// we first probe at the minimum alignment, read the stored align, and
/// recompute if necessary.
///
/// # Safety
/// `ptr` must have been returned by `kryos_arc_alloc`.
unsafe fn header_from_ptr(ptr: *mut u8) -> *mut ArcHeader {
    let min_align = std::mem::align_of::<ArcHeader>();
    let candidate = header_from_user_ptr(ptr, min_align);
    let stored_align = (*candidate).align;
    if stored_align == min_align {
        candidate
    } else {
        header_from_user_ptr(ptr, stored_align)
    }
}

/// Allocate an ARC-managed object with the given payload size and alignment.
///
/// The returned pointer points to the user data area. The reference count
/// starts at 1. The drop function is initially None; set it with
/// `kryos_arc_set_drop`.
///
/// Returns null on allocation failure or zero size.
#[no_mangle]
pub extern "C" fn kryos_arc_alloc(size: usize, align: usize) -> *mut u8 {
    if size == 0 {
        return std::ptr::null_mut();
    }
    // Ensure alignment is at least that of ArcHeader so header recovery works.
    let effective_align = align.max(std::mem::align_of::<ArcHeader>());

    let (combined, offset) = match arc_layout(size, effective_align) {
        Some(v) => v,
        None => return std::ptr::null_mut(),
    };

    // Blocks of the common 8-byte alignment come from the per-thread pool (a
    // freelist pop instead of a system allocation: a freed `shared` node is the
    // next one built, hot in cache); `free_block` returns them there. The size
    // class is recomputed from the header's `size` at free time.
    let base = if effective_align <= 8 {
        crate::alloc::pool_alloc(combined.size())
    } else {
        // SAFETY: combined layout has non-zero size.
        unsafe { std::alloc::alloc(combined) }
    };
    if base.is_null() {
        return std::ptr::null_mut();
    }

    // Initialize the header.
    let header = base as *mut ArcHeader;
    unsafe {
        header.write(ArcHeader {
            magic: ARC_MAGIC,
            ref_count: AtomicUsize::new(1),
            drop_fn: None,
            size,
            align: effective_align,
        });
    }

    // Zero the user-data region. Boxed aggregates (e.g. @copy structs
    // stored into arrays via the LLVM backend's struct->i64 boxing) are
    // written field-by-field; any byte NOT covered by an explicit store
    // (struct padding, or a field the producer left undef) would otherwise
    // hold allocator garbage that reads non-deterministically -> the
    // self-host emits different object bytes each run. Zeroing here matches
    // the Cranelift backend's calloc semantics and makes boxed reads
    // deterministic.
    unsafe {
        std::ptr::write_bytes(base.add(offset), 0, size);
    }

    crate::allocstats::note_arc_alloc();

    // Return pointer to user data (base + offset).
    unsafe { base.add(offset) }
}

/// Validate that a pointer looks like a real ARC-allocated object by checking
/// the magic sentinel. Returns true only if the pointer is non-null AND the
/// preceding header carries the expected magic value.
///
/// This protects against retain/release being called on static function
/// pointers or other non-ARC memory that the front-end currently treats as
/// closures (a known limitation of the Function-typed ABI).
///
/// # Safety
/// Reads from `ptr - sizeof(ArcHeader)` if `ptr` is non-null. Caller must
/// ensure the address space is at least readable at that offset; in practice
/// the only failure mode is a SIGSEGV from unmapped memory, which we cannot
/// guard against without a signal handler. The magic check filters out the
/// common case of static-data pointers.
unsafe fn is_arc_ptr(ptr: *mut u8) -> bool {
    // -1 is the error handle of the `json_*` builtins (`json_parse` of bad
    // text): a value a handle slot can hold that no block ever has.
    if ptr.is_null() || ptr as usize == usize::MAX {
        return false;
    }
    let min_align = std::mem::align_of::<ArcHeader>();
    let candidate = header_from_user_ptr(ptr, min_align);
    // Read the magic field at a fixed offset. We use std::ptr::read_unaligned
    // since `candidate` may be inside an arbitrary page.
    let magic = std::ptr::read_unaligned(&(*candidate).magic as *const u64);
    magic == ARC_MAGIC
}

/// Atomically increment the reference count of an ARC object.
///
/// Defensive: silently no-ops on non-ARC pointers (detected via magic sentinel),
/// so the front-end can uniformly emit retain/release for Function-typed
/// values even when the underlying value is a static function pointer.
///
/// # Safety
/// `ptr` must either be null, a real `kryos_arc_alloc` return, or a pointer
/// whose preceding bytes are readable (so the magic check can run).
#[no_mangle]
pub extern "C" fn kryos_arc_retain(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        if plain_mode() {
            if !is_arc_ptr(ptr) {
                return;
            }
            let header = header_from_ptr(ptr);
            if MULTI_THREADED.load(Ordering::Relaxed) {
                (*header).ref_count.fetch_add(1, Ordering::Relaxed);
            } else {
                let c = (*header).ref_count.load(Ordering::Relaxed);
                (*header).ref_count.store(c.wrapping_add(1), Ordering::Relaxed);
            }
            return;
        }
        if crate::free_diag() && is_freed_arc_ptr(ptr) {
            crate::diag_report("arc RETAIN-AFTER-FREE");
            return;
        }
        if !is_arc_ptr(ptr) {
            return;
        }
        let header = header_from_ptr(ptr);
        (*header).ref_count.fetch_add(1, Ordering::Relaxed);
    }
}

/// Take one more reference to the arc block `ptr` only while its count is
/// above zero; `false` when the last reference is already gone (its drop is
/// running or about to). A registry that can see a block between the final
/// release and the drop unregistering it (`std::json`'s node table) uses this
/// instead of `kryos_arc_retain`, which would revive a dying block (1.4.1).
pub fn arc_try_retain(ptr: *mut u8) -> bool {
    if ptr.is_null() {
        return false;
    }
    unsafe {
        if !is_arc_ptr(ptr) {
            return false;
        }
        let header = header_from_ptr(ptr);
        let mut cur = (*header).ref_count.load(Ordering::Acquire);
        loop {
            if cur == 0 {
                return false;
            }
            match (*header).ref_count.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(now) => cur = now,
            }
        }
    }
}

/// Diag-mode check: does this pointer's header carry the quarantine magic?
unsafe fn is_freed_arc_ptr(ptr: *mut u8) -> bool {
    if ptr as usize == usize::MAX {
        return false;
    }
    let min_align = std::mem::align_of::<ArcHeader>();
    let candidate = header_from_user_ptr(ptr, min_align);
    std::ptr::read_unaligned(&(*candidate).magic as *const u64) == ARC_FREED_MAGIC
}

/// 1.4.1 verifier round 38 (V38-7): release one reference to the box of a
/// plain enum value (no droppable payload). An array literal boxes such an
/// element with `kryos_calloc`, other paths with `kryos_arc_alloc`; the drop
/// stub used `kryos_arc_release` alone, which ignores a `calloc` box (one box
/// leaked per element). An ARC block (live or quarantined) goes to
/// `kryos_arc_release`, anything else to `kryos_free`.
#[no_mangle]
pub extern "C" fn kryos_enum_box_release(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    let arc = unsafe { is_arc_ptr(ptr) || is_freed_arc_ptr(ptr) };
    if arc {
        kryos_arc_release(ptr);
    } else {
        crate::alloc::kryos_free(ptr);
    }
}

/// Atomically decrement the reference count. When it reaches zero, calls the
/// drop function (if set) and deallocates the memory.
///
/// # Safety
/// `ptr` must have been returned by `kryos_arc_alloc` and the caller must
/// own a reference.
#[no_mangle]
pub extern "C" fn kryos_arc_release(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    if plain_mode() {
        unsafe {
            if !is_arc_ptr(ptr) {
                return;
            }
            let header = header_from_ptr(ptr);
            if MULTI_THREADED.load(Ordering::Relaxed) {
                // Use Release ordering on decrement so all prior writes are
                // visible before we potentially drop.
                if (*header).ref_count.fetch_sub(1, Ordering::Release) == 1 {
                    // Synchronize with all prior Release decrements.
                    std::sync::atomic::fence(Ordering::Acquire);
                    free_block_bounded(ptr, header);
                }
            } else {
                let c = (*header).ref_count.load(Ordering::Relaxed);
                (*header).ref_count.store(c.wrapping_sub(1), Ordering::Relaxed);
                if c == 1 {
                    free_block_bounded(ptr, header);
                }
            }
        }
        return;
    }
    // Diagnostic / safety knob: when KRYOS_LEAK_ON_ZERO=1, never free ARC
    // objects. Used to test whether premature ARC release of boxed @copy
    // struct elements is the source of stage-1 codegen non-determinism.
    if crate::leak_on_zero() {
        return;
    }
    unsafe {
        if crate::free_diag() {
            // Diagnostic mode: quarantine at zero instead of deallocating;
            // report any touch of a quarantined block.
            if is_freed_arc_ptr(ptr) {
                crate::diag_report(&format!("arc RELEASE-AFTER-FREE ptr={ptr:p}"));
                return;
            }
            if !is_arc_ptr(ptr) {
                return;
            }
            let header = header_from_ptr(ptr);
            let prev = (*header).ref_count.fetch_sub(1, Ordering::Release);
            if prev == 1 {
                // Quarantine: poison the magic, skip drop_fn + dealloc.
                std::ptr::write_unaligned(&mut (*header).magic as *mut u64, ARC_FREED_MAGIC);
                crate::allocstats::note_arc_free();
            } else if prev == 0 || prev > usize::MAX / 2 {
                crate::diag_report(&format!("arc UNDERFLOW-RELEASE prev={prev} ptr={ptr:p}"));
            }
            return;
        }
        if !is_arc_ptr(ptr) {
            return;
        }
        let header = header_from_ptr(ptr);

        // Use Release ordering on decrement so all prior writes are visible
        // before we potentially drop.
        let prev = (*header).ref_count.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            // Synchronize with all prior Release decrements.
            std::sync::atomic::fence(Ordering::Acquire);

            free_block_bounded(ptr, header);
        }
    }
}

/// How much native stack nested drops may use below the outermost free
/// before a block whose count reached zero is queued instead of dropped in
/// place.
const MAX_DROP_STACK: usize = 32 * 1024;

thread_local! {
    /// Stack address of the outermost free in progress on this thread (0 when
    /// none): one read per nested free, a write only at the outermost.
    static DROP_BASE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Number of blocks waiting in `DROP_PENDING`, so the outermost free
    /// touches the queue only when something was deferred.
    static DROP_NPEND: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DROP_PENDING: std::cell::RefCell<Vec<*mut u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Free a block whose count just reached zero. A long `shared` chain (a list
/// of a million nodes) frees node by node through the drop function, so the
/// plain recursion overflows the stack: once the nested frees have used
/// `MAX_DROP_STACK` bytes of stack the block is queued, and the outermost free
/// drains the queue iteratively. The queued block's count is already zero and
/// nothing else can reach it.
///
/// # Safety
/// `ptr` is an arc block (`header` its header) whose reference count this
/// thread just took to zero.
unsafe fn free_block_bounded(ptr: *mut u8, header: *mut ArcHeader) {
    // No drop function: nothing nested can follow, free in place.
    if (*header).drop_fn.is_none() {
        free_block(ptr);
        return;
    }
    let here = &ptr as *const *mut u8 as usize;
    let base = DROP_BASE.with(|b| b.get());
    if base == 0 {
        DROP_BASE.with(|b| b.set(here));
        free_block(ptr);
        if DROP_NPEND.with(|n| n.get()) != 0 {
            loop {
                let next = DROP_PENDING.with(|q| q.borrow_mut().pop());
                match next {
                    Some(p) => {
                        DROP_NPEND.with(|n| n.set(n.get() - 1));
                        free_block(p)
                    }
                    None => break,
                }
            }
        }
        DROP_BASE.with(|b| b.set(0));
        return;
    }
    if base.abs_diff(here) > MAX_DROP_STACK {
        DROP_PENDING.with(|q| q.borrow_mut().push(ptr));
        DROP_NPEND.with(|n| n.set(n.get() + 1));
        return;
    }
    free_block(ptr);
}

/// Run the drop function and deallocate an arc block whose count is zero.
unsafe fn free_block(ptr: *mut u8) {
    let header = header_from_ptr(ptr);
    // Read fields before deallocation.
    let drop_fn = (*header).drop_fn;
    let size = (*header).size;
    let align = (*header).align;

    // Call drop function if set.
    if let Some(f) = drop_fn {
        f(ptr);
    }

    // Deallocate the entire block.
    crate::allocstats::note_arc_free();
    let (combined, _) = arc_layout(size, align).unwrap();
    if align <= 8 {
        crate::alloc::pool_free(header as *mut u8, combined.size());
    } else {
        std::alloc::dealloc(header as *mut u8, combined);
    }
}

/// Set the drop function for an ARC-managed object.
///
/// The drop function receives the user-data pointer when the reference count
/// reaches zero, before the memory is freed.
#[no_mangle]
pub extern "C" fn kryos_arc_set_drop(ptr: *mut u8, drop_fn: extern "C" fn(*mut u8)) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        if !is_arc_ptr(ptr) {
            return;
        }
        let header = header_from_ptr(ptr);
        (*header).drop_fn = Some(drop_fn);
    }
}

/// Drop thunks for a `shared` block whose payload is one heap handle (a str,
/// array, map, closure or another arc) stored in its 8-byte slot: the last
/// reference releases the payload too. Without them every `shared` str / array /
/// map / closure leaked its payload (1.4.1 leak shared_nonstruct_payload). The
/// codegens pick the thunk from the payload's MIR type
/// (`kryos_mir::ir::arc_payload_drop_fn`). Kinds follow `free_entry_slot`:
/// 1 str, 2 array (element kind second), 3 map (packed key/value kinds), 5 arc.
macro_rules! arc_payload_drop {
    ($name:ident, $kind:expr, $elem:expr) => {
        #[no_mangle]
        pub extern "C" fn $name(p: *mut u8) {
            if p.is_null() {
                return;
            }
            unsafe {
                let h = std::ptr::read_unaligned(p as *const i64);
                if h != 0 {
                    crate::map::free_entry_slot(h, $kind, $elem);
                }
            }
        }
    };
}
arc_payload_drop!(kryos_arc_drop_str, 1, 0);
arc_payload_drop!(kryos_arc_drop_arc, 5, 0);
arc_payload_drop!(kryos_arc_drop_arr, 2, 0);
arc_payload_drop!(kryos_arc_drop_arr_str, 2, 1);
arc_payload_drop!(kryos_arc_drop_arr_arr, 2, 2);
arc_payload_drop!(kryos_arc_drop_arr_map, 2, 3);
arc_payload_drop!(kryos_arc_drop_arr_arc, 2, 5);
// Maps: `(key kind << 4) | value kind`, as `free_entry_slot` unpacks for kind 3.
arc_payload_drop!(kryos_arc_drop_map_ii, 3, 0x00);
arc_payload_drop!(kryos_arc_drop_map_is, 3, 0x01);
arc_payload_drop!(kryos_arc_drop_map_ia, 3, 0x02);
arc_payload_drop!(kryos_arc_drop_map_im, 3, 0x03);
arc_payload_drop!(kryos_arc_drop_map_if, 3, 0x05);
arc_payload_drop!(kryos_arc_drop_map_si, 3, 0x10);
arc_payload_drop!(kryos_arc_drop_map_ss, 3, 0x11);
arc_payload_drop!(kryos_arc_drop_map_sa, 3, 0x12);
arc_payload_drop!(kryos_arc_drop_map_sm, 3, 0x13);
arc_payload_drop!(kryos_arc_drop_map_sf, 3, 0x15);

/// Every payload drop thunk above, for the JIT's symbol table.
pub const ARC_PAYLOAD_DROPS: &[(&str, extern "C" fn(*mut u8))] = &[
    ("kryos_arc_drop_str", kryos_arc_drop_str),
    ("kryos_arc_drop_arc", kryos_arc_drop_arc),
    ("kryos_arc_drop_arr", kryos_arc_drop_arr),
    ("kryos_arc_drop_arr_str", kryos_arc_drop_arr_str),
    ("kryos_arc_drop_arr_arr", kryos_arc_drop_arr_arr),
    ("kryos_arc_drop_arr_map", kryos_arc_drop_arr_map),
    ("kryos_arc_drop_arr_arc", kryos_arc_drop_arr_arc),
    ("kryos_arc_drop_map_ii", kryos_arc_drop_map_ii),
    ("kryos_arc_drop_map_is", kryos_arc_drop_map_is),
    ("kryos_arc_drop_map_ia", kryos_arc_drop_map_ia),
    ("kryos_arc_drop_map_im", kryos_arc_drop_map_im),
    ("kryos_arc_drop_map_if", kryos_arc_drop_map_if),
    ("kryos_arc_drop_map_si", kryos_arc_drop_map_si),
    ("kryos_arc_drop_map_ss", kryos_arc_drop_map_ss),
    ("kryos_arc_drop_map_sa", kryos_arc_drop_map_sa),
    ("kryos_arc_drop_map_sm", kryos_arc_drop_map_sm),
    ("kryos_arc_drop_map_sf", kryos_arc_drop_map_sf),
];

/// Get the current reference count of an ARC-managed object.
///
/// Primarily useful for debugging and testing.
#[no_mangle]
pub extern "C" fn kryos_arc_ref_count(ptr: *mut u8) -> usize {
    if ptr.is_null() {
        return 0;
    }
    unsafe {
        if !is_arc_ptr(ptr) {
            return 0;
        }
        let header = header_from_ptr(ptr);
        (*header).ref_count.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod try_retain_tests {
    use super::*;

    #[test]
    fn try_retain_takes_a_reference_while_live() {
        let p = kryos_arc_alloc(16, 8);
        assert!(arc_try_retain(p));
        assert_eq!(kryos_arc_ref_count(p), 2);
        kryos_arc_release(p);
        kryos_arc_release(p);
    }

    #[test]
    fn try_retain_refuses_a_block_whose_count_reached_zero() {
        let p = kryos_arc_alloc(16, 8);
        // The window between the last release and the drop: count 0, block not yet freed.
        unsafe { (*header_from_ptr(p)).ref_count.store(0, Ordering::Release) };
        assert!(!arc_try_retain(p));
        assert_eq!(kryos_arc_ref_count(p), 0, "a dying block was revived");
        unsafe { (*header_from_ptr(p)).ref_count.store(1, Ordering::Release) };
        kryos_arc_release(p);
    }

    #[test]
    fn try_retain_refuses_null() {
        assert!(!arc_try_retain(std::ptr::null_mut()));
    }
}
