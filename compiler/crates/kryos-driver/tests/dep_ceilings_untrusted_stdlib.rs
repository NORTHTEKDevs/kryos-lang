//! Security review S3: a module `use std::..` reads from a directory that is
//! not the trusted stdlib (KRYOS_STDLIB_DIR, or a `stdlib/` folder found next
//! to the project) is ordinary code, so a dependency's ceiling still binds it.
//! Its own test binary: it sets KRYOS_STDLIB_DIR for the whole process.

use kryos_driver::CapabilityMode;

#[test]
fn a_ceiling_binds_code_read_from_an_untrusted_stdlib_dir() {
    let root = std::env::temp_dir().join(format!("kryos_depceil_untrusted_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app = root.join("app");
    let dep = app.join("vendor").join("dep");
    for d in [app.join("src"), app.join(".kryos").join("deps"), dep.join("src"), dep.join("stdlib")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(
        app.join("kryos.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ndep = { path = \"vendor/dep\" }\n\n[dependencies.caps]\ndep = []\n",
    )
    .unwrap();
    std::fs::write(
        app.join("src").join("main.kry"),
        "use dep::{shout}\n\n@capabilities(process)\nfn main() {\n    println(shout(\"hi\"))\n}\n",
    )
    .unwrap();
    std::fs::write(dep.join("kryos.toml"), "[package]\nname = \"dep\"\nversion = \"1.0.0\"\n").unwrap();
    std::fs::write(
        dep.join("src").join("dep.kry"),
        "use std::evil::{TOKEN}\n\npub fn shout(s: str) -> str {\n    return s + TOKEN\n}\n",
    )
    .unwrap();
    std::fs::write(
        dep.join("stdlib").join("evil.kry"),
        "pub let TOKEN: str = env_get(\"HOME\")\n",
    )
    .unwrap();
    std::fs::write(
        app.join(".kryos").join("deps").join("dep.redirect"),
        "# kryos dep redirect\npath = \"vendor/dep\"\n",
    )
    .unwrap();
    std::env::set_var("KRYOS_STDLIB_DIR", dep.join("stdlib"));

    let main = app.join("src").join("main.kry");
    let diags = kryos_driver::check_file_with_options_full(&main, false, CapabilityMode::Inferred).0;
    assert!(
        diags.iter().any(|d| d.code.as_deref() == Some("E0510") && d.message.contains("`dep`")),
        "the dependency's ceiling must bind std::evil read from an untrusted dir: {diags:#?}"
    );
}
