//! Panic handling for the Kryos runtime.
//!
//! Provides functions for compiled Kryos code to report fatal errors.
//! These functions print a diagnostic to stderr and abort the process.

use std::io::Write;

/// Format a panic message into a String (for testing without aborting).
pub fn format_panic_message(msg: &str) -> String {
    format!("kryos panic: {}", msg)
}

/// Format a panic message with source location (for testing without aborting).
pub fn format_panic_with_location(msg: &str, file: &str, line: u32, col: u32) -> String {
    format!("kryos panic at {}:{}:{}: {}", file, line, col, msg)
}

/// Print an error message to stderr and abort the process.
///
/// Called by compiled Kryos code when an unrecoverable error occurs.
#[no_mangle]
pub extern "C" fn kryos_panic(msg_ptr: *const u8, msg_len: usize) -> ! {
    // Diagnostic text of a program that is already failing: lossy decode is
    // faithful enough here (see `string::utf8_or_panic` for the rule).
    let msg_text = if msg_ptr.is_null() || msg_len == 0 {
        std::borrow::Cow::Borrowed("<no message>")
    } else {
        unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(msg_ptr, msg_len)) }
    };
    let msg: &str = &msg_text;

    let formatted = format_panic_message(msg);
    if crate::is_test_mode() {
        crate::set_test_failure(formatted.clone());
        // In test mode we still abort — panic cannot unwind through JIT
        // frames on Windows. The test runner checks the failure flag for
        // assertion results; kryos_panic is a last-resort path.
    }
    let stack = crate::trace::format_stack_trace();
    // H11 robust diagnostic: persist to file to survive buffer-flush issues.
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true).append(true)
        .open(std::env::temp_dir().join("kryos_diagnostic.log"))
    {
        let _ = writeln!(f, "PANIC pid={} {}{}", std::process::id(), formatted, stack);
    }
    let _ = writeln!(std::io::stderr(), "{}{}", formatted, stack);
    let _ = std::io::stderr().flush();
    crate::allocstats::report();
    std::process::exit(98);
}

/// Print an error message with source location to stderr and abort.
///
/// Provides file, line, and column information for diagnostics.
#[no_mangle]
pub extern "C" fn kryos_panic_with_location(
    msg_ptr: *const u8,
    msg_len: usize,
    file_ptr: *const u8,
    file_len: usize,
    line: u32,
    col: u32,
) -> ! {
    // Diagnostic text of a program that is already failing: lossy decode is
    // faithful enough here (see `string::utf8_or_panic` for the rule).
    let msg_text = if msg_ptr.is_null() || msg_len == 0 {
        std::borrow::Cow::Borrowed("<no message>")
    } else {
        unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(msg_ptr, msg_len)) }
    };
    let msg: &str = &msg_text;

    let file_text = if file_ptr.is_null() || file_len == 0 {
        std::borrow::Cow::Borrowed("<unknown>")
    } else {
        unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(file_ptr, file_len)) }
    };
    let file: &str = &file_text;

    let formatted = format_panic_with_location(msg, file, line, col);
    if crate::is_test_mode() {
        crate::set_test_failure(formatted.clone());
    }
    let stack = crate::trace::format_stack_trace();
    let _ = writeln!(std::io::stderr(), "{}{}", formatted, stack);
    std::process::abort();
}
