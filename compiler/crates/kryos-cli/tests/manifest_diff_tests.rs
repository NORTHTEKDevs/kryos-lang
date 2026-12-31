//! v1.5 P5: `kryos manifest-diff BASE HEAD` - PR-ready semantic diff of two
//! capability manifests. Exit 0: no authority gained; 1: a function widened, a
//! new function with capabilities, or a new sink; 2: bad input.

use std::path::PathBuf;
use std::process::Command;

fn kryos(args: &[&str]) -> (String, String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_kryos")).args(args).output().expect("spawn kryos");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("kryos_mdiff_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
    fn file(&self, name: &str, body: &serde_json::Value) -> String {
        let p = self.0.join(name);
        std::fs::write(&p, serde_json::to_string_pretty(body).unwrap()).unwrap();
        p.to_str().unwrap().to_string()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn single(functions: serde_json::Value, public: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "schema": "kryos-manifest-v1",
        "source": "src/main.kry",
        "functions": functions,
        "unannotated_count": 0,
        "public": public,
    })
}

fn diff(tag: &str, base: serde_json::Value, head: serde_json::Value, extra: &[&str]) -> (String, String, i32) {
    let d = Dir::new(tag);
    let b = d.file("base.json", &base);
    let h = d.file("head.json", &head);
    let mut args = vec!["manifest-diff", b.as_str(), h.as_str()];
    args.extend_from_slice(extra);
    kryos(&args)
}

fn sink(callee: &str, requires: &[&str], arg: Option<&str>, line: u32) -> serde_json::Value {
    let mut s = serde_json::json!({ "callee": callee, "requires": requires, "line": line, "col": 5 });
    if let Some(a) = arg {
        s["arg"] = serde_json::json!(a);
    }
    s
}

#[test]
fn identical_exit_0_no_changes() {
    let m = single(
        serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false,
            "sinks": [sink("env_get", &["process"], Some("HOME"), 3)] } }),
        serde_json::json!({ "title": "pub fn title(s: str) -> str" }),
    );
    let (out, err, code) = diff("same", m.clone(), m, &[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("No capability changes."), "{out}");
    assert!(out.contains("No sink changes."), "{out}");
    assert!(out.contains("No public API changes."), "{out}");
    assert!(!out.contains("FAIL"), "{out}");
}

#[test]
fn widened_function_exits_1() {
    let base = single(serde_json::json!({ "k": { "capabilities": ["fs:read"], "annotated": false } }), serde_json::json!({}));
    let head = single(
        serde_json::json!({ "k": { "capabilities": ["fs:read", "net:http"], "annotated": false } }),
        serde_json::json!({}),
    );
    let (out, err, code) = diff("wide", base, head, &[]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(out.contains("## Capabilities"), "{out}");
    assert!(out.contains("| k | WIDENED | fs:read | fs:read, net:http |"), "{out}");
    assert!(out.trim_end().ends_with("FAIL: authority widened in: k"), "{out}");
}

#[test]
fn narrowing_to_a_covered_sub_capability_is_not_widening() {
    // `fs:write` -> `io`: coarse `io` covers both fs sub-capabilities, so it
    // WIDENS; `io` -> `fs:read` NARROWS.
    let base = single(serde_json::json!({ "k": { "capabilities": ["io"], "annotated": true } }), serde_json::json!({}));
    let head = single(serde_json::json!({ "k": { "capabilities": ["fs:read"], "annotated": true } }), serde_json::json!({}));
    let (out, err, code) = diff("narrow", base, head, &[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("| k | NARROWED | io | fs:read |"), "{out}");
}

#[test]
fn added_fn_with_caps_exits_1() {
    let base = single(serde_json::json!({ "k": { "capabilities": [], "annotated": false } }), serde_json::json!({}));
    let head = single(
        serde_json::json!({
            "k": { "capabilities": [], "annotated": false },
            "leak": { "capabilities": ["net:http"], "annotated": false },
            "pure": { "capabilities": [], "annotated": false },
        }),
        serde_json::json!({}),
    );
    let (out, err, code) = diff("added", base, head, &[]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(out.contains("| leak | ADDED |  | net:http |"), "{out}");
    assert!(out.contains("| pure | ADDED |  |  |"), "an added pure fn is reported: {out}");
    assert!(out.trim_end().ends_with("FAIL: authority widened in: leak"), "{out}");
}

#[test]
fn new_sink_same_caps_exits_1() {
    // Same capability set, but the function now reads a second env var.
    let base = single(
        serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false,
            "sinks": [sink("env_get", &["process"], Some("HOME"), 3)] } }),
        serde_json::json!({}),
    );
    let head = single(
        serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false,
            "sinks": [sink("env_get", &["process"], Some("HOME"), 4),
                      sink("env_get", &["process"], Some("AWS_SECRET_ACCESS_KEY"), 5)] } }),
        serde_json::json!({}),
    );
    let (out, err, code) = diff("sink", base, head, &[]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(out.contains("No capability changes."), "{out}");
    assert!(out.contains("## Sinks"), "{out}");
    assert!(
        out.contains("| NEW | k | `env_get(\"AWS_SECRET_ACCESS_KEY\")` | process | 5 |"),
        "{out}"
    );
    assert!(!out.contains("`env_get(\"HOME\")`"), "a moved sink is not a change: {out}");
    assert!(out.trim_end().ends_with("FAIL: authority widened in: k"), "{out}");
}

#[test]
fn removed_sink_reported_exit_0() {
    let base = single(
        serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false,
            "sinks": [sink("env_get", &["process"], None, 3)] } }),
        serde_json::json!({}),
    );
    let head = single(serde_json::json!({ "k": { "capabilities": [], "annotated": false } }), serde_json::json!({}));
    let (out, err, code) = diff("rmsink", base, head, &[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("| REMOVED | k | `env_get(..)` | process |  |"), "{out}");
}

#[test]
fn signature_change_reported_exit_0() {
    let base = single(serde_json::json!({}), serde_json::json!({
        "title": "pub fn title(s: str) -> str",
        "gone": "pub fn gone()",
    }));
    let head = single(serde_json::json!({}), serde_json::json!({
        "title": "pub fn title(s: str, n: i64) -> str",
        "fresh": "pub struct Fresh { a: i64 }",
    }));
    let (out, err, code) = diff("sig", base, head, &[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("## Public API"), "{out}");
    assert!(
        out.contains("| CHANGED | title | `pub fn title(s: str) -> str` | `pub fn title(s: str, n: i64) -> str` |"),
        "{out}"
    );
    assert!(out.contains("| REMOVED | gone | `pub fn gone()` |  |"), "{out}");
    assert!(out.contains("| ADDED | fresh |  | `pub struct Fresh { a: i64 }` |"), "{out}");
}

#[test]
fn bad_schema_exits_2() {
    let good = single(serde_json::json!({}), serde_json::json!({}));
    let mut bad = good.clone();
    bad["schema"] = serde_json::json!("kryos-manifest-v9");
    let (out, err, code) = diff("schema", good.clone(), bad, &[]);
    assert_eq!(code, 2, "{out}{err}");
    assert!(err.contains("kryos-manifest-v1"), "{err}");
    let d = Dir::new("notjson");
    let g = d.file("good.json", &good);
    let junk = d.0.join("junk.json");
    std::fs::write(&junk, "{ not json").unwrap();
    let (_, err, code) = kryos(&["manifest-diff", g.as_str(), junk.to_str().unwrap()]);
    assert_eq!(code, 2, "{err}");
    let (_, err, code) = kryos(&["manifest-diff", g.as_str(), "no/such/file.json"]);
    assert_eq!(code, 2, "{err}");
    let (_, _, code) = kryos(&["manifest-diff", g.as_str(), g.as_str(), "--format", "xml"]);
    assert_eq!(code, 2);
}

/// v1.6 F3: inferred manifests of different format minor versions (one made
/// before sinks carried `arg_expr`) would show every dynamic sink CHANGED;
/// the diff refuses them and says to regenerate both.
#[test]
fn inferred_manifests_of_different_minor_versions_exit_2() {
    let f = serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false,
        "sinks": [sink("env_get", &["process"], Some("HOME"), 3)] } });
    let mut old = single(f.clone(), serde_json::json!({}));
    old["inferred"] = serde_json::json!(true);
    let mut new = old.clone();
    new["minor"] = serde_json::json!(1);
    let (out, err, code) = diff("minor", old.clone(), new.clone(), &[]);
    assert_eq!(code, 2, "{out}{err}");
    assert!(err.contains("format version") && err.contains("regenerate"), "{err}");
    let (out, err, code) = diff("minor_rev", new.clone(), old, &[]);
    assert_eq!(code, 2, "{out}{err}");
    let (out, err, code) = diff("minor_same", new.clone(), new, &[]);
    assert_eq!(code, 0, "{out}{err}");
}

#[test]
fn unknown_capability_name_exits_2() {
    // An unreadable set must never compare as "covered".
    let base = single(serde_json::json!({ "k": { "capabilities": [], "annotated": false } }), serde_json::json!({}));
    let head = single(serde_json::json!({ "k": { "capabilities": ["telepathy"], "annotated": false } }), serde_json::json!({}));
    let (out, err, code) = diff("unknown", base, head, &[]);
    assert_eq!(code, 2, "{out}{err}");
    assert!(err.contains("unknown capability `telepathy`"), "{err}");
}

#[test]
fn dir_manifest_file_added() {
    let base = serde_json::json!({ "schema": "kryos-manifest-v1", "files": [
        { "source": "src/a.kry", "functions": { "f": { "capabilities": [], "annotated": false } }, "unannotated_count": 1 },
    ]});
    let head = serde_json::json!({ "schema": "kryos-manifest-v1", "files": [
        { "source": "src/a.kry", "functions": { "f": { "capabilities": [], "annotated": false } }, "unannotated_count": 1 },
        { "source": "src/b.kry", "functions": { "g": { "capabilities": ["fs:write"], "annotated": false } }, "unannotated_count": 1 },
    ]});
    let (out, err, code) = diff("dir", base, head, &[]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(out.contains("| src/b.kry::g | ADDED |  | fs:write |"), "{out}");
    assert!(out.trim_end().ends_with("FAIL: authority widened in: src/b.kry::g"), "{out}");
}

#[test]
fn single_manifests_of_differently_named_files_compare() {
    // A PR diff often compares the manifest of an old and a new checkout,
    // whose `source` paths differ; single-file manifests compare as one file.
    let mut base = single(serde_json::json!({ "k": { "capabilities": [], "annotated": false } }), serde_json::json!({}));
    base["source"] = serde_json::json!("/tmp/base/src/main.kry");
    let head = single(serde_json::json!({ "k": { "capabilities": [], "annotated": false } }), serde_json::json!({}));
    let (out, err, code) = diff("rename", base, head, &[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("No capability changes."), "{out}");
}

#[test]
fn pipe_in_arg_escaped() {
    let base = single(serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false } }), serde_json::json!({}));
    let head = single(
        serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false,
            "sinks": [sink("exec", &["process"], Some("ls | sh\nrm -rf /"), 7)] } }),
        serde_json::json!({}),
    );
    let (out, err, code) = diff("pipe", base, head, &[]);
    assert_eq!(code, 1, "{out}{err}");
    let row = out.lines().find(|l| l.contains("exec(")).unwrap_or_else(|| panic!("{out}"));
    assert!(row.contains(r"ls \| sh rm -rf /"), "pipe escaped, newline flattened: {row}");
    assert_eq!(row.matches(" | ").count(), 4, "exactly five cells: {row}");
}

#[test]
fn json_format_shape() {
    let base = single(serde_json::json!({ "k": { "capabilities": [], "annotated": false } }), serde_json::json!({}));
    let head = single(
        serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false,
            "sinks": [sink("env_get", &["process"], Some("T"), 2)] } }),
        serde_json::json!({ "k2": "pub fn k2()" }),
    );
    let (out, err, code) = diff("json", base, head, &["--format", "json"]);
    assert_eq!(code, 1, "{out}{err}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("json output");
    assert_eq!(v["schema"], "kryos-manifest-diff-v1");
    assert_eq!(v["fail"], true);
    assert_eq!(v["widened"], serde_json::json!(["k"]));
    assert_eq!(
        v["capabilities"][0],
        serde_json::json!({ "function": "k", "change": "WIDENED", "base": [], "head": ["process"] })
    );
    assert_eq!(
        v["sinks"][0],
        serde_json::json!({ "change": "NEW", "function": "k", "callee": "env_get", "arg": "T",
            "requires": ["process"], "line": 2 })
    );
    assert_eq!(
        v["public"][0],
        serde_json::json!({ "change": "ADDED", "item": "k2", "base": null, "head": "pub fn k2()" })
    );
}

#[test]
fn inferred_against_non_inferred_exits_2() {
    // A plain manifest lists only annotated functions and no sinks, so diffing
    // it against an inferred one would hide every unannotated widening.
    let f = serde_json::json!({ "k": { "capabilities": [], "annotated": false } });
    let mut base = single(f.clone(), serde_json::json!({}));
    base["inferred"] = serde_json::json!(true);
    let head = single(f, serde_json::json!({}));
    let (out, err, code) = diff("mixed", base, head, &[]);
    assert_eq!(code, 2, "{out}{err}");
    assert!(err.contains("--inferred"), "{err}");
}

#[test]
fn same_call_needing_more_authority_is_widened() {
    let f = |req: &[&str]| {
        serde_json::json!({ "k": { "capabilities": ["net", "process"], "annotated": true,
            "sinks": [sink("helper", req, None, 4)] } })
    };
    let (out, err, code) = diff("req", single(f(&["process"]), serde_json::json!({})), single(f(&["net"]), serde_json::json!({})), &[]);
    assert_eq!(code, 1, "{out}{err}");
    let row = out.lines().find(|l| l.contains("helper(")).unwrap_or_else(|| panic!("{out}"));
    assert!(row.starts_with("| WIDENED |"), "{row}");
    assert!(row.contains("process -> net"), "{row}");
}

#[test]
fn backtick_in_arg_cannot_close_the_code_span() {
    let base = single(serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false } }), serde_json::json!({}));
    let head = single(
        serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false,
            "sinks": [sink("exec", &["process"], Some("a`<b>x</b>``y"), 7)] } }),
        serde_json::json!({}),
    );
    let (out, err, code) = diff("tick", base, head, &[]);
    assert_eq!(code, 1, "{out}{err}");
    let row = out.lines().find(|l| l.contains("exec(")).unwrap_or_else(|| panic!("{out}"));
    assert!(row.contains("``` exec(\"a`<b>x</b>``y\") ```"), "fence longer than any run inside: {row}");
}

#[test]
fn directory_manifests_of_two_checkouts_compare_by_relative_path() {
    // CI manifests the base and head checkouts from different directories;
    // the same tree must diff clean.
    let d = Dir::new("checkouts");
    let src = "fn home() -> str {\n    return env_get(\"HOME\")\n}\n@capabilities(process)\nfn main() {\n    println(home())\n}\n";
    let mut manifests = Vec::new();
    for side in ["base", "head"] {
        let root = d.0.join(side).join("src");
        std::fs::create_dir_all(root.join("util")).unwrap();
        std::fs::write(root.join("main.kry"), src).unwrap();
        std::fs::write(root.join("util").join("h.kry"), src).unwrap();
        let out = d.0.join(format!("{side}.json"));
        let (o, e, c) = kryos(&["manifest", "--caps", "--inferred", "-o", out.to_str().unwrap(), root.to_str().unwrap()]);
        assert_eq!(c, 0, "{o}{e}");
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let sources: Vec<&str> = v["files"].as_array().unwrap().iter().map(|f| f["source"].as_str().unwrap()).collect();
        assert_eq!(sources, vec!["main.kry", "util/h.kry"], "{v}");
        manifests.push(out.to_str().unwrap().to_string());
    }
    let (out, err, code) = kryos(&["manifest-diff", &manifests[0], &manifests[1]]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("No capability changes."), "{out}");
}

fn sink_expr(callee: &str, requires: &[&str], expr: &str, line: u32) -> serde_json::Value {
    let mut s = sink(callee, requires, None, line);
    s["arg_expr"] = serde_json::json!(expr);
    s
}

/// A dynamic sink argument that changes (same callee, same line) is a
/// CHANGED sink and fails the diff: the sink now reaches different data.
#[test]
fn changed_dynamic_sink_argument_exits_1() {
    let mk = |expr: &str| {
        single(
            serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false,
                "sinks": [sink_expr("env_get", &["process"], expr, 3)] } }),
            serde_json::json!({}),
        )
    };
    let (out, err, code) = diff("dynchg", mk("home_key()"), mk("secret_key()"), &[]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(out.contains("CHANGED"), "{out}");
    assert!(out.contains("home_key()") && out.contains("secret_key()"), "{out}");
    assert!(out.contains("FAIL"), "{out}");
}

/// The same dynamic expression on both sides is not a change.
#[test]
fn unchanged_dynamic_sink_argument_is_clean() {
    let m = single(
        serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false,
            "sinks": [sink_expr("env_get", &["process"], "home_key()", 3)] } }),
        serde_json::json!({}),
    );
    let (out, err, code) = diff("dynsame", m.clone(), m, &[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("No sink changes."), "{out}");
}

/// Security review M1: a sink whose literal first argument stays the same
/// but whose later arguments change (`file_write("PATH", ..)`) is CHANGED and
/// fails the diff, not hidden behind the matching literal.
#[test]
fn changed_later_argument_of_a_literal_sink_exits_1() {
    let mk = |expr: &str| {
        let mut s = sink("file_write", &["fs:write"], Some("PATH"), 3);
        s["arg_expr"] = serde_json::json!(expr);
        single(
            serde_json::json!({ "k": { "capabilities": ["fs:write"], "annotated": false, "sinks": [s] } }),
            serde_json::json!({}),
        )
    };
    let (out, err, code) = diff("laterarg", mk("\"PATH\", safe_dir()"), mk("\"PATH\", attacker_dir()"), &[]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(out.contains("CHANGED"), "{out}");
    assert!(out.contains("safe_dir()") && out.contains("attacker_dir()"), "{out}");
}

/// A literal argument that becomes a dynamic one (and the reverse) is one
/// CHANGED row naming both calls, not a NEW row beside a REMOVED one.
#[test]
fn literal_argument_turning_dynamic_is_one_changed_row() {
    let lit = single(
        serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false,
            "sinks": [sink("env_get", &["process"], Some("HOME"), 3)] } }),
        serde_json::json!({}),
    );
    let dyn_ = single(
        serde_json::json!({ "k": { "capabilities": ["process"], "annotated": false,
            "sinks": [sink_expr("env_get", &["process"], "key()", 3)] } }),
        serde_json::json!({}),
    );
    for (tag, base, head, before, after) in [
        ("lit2dyn", lit.clone(), dyn_.clone(), "`env_get(\"HOME\")`", "`env_get(key())`"),
        ("dyn2lit", dyn_, lit, "`env_get(key())`", "`env_get(\"HOME\")`"),
    ] {
        let (out, err, code) = diff(tag, base, head, &[]);
        assert_eq!(code, 1, "{out}{err}");
        assert!(out.contains(&format!("| CHANGED | k | {before} -> {after} |")), "{out}");
        assert!(!out.contains("| NEW |") && !out.contains("| REMOVED |"), "{out}");
    }
}
