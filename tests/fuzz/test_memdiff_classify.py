"""Pure checks of run_memdiff's classification (no compiler runs).
Run: python tests/fuzz/test_memdiff_classify.py  (exit 0 = pass)."""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_memdiff as m  # noqa: E402

REFUSAL = ("error: codegen (wasm) failed: wasm codegen: WASM backend v0.1 does not yet "
           "support: a map in `main`\nerror: compilation failed with 1 error")
ZERO = {"arr": 0, "str": 0, "arc": 0, "box": 0, "raw": 0}


def leg(**kw):
    r = {"status": "ran", "rc": 0, "diag_rc": 0, "stdout_sha": "s", "live": dict(ZERO), "overfree": 0}
    r.update(kw)
    return r


CASES = [
    # I1: only a clean subset refusal is out-of-subset; anything else failed.
    ("wasm refusal", m.wasm_build_status(1, REFUSAL), "out-of-subset"),
    ("wasm panic", m.wasm_build_status(101, "thread 'main' panicked at lower.rs"), "build-failed"),
    ("wasm timeout", m.wasm_build_status("timeout", ""), "build-failed"),
    ("wasm oserror", m.wasm_build_status("oserror", "not found"), "build-failed"),
    ("wasm ICE rc1", m.wasm_build_status(1, "internal compiler error: ownership"), "build-failed"),
    # A failed wasm build is never dropped, even outside --gen wasm.
    ("dropped only on refusal",
     m.classify({"jit": leg(), "wasm": {"status": "build-failed"}}, False), "build-failed"),
    ("refusal dropped", m.classify({"jit": leg(), "wasm": {"status": "out-of-subset"}}, False), "ok"),
    # I2: a FREE_DIAG pass that timed out or exited differently is not ok.
    ("diag timeout", m.classify({"jit": leg(diag_rc="timeout")}, False), "nostats"),
    ("diag crash", m.classify({"jit": leg(diag_rc=3221226356)}, False), "nostats"),
    ("baseline ok", m.classify({"jit": leg(), "cl": leg()}, False), "ok"),
    # Review I4 follow-up: a use-after-free that every leg shares shows only as
    # output that changes when FREE_DIAG stops freeing memory.
    ("diag stdout differs", m.classify({"jit": leg(diag_sha="d"), "cl": leg(diag_sha="d")}, False),
     "stdout-divergent"),
    ("diag stdout same", m.classify({"jit": leg(diag_sha="s")}, False), "ok"),
    # v1.6 M1: `ok` needs exit code 0; a uniform nonzero exit is its own class.
    ("uniform panic", m.classify({"jit": leg(rc=101, diag_rc=101), "cl": leg(rc=101, diag_rc=101)}, False),
     "exit-nonzero"),
    # v1.6 M3: every leg dropping out is reported, never a KeyError.
    ("all legs dropped", m.classify({"wasm": {"status": "out-of-subset"}}, False), "out-of-subset"),
    ("wasm-only legs need --gen wasm", m.leg_gen_problem(["wasm"], "fuzz") is not None, True),
    ("--gen wasm needs the wasm leg", m.leg_gen_problem(["jit", "ll"], "wasm") is not None, True),
    ("mixed legs fine", m.leg_gen_problem(["jit", "wasm"], "fuzz"), None),
    ("wasm pairing fine", m.leg_gen_problem(["jit", "wasm"], "wasm"), None),
    # v1.6 M6: the host's import-shape refusal (exit 3) is a harness error.
    ("host shape refusal", m.wasm_run_status(3, "wasm-host: harness-error: kryos_own_layout expects"),
     "harness-error"),
    ("host trap is not", m.wasm_run_status(1, "RuntimeError: unreachable"), None),
    # v1.6 M8: the stats pass's raw double-free count is an over-free.
    ("raw double frees counted", m.stats_overfree("[alloc-stats] raw double-frees=2\n"), 2),
    ("no line, none", m.stats_overfree("[alloc-stats] raw allocs=1 frees=1 live=0\n"), 0),
]

# v1.6 M5: every over-free report the runtime can print (str, array, map, arc,
# raw, box) matches OVERFREE_RE. The texts are read from the runtime source, so
# a renamed report fails here instead of silently going unseen.
RT = Path(__file__).resolve().parents[2] / "compiler" / "crates" / "kryos-rt" / "src"
reports = set()
for src in RT.glob("*.rs"):
    text = src.read_text(encoding="utf-8")
    reports.update(m.re.findall(r'diag_report\(\s*&?(?:format!\(\s*)?"([a-z]+ [A-Z-]+)', text))
    reports.update(m.re.findall(r'"(kryos_free: double free)', text))
kinds = {r.split()[0] for r in reports}
CASES.append(("runtime over-free kinds found", sorted(kinds & {"str", "array", "map", "arc", "raw", "kryos_free:"}),
              ["arc", "array", "kryos_free:", "map", "raw", "str"]))
for r in sorted(reports):
    if "FREE" in r or "free" in r:
        CASES.append((f"over-free text '{r}'", bool(m.OVERFREE_RE.search(r)), True))

fail = 0
for name, got, want in CASES:
    ok = got == want
    fail += not ok
    print(f"  {'ok  ' if ok else 'FAIL'}  {name}: {got}" + ("" if ok else f" (want {want})"))
print(f"memdiff-classify: {'PASS' if not fail else 'FAIL'} -- {len(CASES) - fail}/{len(CASES)}")
sys.exit(1 if fail else 0)
