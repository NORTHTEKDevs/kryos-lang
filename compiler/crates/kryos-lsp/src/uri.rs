//! `file:` URI <-> filesystem path, one implementation for every LSP feature.

use std::path::{Path, PathBuf};

/// Convert a `file:` URI to a filesystem path. `file:///C:/x` and
/// `file:///home/x` are local paths; `file://server/share/x` is the UNC path
/// `\\server\share\x` on Windows (no local path elsewhere); `localhost` is
/// the local host. Percent escapes are decoded.
pub(crate) fn parse_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let path = percent_decode(path);
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        return Some(local_path(&path));
    }
    unc_path(&percent_decode(host), &path)
}

/// `/C:/x` is `C:/x` on Windows; `/home/x` stays as it is elsewhere.
fn local_path(path: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.strip_prefix('/').unwrap_or(path))
    } else {
        PathBuf::from(path)
    }
}

fn unc_path(host: &str, path: &str) -> Option<PathBuf> {
    if !cfg!(windows) || path.trim_matches('/').is_empty() {
        return None;
    }
    Some(PathBuf::from(format!(r"\\{host}{}", path.replace('/', r"\"))))
}

/// Convert a filesystem path to a `file:` URI: `file:///C:/x`,
/// `file:///home/x`, or `file://server/share/x` for a UNC path. A Windows
/// verbatim prefix (`\\?\`, from `canonicalize`) is dropped.
pub(crate) fn path_to_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let raw = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
    };
    let p = raw.replace('\\', "/");
    if let Some(unc) = p.strip_prefix("//") {
        format!("file://{}", percent_encode(unc))
    } else if p.starts_with('/') {
        format!("file://{}", percent_encode(&p))
    } else {
        format!("file:///{}", percent_encode(&p))
    }
}

/// Escape what a URI path cannot carry raw (`/` and `:` are kept).
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"/:-._~!$&'()*+,;=@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Decode `%XX` escapes as UTF-8 bytes; a malformed escape is kept as-is.
pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (bytes[i], bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_uris_round_trip() {
        if cfg!(windows) {
            let p = parse_uri_to_path("file:///c%3A/My%20Dir/a.kry").unwrap();
            assert_eq!(p, PathBuf::from("c:/My Dir/a.kry"));
            assert_eq!(path_to_uri(Path::new(r"C:\My Dir\a.kry")), "file:///C:/My%20Dir/a.kry");
            assert_eq!(path_to_uri(Path::new(r"\\?\C:\x\a.kry")), "file:///C:/x/a.kry");
        } else {
            assert_eq!(parse_uri_to_path("file:///home/u/My%20Dir/a.kry").unwrap(), PathBuf::from("/home/u/My Dir/a.kry"));
            assert_eq!(path_to_uri(Path::new("/home/u/My Dir/a.kry")), "file:///home/u/My%20Dir/a.kry");
        }
        assert_eq!(parse_uri_to_path("file://localhost/x/a.kry"), parse_uri_to_path("file:///x/a.kry"));
    }

    #[test]
    fn unc_uris_name_the_share() {
        let p = parse_uri_to_path("file://server/share/dir/a.kry");
        if cfg!(windows) {
            assert_eq!(p, Some(PathBuf::from(r"\\server\share\dir\a.kry")));
            assert_eq!(path_to_uri(Path::new(r"\\server\share\dir\a.kry")), "file://server/share/dir/a.kry");
            assert_eq!(path_to_uri(Path::new(r"\\?\UNC\server\share\a.kry")), "file://server/share/a.kry");
        } else {
            assert_eq!(p, None, "a remote host is not a local path");
        }
        assert_eq!(parse_uri_to_path("file://server"), None);
        assert_eq!(parse_uri_to_path("http://server/a.kry"), None);
    }

    #[test]
    fn round_trip_through_both_directions() {
        for uri in ["file:///C:/a%20b/%23c.kry", "file://server/share/a%20b.kry"] {
            if let Some(p) = parse_uri_to_path(uri) {
                assert_eq!(path_to_uri(&p), uri);
            }
        }
    }
}
