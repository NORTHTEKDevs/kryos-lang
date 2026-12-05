//! PostgreSQL client driver for Kryos stdlib.
//!
//! Uses the synchronous `postgres` crate with optional `native-tls` for TLS
//! support (required for cloud-hosted Postgres, e.g. Neon).
//!
//! Connections are stored in a global table keyed by i64 handles.
//!
//! API:
//!   kryos_pg_connect(conn_str_ptr, len) -> i64   -- open connection; returns handle or -1
//!   kryos_pg_exec(handle, sql_ptr, len) -> i64   -- run DDL/DML; returns rows affected or -1
//!   kryos_pg_query(handle, sql_ptr, len)         -- run SELECT; returns JSON string handle
//!   kryos_pg_close(handle) -> i64                -- close connection; returns 0 or -1
//!
//! Plus `_ks` wrappers that accept KryosString handles.

use postgres::types::Type;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

// Counter starts at 7000 to avoid collisions with other handle namespaces.
static PG_COUNTER: AtomicI64 = AtomicI64::new(7000);

fn pg_table() -> &'static Mutex<HashMap<i64, postgres::Client>> {
    static TABLE: OnceLock<Mutex<HashMap<i64, postgres::Client>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

unsafe fn ptr_to_str<'a>(ptr: *const u8, len: usize) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    let bytes = std::slice::from_raw_parts(ptr, len);
    Some(kryos_rt::string::utf8_or_panic(bytes))
}

/// Detect whether the connection string requests no TLS.
fn wants_no_tls(conn_str: &str) -> bool {
    conn_str.contains("sslmode=disable")
}

/// Build a JSON string from a single postgres::Row.
/// All values are converted to strings; NULLs become JSON null.
fn pg_row_to_json(row: &postgres::Row) -> String {
    let cols = row.columns();
    let mut out = String::from("{");
    for (i, col) in cols.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        // Key
        out.push('"');
        json_escape_into(&mut out, col.name());
        out.push_str("\":");

        // Value - try common types in order. Fall back to null.
        let val_str: Option<String> = try_get_as_string(row, i, col.type_());

        match val_str {
            Some(s) => {
                out.push('"');
                json_escape_into(&mut out, &s);
                out.push('"');
            }
            None => {
                out.push_str("null");
            }
        }
    }
    out.push('}');
    out
}

/// True when the driver error carries a `Utf8Error` anywhere in its chain (io::Error payloads included, since
/// `io::Error::source` skips the wrapped error itself).
fn error_is_invalid_utf8(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if err.is::<std::str::Utf8Error>() {
            return true;
        }
        if let Some(inner) = err.downcast_ref::<std::io::Error>().and_then(|io| io.get_ref()) {
            if error_is_invalid_utf8(inner) {
                return true;
            }
        }
        cur = err.source();
    }
    false
}

/// The undecoded bytes of any column (binary result format).
struct AnyRaw(Vec<u8>);

impl<'a> postgres::types::FromSql<'a> for AnyRaw {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(AnyRaw(raw.to_vec()))
    }
    fn accepts(_ty: &Type) -> bool {
        true
    }
}

fn pg_panic(msg: String) -> ! {
    kryos_rt::panic::kryos_panic(msg.as_ptr(), msg.len())
}

fn be_array<const N: usize>(raw: &[u8]) -> Option<[u8; N]> {
    raw.try_into().ok()
}

/// Read column `i` as its PostgreSQL text form; `None` is SQL NULL.
///
/// Ledger G5 Z08: a column type this decoder did not know, or a value that
/// failed to decode, read as JSON null, indistinguishable from SQL NULL. Every
/// supported type is decoded from its binary encoding here, and anything else
/// panics naming the column and its type.
fn try_get_as_string(row: &postgres::Row, i: usize, ty: &Type) -> Option<String> {
    let name = row.columns()[i].name().to_string();
    let raw = match row.try_get::<_, Option<AnyRaw>>(i) {
        Ok(Some(r)) => r.0,
        Ok(None) => return None,
        Err(e) => pg_panic(format!("postgres: column `{name}` could not be read: {e}")),
    };
    let unreadable = || -> ! {
        pg_panic(format!(
            "postgres: column `{name}` could not be read: malformed {} value ({} bytes)",
            ty.name(),
            raw.len()
        ))
    };
    // TEXT / VARCHAR / BPCHAR / NAME (every type `String` accepts), JSON and XML
    // are text on the wire; invalid UTF-8 panics through the one decoder.
    if <String as postgres::types::FromSql>::accepts(ty) || *ty == Type::JSON || *ty == Type::XML {
        return Some(kryos_rt::string::utf8_or_panic(&raw).to_string());
    }
    let s = match *ty {
        Type::BOOL => match raw.as_slice() {
            [0] => "false".to_string(),
            [1] => "true".to_string(),
            _ => unreadable(),
        },
        Type::INT2 => i16::from_be_bytes(be_array(&raw).unwrap_or_else(|| unreadable())).to_string(),
        Type::INT4 => i32::from_be_bytes(be_array(&raw).unwrap_or_else(|| unreadable())).to_string(),
        Type::INT8 => i64::from_be_bytes(be_array(&raw).unwrap_or_else(|| unreadable())).to_string(),
        Type::OID => u32::from_be_bytes(be_array(&raw).unwrap_or_else(|| unreadable())).to_string(),
        Type::FLOAT4 => {
            let v = f32::from_be_bytes(be_array(&raw).unwrap_or_else(|| unreadable()));
            pg_float_text(v.is_nan(), v.is_infinite(), v.is_sign_negative(), &format!("{v:e}"), &v.to_string(), 6)
        }
        Type::FLOAT8 => {
            let v = f64::from_be_bytes(be_array(&raw).unwrap_or_else(|| unreadable()));
            pg_float_text(v.is_nan(), v.is_infinite(), v.is_sign_negative(), &format!("{v:e}"), &v.to_string(), 15)
        }
        Type::JSONB => match raw.split_first() {
            Some((1, rest)) => kryos_rt::string::utf8_or_panic(rest).to_string(),
            _ => unreadable(),
        },
        Type::NUMERIC => decode_numeric(&raw).unwrap_or_else(|| unreadable()),
        Type::DATE => match i32::from_be_bytes(be_array(&raw).unwrap_or_else(|| unreadable())) {
            i32::MAX => "infinity".to_string(),
            i32::MIN => "-infinity".to_string(),
            d => format_date(d as i64),
        },
        Type::TIME => {
            let us = i64::from_be_bytes(be_array(&raw).unwrap_or_else(|| unreadable()));
            if !(0..=86_400_000_000).contains(&us) {
                unreadable();
            }
            format_time_of_day(us)
        }
        Type::TIMESTAMP | Type::TIMESTAMPTZ => {
            let tz = if *ty == Type::TIMESTAMPTZ { "+00" } else { "" };
            match i64::from_be_bytes(be_array(&raw).unwrap_or_else(|| unreadable())) {
                i64::MAX => "infinity".to_string(),
                i64::MIN => "-infinity".to_string(),
                us => {
                    let days = us.div_euclid(86_400_000_000);
                    let rem = us.rem_euclid(86_400_000_000);
                    // PostgreSQL puts the era marker after the time and zone.
                    let date = format_date(days);
                    match date.strip_suffix(" BC") {
                        Some(d) => format!("{d} {}{tz} BC", format_time_of_day(rem)),
                        None => format!("{date} {}{tz}", format_time_of_day(rem)),
                    }
                }
            }
        }
        Type::UUID => {
            if raw.len() != 16 {
                unreadable();
            }
            let h: String = raw.iter().map(|b| format!("{b:02x}")).collect();
            format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
        }
        Type::BYTEA => {
            let h: String = raw.iter().map(|b| format!("{b:02x}")).collect();
            format!("\\x{h}")
        }
        _ => pg_panic(format!(
            "postgres: column `{name}` has type {} (oid {}), which pg_query cannot decode; cast it in the query (`{name}::text`)",
            ty.name(),
            ty.oid()
        )),
    };
    Some(s)
}

/// A float in PostgreSQL's text form: shortest round-trip digits, `Infinity` /
/// `-Infinity` / `NaN`, and `%g`-style exponent notation (`1e+300`, `1e-09`)
/// when the decimal exponent is below -4 or at least `dig` (15 for float8, 6
/// for float4). `sci` is the value's `{:e}` and `plain` its `Display` text.
fn pg_float_text(nan: bool, inf: bool, neg: bool, sci: &str, plain: &str, dig: i64) -> String {
    if nan {
        return "NaN".to_string();
    }
    if inf {
        return if neg { "-Infinity" } else { "Infinity" }.to_string();
    }
    let (mantissa, exp) = sci.split_once('e').unwrap_or((sci, "0"));
    let exp: i64 = exp.parse().unwrap_or(0);
    if (-4..dig).contains(&exp) {
        return plain.to_string();
    }
    let sign = if exp < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exp.abs())
}

/// `YYYY-MM-DD` for a day count since 2000-01-01 (proleptic Gregorian, `BC`
/// suffix before year 1, as PostgreSQL prints).
fn format_date(days_since_2000: i64) -> String {
    // Days since 0000-03-01, then Howard Hinnant's civil_from_days.
    let z = days_since_2000 + 10_957 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    if y >= 1 {
        format!("{y:04}-{m:02}-{d:02}")
    } else {
        format!("{:04}-{m:02}-{d:02} BC", 1 - y)
    }
}

/// `HH:MM:SS[.ffffff]` (trailing zeros of the fraction trimmed, as PostgreSQL prints).
fn format_time_of_day(us: i64) -> String {
    let secs = us / 1_000_000;
    let frac = us % 1_000_000;
    let base = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    if frac == 0 {
        base
    } else {
        let f = format!("{frac:06}");
        format!("{base}.{}", f.trim_end_matches('0'))
    }
}

/// NUMERIC binary form: ndigits, weight, sign, dscale (16 bits each), then
/// `ndigits` base-10000 digits; printed with exactly `dscale` fraction digits.
fn decode_numeric(raw: &[u8]) -> Option<String> {
    let word = |k: usize| -> Option<i16> { Some(i16::from_be_bytes(be_array(raw.get(2 * k..2 * k + 2)?)?)) };
    let ndigits = usize::try_from(word(0)?).ok()?;
    let weight = word(1)? as i64;
    let sign = word(2)? as u16;
    let dscale = usize::try_from(word(3)?).ok()?;
    if raw.len() != 8 + 2 * ndigits {
        return None;
    }
    match sign {
        0xC000 => return Some("NaN".to_string()),
        0xD000 => return Some("Infinity".to_string()),
        0xF000 => return Some("-Infinity".to_string()),
        0x0000 | 0x4000 => {}
        _ => return None,
    }
    let mut digits = Vec::with_capacity(ndigits);
    for k in 0..ndigits {
        let d = word(4 + k)?;
        if !(0..10_000).contains(&d) {
            return None;
        }
        digits.push(d as i64);
    }
    // The base-10000 digit at position p (10000^p) is digits[weight - p].
    let digit_at = |p: i64| -> i64 {
        let k = weight - p;
        if k >= 0 && (k as usize) < digits.len() {
            digits[k as usize]
        } else {
            0
        }
    };
    let mut int_part = String::new();
    for p in (0..=weight.max(-1)).rev() {
        if int_part.is_empty() {
            let d = digit_at(p);
            if d != 0 {
                int_part = d.to_string();
            }
        } else {
            int_part.push_str(&format!("{:04}", digit_at(p)));
        }
    }
    if int_part.is_empty() {
        int_part.push('0');
    }
    let mut frac = String::new();
    let mut p = -1i64;
    while frac.len() < dscale {
        frac.push_str(&format!("{:04}", digit_at(p)));
        p -= 1;
    }
    frac.truncate(dscale);
    let mut out = String::new();
    if sign == 0x4000 {
        out.push('-');
    }
    out.push_str(&int_part);
    if dscale > 0 {
        out.push('.');
        out.push_str(&frac);
    }
    Some(out)
}

/// Append `s` to `out` with JSON string escaping.
fn json_escape_into(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                // Control character - encode as \uXXXX
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
}

// ---------------------------------------------------------------------------
// Low-level FFI (ptr/len interface)
// ---------------------------------------------------------------------------

/// Open a PostgreSQL connection.
/// `conn_str` is a standard libpq connection string, e.g.:
///   `postgresql://user:pass@host:port/db?sslmode=require`
///
/// When `sslmode=disable` is present, NoTls is used; otherwise native-tls is
/// used (so Neon and other cloud providers work out of the box).
///
/// Returns a positive handle on success, -1 on error.
#[no_mangle]
pub unsafe extern "C" fn kryos_pg_connect(conn_str_ptr: *const u8, conn_str_len: usize) -> i64 {
    let conn_str = match ptr_to_str(conn_str_ptr, conn_str_len) {
        Some(s) => s,
        None => return -1,
    };

    let client: Result<postgres::Client, _> = if wants_no_tls(conn_str) {
        postgres::Client::connect(conn_str, postgres::NoTls)
    } else {
        let tls_builder = match native_tls::TlsConnector::builder()
            .danger_accept_invalid_certs(false)
            .build()
        {
            Ok(b) => b,
            Err(_) => return -1,
        };
        let tls = postgres_native_tls::MakeTlsConnector::new(tls_builder);
        postgres::Client::connect(conn_str, tls)
    };

    match client {
        Ok(c) => {
            let id = PG_COUNTER.fetch_add(1, Ordering::Relaxed);
            pg_table().lock().unwrap().insert(id, c);
            id
        }
        Err(_) => -1,
    }
}

/// Execute a statement that returns no rows (DDL, DML).
/// Returns rows-affected count on success, -1 on error.
#[no_mangle]
pub unsafe extern "C" fn kryos_pg_exec(handle: i64, sql_ptr: *const u8, sql_len: usize) -> i64 {
    let sql = match ptr_to_str(sql_ptr, sql_len) {
        Some(s) => s,
        None => return -1,
    };
    let mut guard = pg_table().lock().unwrap();
    let client = match guard.get_mut(&handle) {
        Some(c) => c,
        None => return -1,
    };
    match client.execute(sql, &[]) {
        Ok(n) => n as i64,
        Err(_) => -1,
    }
}

/// Execute a query and return all rows as a JSON string
/// (pointer to a heap-allocated NUL-terminated C string).
///
/// Format: `[{"col1":"val1","col2":"val2"}, ...]`
/// Returns NULL pointer on error.
#[no_mangle]
pub unsafe extern "C" fn kryos_pg_query(
    handle: i64,
    sql_ptr: *const u8,
    sql_len: usize,
) -> *mut u8 {
    let sql = match ptr_to_str(sql_ptr, sql_len) {
        Some(s) => s,
        None => return std::ptr::null_mut(),
    };
    let mut guard = pg_table().lock().unwrap();
    let client = match guard.get_mut(&handle) {
        Some(c) => c,
        None => return std::ptr::null_mut(),
    };

    let rows = match client.query(sql, &[]) {
        Ok(r) => r,
        Err(e) => {
            // A column NAME that is not valid UTF-8 fails the driver's RowDescription decode. That is the
            // runtime's invalid-UTF-8 failure, not a query error: it panics through the one decoder.
            if error_is_invalid_utf8(&e) {
                kryos_rt::string::utf8_or_panic(&[0xff]);
            }
            // Ledger G5 Z10: a failed query used to read as `[]`, the same as a
            // query with no rows. It is loud now (owner decision, API change).
            let detail = match e.as_db_error() {
                Some(db) => format!("{} ({})", db.message(), db.code().code()),
                None => e.to_string(),
            };
            pg_panic(format!("postgres: query failed: {detail}"));
        }
    };

    let mut json = String::from("[");
    for (idx, row) in rows.iter().enumerate() {
        if idx > 0 {
            json.push(',');
        }
        json.push_str(&pg_row_to_json(row));
    }
    json.push(']');

    // Leak the string as a C string (caller must free - but in Kryos it's
    // captured by the _ks wrapper which copies it into a KryosString).
    let mut bytes = json.into_bytes();
    bytes.push(0); // NUL terminate
    let ptr = bytes.as_mut_ptr();
    std::mem::forget(bytes);
    ptr
}

/// Close a PostgreSQL connection.
/// Returns 0 on success, -1 if handle is unknown.
#[no_mangle]
pub unsafe extern "C" fn kryos_pg_close(handle: i64) -> i64 {
    if pg_table().lock().unwrap().remove(&handle).is_some() {
        0
    } else {
        -1
    }
}

// ---------------------------------------------------------------------------
// KryosString-handle wrappers (_ks) used by the JIT / AOT compiler
// ---------------------------------------------------------------------------

// Layout MUST match kryos_rt::string::KryosString (32 bytes; ref_count
// added step 37). Local duplicate; consider unifying via shared crate.
#[repr(C)]
struct KryosString {
    len: i64,
    cap: i64,
    data: *mut u8,
    ref_count: i64,
}

unsafe fn handle_to_bytes(handle: i64) -> (*const u8, usize) {
    if handle == 0 {
        return (std::ptr::null(), 0);
    }
    let s = handle as *const KryosString;
    ((*s).data as *const u8, (*s).len as usize)
}

fn str_to_handle(s: &str) -> i64 {
    let bytes = s.as_bytes();
    unsafe {
        let p = kryos_rt::string::kryos_string_new(bytes.as_ptr(), bytes.len() as i64);
        if p.is_null() {
            0
        } else {
            p as i64
        }
    }
}

/// `pg_connect(conn_str: str) -> i64`
#[no_mangle]
pub unsafe extern "C" fn kryos_pg_connect_ks(conn_str_handle: i64) -> i64 {
    let (ptr, len) = handle_to_bytes(conn_str_handle);
    kryos_pg_connect(ptr, len)
}

/// `pg_exec(handle: i64, sql: str) -> i64`
#[no_mangle]
pub unsafe extern "C" fn kryos_pg_exec_ks(handle: i64, sql_handle: i64) -> i64 {
    let (ptr, len) = handle_to_bytes(sql_handle);
    kryos_pg_exec(handle, ptr, len)
}

/// `pg_query(handle: i64, sql: str) -> str`
#[no_mangle]
pub unsafe extern "C" fn kryos_pg_query_ks(handle: i64, sql_handle: i64) -> i64 {
    let (ptr, len) = handle_to_bytes(sql_handle);
    let raw = kryos_pg_query(handle, ptr, len);
    if raw.is_null() {
        return str_to_handle("[]");
    }
    pg_result_to_handle(raw)
}

/// Turn the NUL-terminated result string `kryos_pg_query` allocated into a Kryos string and free it. A result
/// that is not valid UTF-8 panics through the one runtime decoder; it is never replaced with "[]".
unsafe fn pg_result_to_handle(raw: *mut u8) -> i64 {
    let c_str = std::ffi::CStr::from_ptr(raw as *const i8);
    let s = kryos_rt::string::utf8_or_panic(c_str.to_bytes());
    let handle = str_to_handle(s);
    // Free the raw allocation
    let len = s.len() + 1;
    let _ = Vec::from_raw_parts(raw, len, len);
    handle
}

/// `pg_close(handle: i64) -> i64`
#[no_mangle]
pub unsafe extern "C" fn kryos_pg_close_ks(handle: i64) -> i64 {
    kryos_pg_close(handle)
}

#[cfg(test)]
mod utf8_tests {
    use super::*;

    fn text_of(h: i64) -> String {
        let (p, n) = unsafe { handle_to_bytes(h) };
        std::str::from_utf8(unsafe { std::slice::from_raw_parts(p, n) }).unwrap().to_owned()
    }

    fn heap_result(bytes: &[u8]) -> *mut u8 {
        let mut v = bytes.to_vec();
        v.push(0);
        v.shrink_to_fit();
        let p = v.as_mut_ptr();
        std::mem::forget(v);
        p
    }

    #[test]
    fn valid_result_is_kept_exactly() {
        let h = unsafe { pg_result_to_handle(heap_result("[{\"a\":\"caf\u{e9}\"}]".as_bytes())) };
        assert_eq!(text_of(h), "[{\"a\":\"caf\u{e9}\"}]");
    }

    // The loud failure aborts the process (panic cannot unwind), so it is observed in a child run of this
    // very test binary: nonzero exit, UTF-8 message, and no "[]" answer.
    #[test]
    fn invalid_result_is_loud_not_empty_array() {
        if std::env::var("KRY_PG_BAD_CHILD").is_ok() {
            let h = unsafe { pg_result_to_handle(heap_result(b"[caf\xC3]")) };
            println!("ANSWERED {}", text_of(h));
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "postgres::utf8_tests::invalid_result_is_loud_not_empty_array", "--nocapture", "--test-threads=1"])
            .env("KRY_PG_BAD_CHILD", "1")
            .output()
            .unwrap();
        let text = format!("{}{}", std::str::from_utf8(&out.stdout).unwrap(), std::str::from_utf8(&out.stderr).unwrap());
        assert!(!out.status.success(), "child must fail loudly: {text}");
        assert!(text.contains("requires valid UTF-8"), "want a UTF-8 error: {text}");
        assert!(!text.contains("ANSWERED"), "must not answer: {text}");
    }
}
