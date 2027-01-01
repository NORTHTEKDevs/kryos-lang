//! `kryos fmt` prints contracts back as written and never prints the ghost
//! functions the parser derives from them (v1.6 P2).

use kryos_fmt::format_source;

#[test]
fn formats_contracts_round_trip() {
    let src = "@requires(a > 0)\n@ensures(result >= a)\nfn f(a: i64) -> i64 {\n    let mut i = 0\n    @invariant(i >= 0)\n    @invariant(i <= a)\n    while i < a {\n        i = i + 1\n    }\n    return a\n}\n";
    let out = format_source(src).expect("format");
    assert_eq!(out, src);
    assert!(!out.contains("__kryos_"));
}
