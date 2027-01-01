//! v1.6 P2 Task 5: running obligations through Z3, with the result cache.
//! Every test prints `SKIP: z3 not found` and passes when no Z3 is
//! installed (set `KRYOS_Z3` or put `z3` on PATH; CI installs one).

use std::path::{Path, PathBuf};

use kryos_driver::{compile_file, BuildConfig, BuildMode, CapabilityMode, OutputType};
use kryos_verify::{find_z3, obligations, run_obligation, ModelValue, Obligation, ObligationKind, ProofCache, SolverConfig, Verdict};

fn temp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_verify_solver_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn items(tag: &str, src: &str, target: &str) -> Vec<Obligation> {
    let path = temp(tag).join("p.kry");
    std::fs::write(&path, src).expect("write");
    let config = BuildConfig {
        input: path.to_string_lossy().to_string(),
        output: None,
        mode: BuildMode::Debug,
        output_type: OutputType::Mir,
        target: None,
        capabilities: Vec::new(),
        verbose: false,
        skip_ownership: false,
        lto: false,
        debug_info: false,
        use_cache: false,
        split_async_awaits: true,
        strict_capabilities: false,
        capability_mode: CapabilityMode::Permissive,
    };
    kryos_mir::set_verify_contracts(true);
    let r = compile_file(&path, &config);
    kryos_mir::set_verify_contracts(false);
    assert!(r.success, "compile failed: {:?}", r.diagnostics);
    let fo = obligations(&r.mir.expect("mir"), &[target.to_string()]).remove(0);
    assert_eq!(fo.unknown, None);
    fo.items
}

fn z3() -> Option<PathBuf> {
    let z = find_z3();
    if z.is_none() {
        println!("SKIP: z3 not found");
    }
    z
}

fn test_key(byte: u8) -> ring::hmac::Key {
    ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &[byte; 32])
}

fn proof_cache(dir: &Path, byte: u8) -> ProofCache {
    ProofCache { dir: dir.to_path_buf(), key: test_key(byte) }
}

fn cfg(z3: Option<PathBuf>, cache: Option<&Path>) -> SolverConfig {
    SolverConfig { z3, timeout_ms: 5000, cache: cache.map(|d| proof_cache(d, 7)) }
}

const GOOD: &str = "@requires(a > 0)\n@ensures(result > a)\nfn inc(a: i64) -> i64 {\n    return a + 1\n}\nfn main() {\n    println(to_string(inc(1)))\n}\n";

#[test]
fn proves_true_ensures() {
    let Some(z) = z3() else { return };
    let its = items("prove", GOOD, "inc");
    assert_eq!(its.len(), 1);
    assert_eq!(run_obligation(&its[0], &cfg(Some(z), None)), Verdict::Proved);
}

#[test]
fn refutes_false_ensures_with_model() {
    let Some(z) = z3() else { return };
    let its = items("refute", "@ensures(result >= 0)\nfn dec(a: i64) -> i64 {\n    return a - 1\n}\nfn main() {\n    println(to_string(dec(1)))\n}\n", "dec");
    assert_eq!(its[0].kind, ObligationKind::Ensures);
    match run_obligation(&its[0], &cfg(Some(z), None)) {
        Verdict::Refuted(model) => {
            assert_eq!(model.len(), 1, "{model:?}");
            assert_eq!(model[0].0, "a");
            let ModelValue::Int(a) = model[0].1 else { panic!("{model:?}") };
            let r = a.checked_sub(1).expect("the counterexample does not overflow");
            assert!(r < 0, "a = {a} does not break result >= 0");
        }
        v => panic!("expected refuted, got {v:?}"),
    }
}

#[test]
fn timeout_is_unknown_and_not_cached() {
    let Some(z) = z3() else { return };
    // Factor a 62-bit semiprime: far beyond 1 ms.
    let src = "@requires(a > 1 && b > 1 && a < 2147483648 && b < 2147483648)\n@ensures(result != 4611686014132420609)\nfn m(a: i64, b: i64) -> i64 {\n    return a * b\n}\nfn main() {\n    println(to_string(m(2, 3)))\n}\n";
    let its = items("timeout", src, "m");
    let cache = temp("timeout_cache");
    let c = SolverConfig { z3: Some(z), timeout_ms: 1, cache: Some(proof_cache(&cache, 7)) };
    match run_obligation(&its[0], &c) {
        Verdict::Unknown(why) => assert!(!why.is_empty()),
        v => panic!("expected unknown, got {v:?}"),
    }
    let entries = std::fs::read_dir(&cache).map(|d| d.count()).unwrap_or(0);
    assert_eq!(entries, 0, "an unknown answer must not be cached");
}

#[test]
fn missing_z3_is_unknown() {
    let its = items("missing", GOOD, "inc");
    match run_obligation(&its[0], &cfg(Some(PathBuf::from("no-such-z3")), None)) {
        Verdict::Unknown(why) => assert!(why.contains("no-such-z3"), "{why}"),
        v => panic!("expected unknown, got {v:?}"),
    }
    match run_obligation(&its[0], &cfg(None, None)) {
        Verdict::Unknown(why) => assert!(why.contains("z3"), "{why}"),
        v => panic!("expected unknown, got {v:?}"),
    }
}

/// A stand-in solver that reports the real Z3's version line and fails on
/// every query: answering `Proved` through it proves the cache was used.
fn fake_solver(dir: &Path, version: &str) -> PathBuf {
    if cfg!(windows) {
        let p = dir.join("fakez3.cmd");
        std::fs::write(&p, format!("@echo off\r\nif \"%1\"==\"--version\" (\r\necho {version}\r\nexit /b 0\r\n)\r\nexit /b 3\r\n")).expect("script");
        p
    } else {
        let p = dir.join("fakez3");
        std::fs::write(&p, format!("#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '{version}'; exit 0; fi\nexit 3\n")).expect("script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        p
    }
}

#[test]
fn cache_hit_skips_solver() {
    let Some(z) = z3() else { return };
    let its = items("cache", GOOD, "inc");
    let cache = temp("cache_dir");
    assert_eq!(run_obligation(&its[0], &cfg(Some(z.clone()), Some(&cache))), Verdict::Proved);
    let files: Vec<_> = std::fs::read_dir(&cache).expect("cache dir").collect();
    assert_eq!(files.len(), 1, "one cached answer");
    let version = String::from_utf8(std::process::Command::new(&z).arg("--version").output().expect("z3 --version").stdout).expect("utf8");
    let fake = fake_solver(cache.parent().expect("parent"), version.trim());
    assert_eq!(run_obligation(&its[0], &cfg(Some(fake.clone()), Some(&cache))), Verdict::Proved);
    // Without the cache the same fake solver cannot answer.
    assert!(matches!(run_obligation(&its[0], &cfg(Some(fake), None)), Verdict::Unknown(_)));
}

/// P2 security review C: an entry rewritten on disk (a refuted answer
/// turned into `unsat`) or signed with another key is a miss: the solver
/// runs again and the contract stays refuted.
#[test]
fn forged_cache_entry_is_not_trusted() {
    let Some(z) = z3() else { return };
    let src = "@ensures(result > x)\nfn same(x: i64) -> i64 {\n    return x\n}\nfn main() {\n    println(to_string(same(1)))\n}\n";
    let its = items("forged", src, "same");
    let cache = temp("forged_cache");
    assert!(matches!(run_obligation(&its[0], &cfg(Some(z.clone()), Some(&cache))), Verdict::Refuted(_)));
    let entry = std::fs::read_dir(&cache).expect("cache dir").next().expect("one entry").expect("entry").path();
    let text = std::fs::read_to_string(&entry).expect("entry text");
    let mut v: serde_json::Value = serde_json::from_str(&text).expect("json");
    let out = v["output"].as_str().expect("output").to_string();
    v["output"] = serde_json::Value::String(out.replacen("sat", "unsat", 1));
    std::fs::write(&entry, v.to_string()).expect("forge");
    assert!(matches!(run_obligation(&its[0], &cfg(Some(z.clone()), Some(&cache))), Verdict::Refuted(_)), "forged output trusted");
    // A valid entry under another key is a miss as well.
    let other = SolverConfig { z3: Some(z), timeout_ms: 5000, cache: Some(proof_cache(&cache, 9)) };
    assert!(matches!(run_obligation(&its[0], &other), Verdict::Refuted(_)));
    let fake_dir = temp("forged_fake");
    let version = String::from_utf8(std::process::Command::new(other.z3.as_ref().unwrap()).arg("--version").output().expect("v").stdout).expect("utf8");
    let fake = fake_solver(&fake_dir, version.trim());
    // Signed by key 9 now: key 7 must not accept it, so the fake solver is asked and cannot answer.
    assert!(matches!(run_obligation(&its[0], &cfg(Some(fake), Some(&cache))), Verdict::Unknown(_)));
}

#[test]
fn approximate_counterexample_is_unknown() {
    let Some(z) = z3() else { return };
    let src = "@requires(b != 0)\nfn dv(a: i64, b: i64) -> i64 {\n    return a / b\n}\nfn main() {\n    let s: str = \"abc\"\n    println(to_string(dv(9, len(s))))\n}\n";
    let its = items("approx", src, "main");
    assert!(its[0].approximate);
    match run_obligation(&its[0], &cfg(Some(z), None)) {
        Verdict::Unknown(why) => assert!(why.contains("does not model"), "{why}"),
        v => panic!("expected unknown, got {v:?}"),
    }
}

#[test]
fn two_invariants_on_one_loop_prove() {
    let Some(z) = z3() else { return };
    let src = "@requires(n >= 0)\n@ensures(result == n)\nfn count(n: i64) -> i64 {\n    let mut i = 0\n    @invariant(i >= 0)\n    @invariant(i <= n)\n    while i < n {\n        i = i + 1\n    }\n    return i\n}\nfn main() {\n    println(to_string(count(3)))\n}\n";
    let its = items("twoinv", src, "count");
    assert!(its.len() >= 5, "{its:?}");
    for o in &its {
        assert_eq!(run_obligation(o, &cfg(Some(z.clone()), None)), Verdict::Proved, "{:?} #{}", o.kind, o.contract_index);
    }
}
