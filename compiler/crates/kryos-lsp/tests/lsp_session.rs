//! The language server checks a buffer like `kryos check` checks the file:
//! imports resolve, the default (`inferred`) capability mode applies, and a
//! warm server reports exactly what a cold one does.

use std::path::{Path, PathBuf};

use kryos_lsp::LspServer;
use serde_json::{json, Value};

fn server() -> LspServer {
    let mut s = LspServer::new();
    s.handle_request("initialize", &json!(1), &json!({})).expect("initialize");
    s.handle_notification("initialized", &json!({}));
    s
}

fn temp_project(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_lsp_session_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `file:///C:/...` (Windows) or `file:///home/...`, with `:` percent-encoded
/// the way VS Code sends it.
fn uri_of(path: &Path) -> String {
    let p = path.to_string_lossy().replace('\\', "/");
    let p = p.trim_start_matches('/').replacen(':', "%3A", 1);
    format!("file:///{p}")
}

fn diags(notes: &[Value]) -> Vec<Value> {
    notes
        .iter()
        .filter(|n| n["method"] == "textDocument/publishDiagnostics")
        .flat_map(|n| n["params"]["diagnostics"].as_array().cloned().unwrap_or_default())
        .collect()
}

fn open(s: &mut LspServer, uri: &str, text: &str) -> Vec<Value> {
    diags(&s.handle_notification(
        "textDocument/didOpen",
        &json!({"textDocument": {"uri": uri, "languageId": "kryos", "version": 1, "text": text}}),
    ))
}

fn change(s: &mut LspServer, uri: &str, version: i64, text: &str) -> Vec<Value> {
    diags(&s.handle_notification(
        "textDocument/didChange",
        &json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": text}]}),
    ))
}

fn errors(d: &[Value]) -> Vec<&Value> {
    d.iter().filter(|x| x["severity"] == 1).collect()
}

/// Every publishDiagnostics notification in `notes`, as (uri, diagnostics).
fn publishes(notes: &[Value]) -> Vec<(String, Vec<Value>)> {
    notes
        .iter()
        .filter(|n| n["method"] == "textDocument/publishDiagnostics")
        .map(|n| {
            let uri = n["params"]["uri"].as_str().unwrap().to_string();
            (uri, n["params"]["diagnostics"].as_array().cloned().unwrap_or_default())
        })
        .collect()
}

/// The diagnostics published for the file whose URI ends in `name`.
fn published_for(notes: &[Value], name: &str) -> Option<Vec<Value>> {
    publishes(notes).into_iter().find(|(u, _)| u.ends_with(name)).map(|(_, d)| d)
}

const BAD_UTIL: &str = "pub fn answer() -> i64 {\n    return no_such_name\n}\n";
const GOOD_UTIL: &str = "pub fn answer() -> i64 {\n    return 42\n}\n";
const USES_UTIL: &str = "use util::{answer}\n\nfn main() {\n    println(to_string(answer()))\n}\n";

#[test]
fn an_imported_module_error_is_published_on_that_module() {
    // v1.6 D2: the error belongs to util.kry, at util.kry's own line.
    let dir = temp_project("modpub");
    std::fs::write(dir.join("util.kry"), BAD_UTIL).unwrap();
    let uri = uri_of(&dir.join("main.kry"));
    let mut s = server();
    let notes = s.handle_notification(
        "textDocument/didOpen",
        &json!({"textDocument": {"uri": uri, "languageId": "kryos", "version": 1, "text": USES_UTIL}}),
    );
    let main = published_for(&notes, "main.kry").expect("main.kry publish");
    assert!(errors(&main).is_empty(), "the module's error is not the open buffer's: {main:#?}");
    let util = published_for(&notes, "util.kry").expect("util.kry publish");
    let errs = errors(&util);
    assert_eq!(errs.len(), 1, "{util:#?}");
    assert_eq!(errs[0]["range"]["start"]["line"], 1, "line 2 of util.kry: {util:#?}");

    // Fixed on disk: the next check clears util.kry.
    std::fs::write(dir.join("util.kry"), GOOD_UTIL).unwrap();
    let notes = s.handle_notification(
        "textDocument/didChange",
        &json!({"textDocument": {"uri": uri, "version": 2}, "contentChanges": [{"text": USES_UTIL}]}),
    );
    let util = published_for(&notes, "util.kry").expect("util.kry cleared");
    assert!(util.is_empty(), "{util:#?}");
}

#[test]
fn an_open_module_owns_its_own_diagnostics() {
    let dir = temp_project("modopen");
    std::fs::write(dir.join("util.kry"), BAD_UTIL).unwrap();
    let mut s = server();
    open(&mut s, &uri_of(&dir.join("util.kry")), BAD_UTIL);
    let notes = s.handle_notification(
        "textDocument/didOpen",
        &json!({"textDocument": {"uri": uri_of(&dir.join("main.kry")), "languageId": "kryos", "version": 1, "text": USES_UTIL}}),
    );
    assert!(published_for(&notes, "util.kry").is_none(), "{:#?}", publishes(&notes));
}

#[test]
fn lsp_resolves_imports_like_check() {
    let dir = temp_project("imports");
    std::fs::write(dir.join("util.kry"), "fn answer() -> i64 {\n    return 42\n}\n").unwrap();
    let uri = uri_of(&dir.join("main.kry"));
    let text = "use util::{answer}\nuse std::string::{repeat}\n\nfn main() {\n    println(repeat(to_string(answer()), 2))\n}\n";
    let d = open(&mut server(), &uri, text);
    assert!(errors(&d).is_empty(), "imported names must resolve in the editor: {d:#?}");
}

#[test]
fn lsp_uses_default_capability_mode() {
    let dir = temp_project("caps");
    let uri = uri_of(&dir.join("main.kry"));
    let d = open(&mut server(), &uri, "fn main() {\n    println(env_get(\"HOME\"))\n}\n");
    assert!(
        errors(&d).iter().any(|x| x["code"] == "E0505"),
        "an unannotated main reading the environment is rejected by `kryos check`: {d:#?}"
    );
}

#[test]
fn lsp_diagnostics_identical_warm_vs_cold() {
    let dir = temp_project("warm");
    std::fs::write(dir.join("util.kry"), "fn answer() -> i64 {\n    return 42\n}\n").unwrap();
    let uri = uri_of(&dir.join("main.kry"));
    let edits = [
        "use util::{answer}\n\nfn main() {\n    println(to_string(answer()))\n}\n",
        "use util::{answer}\n\nfn main() {\n    let x: i64 = \"no\"\n    println(to_string(answer()))\n}\n",
        "use util::{answer}\nuse std::string::{repeat}\n\nfn main() {\n    println(repeat(to_string(answer()), 3))\n}\n",
        "use util::{answer}\n\nfn main() {\n    println(env_get(\"HOME\"))\n}\n",
        "use util::{missing}\n\nfn main() {\n    println(to_string(missing()))\n}\n",
        "fn main() {\n    println(\"done\")\n}\n",
    ];
    let mut warm = server();
    let mut got = open(&mut warm, &uri, edits[0]);
    for (i, text) in edits.iter().enumerate() {
        if i > 0 {
            got = change(&mut warm, &uri, i as i64 + 1, text);
        }
        let cold = open(&mut server(), &uri, text);
        assert_eq!(got, cold, "edit {i}: warm diagnostics differ from a fresh server's");
    }
}
