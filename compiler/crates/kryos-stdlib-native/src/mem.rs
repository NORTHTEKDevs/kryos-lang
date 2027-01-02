// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Northtek
//! Raw memory copy (capability `ffi`: both arguments are raw addresses).

/// Copy `n` bytes from `from` to `to`; the blocks may overlap. Returns `n`,
/// or 0 without touching memory when an address is 0 or `n` is not positive.
///
/// # Safety
/// `from` must be readable and `to` writable for `n` bytes.
#[no_mangle]
pub unsafe extern "C" fn kryos_mem_copy(to: i64, from: i64, n: i64) -> i64 {
    if to == 0 || from == 0 || n <= 0 {
        return 0;
    }
    std::ptr::copy(from as *const u8, to as *mut u8, n as usize);
    n
}
