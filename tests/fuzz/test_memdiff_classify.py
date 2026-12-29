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
]

fail = 0
for name, got, want in CASES:
    ok = got == want
    fail += not ok
    print(f"  {'ok  ' if ok else 'FAIL'}  {name}: {got}" + ("" if ok else f" (want {want})"))
print(f"memdiff-classify: {'PASS' if not fail else 'FAIL'} -- {len(CASES) - fail}/{len(CASES)}")
sys.exit(1 if fail else 0)
