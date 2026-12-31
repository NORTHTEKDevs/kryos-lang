use std::process::Command;

fn run(args: &[&str]) -> (String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_kryos"))
        .args(args)
        .output()
        .expect("spawn kryos");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    (stdout, out.status.code().unwrap_or(-1))
}

/// Like `run`, but also returns stderr (for warning-emission tests).
fn run_full(args: &[&str]) -> (String, String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_kryos"))
        .args(args)
        .output()
        .expect("spawn kryos");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    (stdout, stderr, out.status.code().unwrap_or(-1))
}

/// Normalize line endings before comparing: Windows `autocrlf` can check out the
/// golden `.json` files as CRLF while the binary always emits LF.
fn norm(s: &str) -> String {
    s.replace("\r\n", "\n").trim_end().to_string()
}

fn assert_golden(fixture: &str, golden: &str) {
    let (stdout, code) = run(&["manifest", "--caps", fixture]);
    assert_eq!(code, 0, "exit code for {fixture}");
    assert_eq!(norm(&stdout), norm(golden), "golden mismatch for {fixture}");
}

#[test]
fn manifest_golden_net_only() {
    assert_golden(
        "tests/manifest/net_only.kry",
        include_str!("manifest/expected/net_only.json"),
    );
}

#[test]
fn manifest_golden_multi_cap() {
    assert_golden(
        "tests/manifest/multi_cap.kry",
        include_str!("manifest/expected/multi_cap.json"),
    );
}

#[test]
fn manifest_golden_all_cap() {
    assert_golden(
        "tests/manifest/all_cap.kry",
        include_str!("manifest/expected/all_cap.json"),
    );
}

#[test]
fn manifest_golden_no_caps() {
    assert_golden(
        "tests/manifest/no_caps.kry",
        include_str!("manifest/expected/no_caps.json"),
    );
}

#[test]
fn manifest_golden_extern_block() {
    assert_golden(
        "tests/manifest/extern_block.kry",
        include_str!("manifest/expected/extern_block.json"),
    );
}

#[test]
fn manifest_golden_impl_methods() {
    assert_golden(
        "tests/manifest/impl_methods.kry",
        include_str!("manifest/expected/impl_methods.json"),
    );
}

#[test]
fn manifest_golden_subcap() {
    // Sub-capabilities surface precisely in the manifest: net:http and fs:read.
    assert_golden(
        "tests/manifest/subcap.kry",
        include_str!("manifest/expected/subcap.json"),
    );
}

#[test]
fn manifest_deny_net_trips_subcap_http() {
    // `--deny net` must trip a function declaring only `net:http`.
    let (_, code) = run(&[
        "manifest",
        "--caps",
        "tests/manifest/subcap.kry",
        "--deny",
        "net",
    ]);
    assert_eq!(code, 1, "deny net must catch net:http");
}

#[test]
fn manifest_deny_net_trips() {
    let (_, code) = run(&[
        "manifest",
        "--caps",
        "tests/manifest/net_only.kry",
        "--deny",
        "net",
    ]);
    assert_eq!(code, 1);
}

#[test]
fn manifest_deny_io_passes() {
    let (_, code) = run(&[
        "manifest",
        "--caps",
        "tests/manifest/net_only.kry",
        "--deny",
        "io",
    ]);
    assert_eq!(code, 0);
}

#[test]
fn manifest_deny_ffi_extern_trips() {
    let (_, code) = run(&[
        "manifest",
        "--caps",
        "tests/manifest/extern_block.kry",
        "--deny",
        "ffi",
    ]);
    assert_eq!(code, 1);
}

#[test]
fn manifest_deny_all_trips_any() {
    let (_, code) = run(&[
        "manifest",
        "--caps",
        "tests/manifest/all_cap.kry",
        "--deny",
        "net",
    ]);
    assert_eq!(code, 1);
}

#[test]
fn manifest_strict_includes_unannotated() {
    let (stdout, _) = run(&[
        "manifest",
        "--caps",
        "tests/manifest/no_caps.kry",
        "--strict",
    ]);
    assert!(stdout.contains("\"add\""), "stdout should contain add: {stdout}");
    assert!(stdout.contains("\"annotated\": false"), "stdout should contain annotated: false: {stdout}");
    assert!(stdout.contains("\"unannotated_count\": 2"), "stdout should contain unannotated_count: 2: {stdout}");
}

#[test]
fn manifest_output_flag_writes_file() {
    let out_path = std::env::temp_dir().join("kryos_manifest_test_out.json");
    let out_str = out_path.to_str().unwrap();
    let (stdout, _code) = run(&[
        "manifest",
        "--caps",
        "tests/manifest/net_only.kry",
        "--output",
        out_str,
    ]);
    assert!(stdout.trim().is_empty(), "stdout should be empty when --output is set");
    let content = std::fs::read_to_string(&out_path).expect("output file should exist");
    let golden = include_str!("manifest/expected/net_only.json");
    assert_eq!(norm(&content), norm(golden));
}

#[test]
fn manifest_missing_path_errors() {
    let (_, code) = run(&[
        "manifest",
        "--caps",
        "tests/manifest/__nope__.kry",
    ]);
    assert_eq!(code, 1);
}

#[test]
fn manifest_format_pretty() {
    let (stdout, code) = run(&[
        "manifest",
        "--caps",
        "tests/manifest/net_only.kry",
        "--format",
        "pretty",
    ]);
    assert_eq!(code, 0, "exit code: {stdout}");
    assert!(
        !stdout.trim_start().starts_with('{'),
        "pretty output must not start with '{{': {stdout}"
    );
    assert!(
        stdout.contains("fetch"),
        "pretty output must contain function name 'fetch': {stdout}"
    );
}

#[test]
fn manifest_format_unknown_errors() {
    let (_, code) = run(&[
        "manifest",
        "--caps",
        "tests/manifest/net_only.kry",
        "--format",
        "xml",
    ]);
    assert_eq!(code, 1, "unknown --format should exit 1");
}

#[test]
fn manifest_parse_fail_warns() {
    // A file that fails to parse must be skipped AND surface a stderr warning,
    // so silent data loss is visible. Use a temp file to keep the fixture dir clean.
    let bad_path = std::env::temp_dir().join("kryos_manifest_test_bad_syntax.kry");
    std::fs::write(&bad_path, "fn {{{ ))) not valid kryos @@@\n").expect("write temp bad file");
    let bad_str = bad_path.to_str().unwrap();
    let (stdout, stderr, code) = run_full(&["manifest", "--caps", bad_str]);
    assert_eq!(code, 0, "parse-skip is non-fatal (exit 0): {stderr}");
    assert!(
        stdout.contains("\"functions\": {}"),
        "skipped file yields empty functions: {stdout}"
    );
    assert!(
        stderr.contains("warning") && stderr.contains("skipped"),
        "parse failure must emit a stderr warning: {stderr}"
    );
    let _ = std::fs::remove_file(&bad_path);
}

#[test]
fn manifest_dir_scan_shape() {
    // Directory input uses the DirManifest shape (schema + files[]) - a distinct
    // code path from single-file. expected/ holds only .json so it is skipped.
    let (stdout, code) = run(&["manifest", "--caps", "tests/manifest"]);
    assert_eq!(code, 0, "dir scan exit code: {stdout}");
    assert!(stdout.contains("\"kryos-manifest-v1\""), "dir output has schema: {stdout}");
    assert!(stdout.contains("\"files\""), "dir output has files array: {stdout}");
    // collect_kry sorts; all_cap.kry sorts first lexicographically.
    assert!(
        stdout.contains("net_only.kry") && stdout.contains("all_cap.kry"),
        "dir output lists fixture sources: {stdout}"
    );
}

#[test]
fn manifest_deny_unknown_cap_warns_and_passes() {
    // An unrecognized --deny capability is warned about and skipped, not fatal.
    let (_stdout, stderr, code) = run_full(&[
        "manifest",
        "--caps",
        "tests/manifest/net_only.kry",
        "--deny",
        "bogus",
    ]);
    assert_eq!(code, 0, "unknown deny cap must not trip the gate: {stderr}");
    assert!(stderr.contains("warning"), "unknown deny cap must warn: {stderr}");
}

fn inferred_entry(json: &serde_json::Value, name: &str) -> (bool, Vec<String>) {
    let f = &json["functions"][name];
    let caps = f["capabilities"]
        .as_array()
        .unwrap_or_else(|| panic!("no entry for {name} in {json}"))
        .iter()
        .map(|c| c.as_str().unwrap().to_string())
        .collect();
    (f["annotated"].as_bool().unwrap(), caps)
}

#[test]
fn manifest_inferred_lists_unannotated_functions_with_their_inferred_caps() {
    let (stdout, stderr, code) =
        run_full(&["manifest", "--caps", "--inferred", "tests/manifest/inferred.kry"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(json["schema"], "kryos-manifest-v1");
    // v1.6 F3: the format's minor version (1: sinks carry `arg_expr`).
    assert_eq!(json["minor"], 1);
    assert_eq!(inferred_entry(&json, "main"), (true, vec!["process".to_string()]));
    assert_eq!(inferred_entry(&json, "home"), (false, vec!["process".to_string()]));
    assert_eq!(inferred_entry(&json, "twice"), (false, vec![]));
    assert_eq!(inferred_entry(&json, "Probe::read"), (false, vec!["process".to_string()]));
    assert_eq!(inferred_entry(&json, "Probe::label"), (false, vec![]));
    assert_eq!(json["unannotated_count"], 4);
}

#[test]
fn manifest_inferred_fails_on_a_file_that_does_not_check() {
    let (stdout, stderr, code) =
        run_full(&["manifest", "--caps", "--inferred", "tests/manifest/inferred_bad.kry"]);
    assert_ne!(code, 0, "stdout: {stdout}");
    assert!(stderr.contains("does not check"), "stderr: {stderr}");
    assert!(stdout.trim().is_empty(), "no manifest on failure: {stdout}");
}

#[test]
fn manifest_inferred_covers_trait_defaults_actor_handlers_and_initializers() {
    let (stdout, stderr, code) =
        run_full(&["manifest", "--caps", "--inferred", "tests/manifest/inferred_more.kry"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(inferred_entry(&json, "Peek::peek"), (false, vec!["process".to_string()]));
    assert_eq!(inferred_entry(&json, "Spy::look"), (true, vec!["process".to_string()]));
    assert_eq!(inferred_entry(&json, "<init>"), (false, vec!["process".to_string()]));
    assert_eq!(inferred_entry(&json, "token"), (false, vec!["process".to_string()]));
}

#[test]
fn manifest_inferred_lists_sinks_and_public_signatures() {
    let (stdout, stderr, code) =
        run_full(&["manifest", "--caps", "--inferred", "tests/manifest/sinks.kry"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(json["schema"], "kryos-manifest-v1");
    assert_eq!(
        json["functions"]["report"]["sinks"],
        serde_json::json!([{
            "callee": "env_get",
            "requires": ["process"],
            "arg": "AWS_SECRET_ACCESS_KEY",
            "line": 8,
            "col": 12
        }])
    );
    // No sinks: the field is left out, so a plain entry keeps its v1 shape.
    assert!(json["functions"]["title"].get("sinks").is_none(), "{json}");
    assert_eq!(json["public"]["title"], "pub fn title(s: str) -> str");
    assert!(json["public"].get("report").is_none(), "private fns are not public API: {json}");
}

#[test]
fn manifest_without_inferred_has_no_sinks_or_public() {
    let (stdout, _, code) = run_full(&["manifest", "--caps", "tests/manifest/sinks.kry"]);
    assert_eq!(code, 0);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert!(json.get("public").is_none(), "{json}");
    assert!(json.get("inferred").is_none(), "{json}");
}

#[test]
fn manifest_inferred_is_marked_so_diff_can_refuse_mixed_modes() {
    let (stdout, stderr, code) = run_full(&["manifest", "--caps", "--inferred", "tests/manifest/sinks.kry"]);
    assert_eq!(code, 0, "{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(json["inferred"], true, "{json}");
    let dir = std::env::temp_dir().join(format!("kryos_manifest_inferred_dir_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy("tests/manifest/sinks.kry", dir.join("sinks.kry")).unwrap();
    let (stdout, stderr, code) = run_full(&["manifest", "--caps", "--inferred", dir.to_str().unwrap()]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 0, "{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(json["inferred"], true, "directory manifest: {json}");
}

// --- v1.5 pre-release: manifest-diff fails closed ---------------------------

/// Write `body` to a fresh temp file named `name`; returns its path.
fn temp_kry(tag: &str, name: &str, body: &str) -> String {
    let dir = std::env::temp_dir().join(format!("kryos_manifest_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    p.to_str().unwrap().to_string()
}

/// (d) A file `kryos check` rejects for its capabilities has no inferred
/// manifest: an unannotated `main` reading the environment.
#[test]
fn manifest_inferred_fails_on_a_capability_error() {
    let f = temp_kry("capfail", "main.kry", "fn main() {\n    println(env_get(\"HOME\"))\n}\n");
    let (stdout, stderr, code) = run_full(&["manifest", "--caps", "--inferred", &f]);
    assert_ne!(code, 0, "manifest of a file that fails the capability check: {stdout}");
    assert!(stderr.contains("does not check"), "{stderr}");
}

/// (f) Only `pub` actors are public API.
#[test]
fn manifest_inferred_public_map_skips_non_pub_actors() {
    let body = concat!(
        "actor Hidden {\n    n: i64\n\n    fn ping(self) {\n        println(\"p\")\n    }\n}\n\n",
        "pub /* exported */ actor Shown {\n    n: i64\n\n    fn ping(self) {\n        println(\"p\")\n    }\n}\n\n",
        "fn main() {\n}\n",
    );
    let f = temp_kry("actors", "main.kry", body);
    let (stdout, stderr, code) = run_full(&["manifest", "--caps", "--inferred", &f]);
    assert_eq!(code, 0, "{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert!(json["public"].get("Hidden").is_none(), "non-pub actor in the public map: {json}");
    assert!(json["public"].get("Shown").is_some(), "pub actor missing: {json}");
}

/// (c) A non-literal first argument is recorded as its normalized source
/// text, so a changed dynamic argument shows in a diff.
#[test]
fn manifest_inferred_records_non_literal_argument_text() {
    let body = "fn key() -> str {\n    return \"HOME\"\n}\n\n@capabilities(process)\nfn main() {\n    println(env_get(  key( ) ))\n}\n";
    let f = temp_kry("argexpr", "main.kry", body);
    let (stdout, stderr, code) = run_full(&["manifest", "--caps", "--inferred", &f]);
    assert_eq!(code, 0, "{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    let s = &json["functions"]["main"]["sinks"][0];
    assert_eq!(s["callee"], "env_get", "{json}");
    assert!(s.get("arg").is_none(), "{json}");
    assert_eq!(s["arg_expr"], "key( )", "{json}");
}

/// Security review M1/M3: the recorded text covers every argument, and
/// whitespace is collapsed only outside string literals (`"a  b"` and
/// `"a b"` are different keys).
#[test]
fn manifest_inferred_records_all_arguments_and_keeps_string_spacing() {
    let body = "fn key(p: str) -> str {\n    return p\n}\n\n@capabilities(process, fs:write)\nfn main() {\n    println(env_get(  key(  \"a  b\"  ) ))\n    println(to_string(file_write(\"PATH\",   key(\"x\"))))\n}\n";
    let f = temp_kry("argall", "main.kry", body);
    let (stdout, stderr, code) = run_full(&["manifest", "--caps", "--inferred", &f]);
    assert_eq!(code, 0, "{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    let sinks = &json["functions"]["main"]["sinks"];
    assert_eq!(sinks[0]["arg_expr"], "key( \"a  b\" )", "{json}");
    assert_eq!(sinks[1]["callee"], "file_write", "{json}");
    assert_eq!(sinks[1]["arg"], "PATH", "{json}");
    assert_eq!(sinks[1]["arg_expr"], "\"PATH\", key(\"x\")", "{json}");
}

/// Two entries can never share a manifest key: a method spelled with the
/// shadow prefix stays apart from its unprefixed sibling, and its sink shows.
#[test]
fn manifest_inferred_never_merges_two_methods_into_one_key() {
    let body = concat!(
        "struct T {\n    n: i64\n}\n\n",
        "impl T {\n    fn ping(self) -> i64 {\n        return 1\n    }\n",
        "    fn __kry_shadow_ping(self) -> str {\n        return env_get(\"HOME\")\n    }\n}\n\n",
        "@capabilities(process)\nfn main() {\n    let t = T { n: 1 }\n    println(t.__kry_shadow_ping())\n    println(to_string(t.ping()))\n}\n",
    );
    let f = temp_kry("shadowdup", "main.kry", body);
    let (stdout, stderr, code) = run_full(&["manifest", "--caps", "--inferred", &f]);
    assert_eq!(code, 0, "{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    let fns = &json["functions"];
    assert_eq!(fns["T::ping"]["capabilities"], serde_json::json!([]), "the pure method stays pure: {json}");
    assert_eq!(fns["T::__kry_shadow_ping"]["sinks"][0]["callee"], "env_get", "{json}");
}
