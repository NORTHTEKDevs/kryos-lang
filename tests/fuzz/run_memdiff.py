#!/usr/bin/env python3
"""Memory differential fuzz driver (v1.5 P2).

For each program, run every leg with KRYOS_MEMSTATS=1 KRYOS_ALLOC_STATS=1 and
compare what each leg leaves alive at exit, per kind (arr, str, arc, box,
raw), plus stdout and exit code. A second pass per leg runs under
KRYOS_FREE_DIAG=1 and counts over-free reports (alloc-stats is not
meaningful under FREE_DIAG, so the passes are separate).

Live-at-exit is compared, never allocation totals: backends legitimately
differ in how many temporaries they create, but a correct program ends with
nothing alive on every one of them.

Legs: jit (`kryos run`), cl (`kryos build`, Cranelift AOT), ll
(`kryos build --release`, LLVM AOT), wasm (`--backend wasm` built and run with
the owner ledger, KRYOS_WASM_OWN_LEDGER=1; compared on projected kinds:
str, arr+box, arc, raw). `--gen wasm` claims the Wasm subset, so a Wasm
build refusal is the finding `out-of-subset`; with another generator the
Wasm leg just drops out of a case it cannot build.

Verdicts, worst first (a case gets the first that applies):
  gen-broken        the generated program does not type-check (generator bug)
  harness-error     the driver itself could not run a leg (no compiler, no
                    node for the Wasm leg, a host that refused the module)
  build-failed      a leg could not build a program that type-checks
  out-of-subset     the Wasm backend refused a construct under `--gen wasm`
                    (with another generator the Wasm leg drops out instead)
  nostats           a leg exited without printing its stats lines
  overfree          a negative live count, a FREE_DIAG over-free report, or a
                    raw double free counted by the stats pass
  stdout-divergent  stdout or exit code differ between legs
  exit-nonzero      every leg agrees, but on a nonzero exit (a uniform panic)
  leak-divergent    live counts differ between legs
  leak-uniform      every leg agrees, but something is alive at exit
  ok                every leg agrees, exits 0, and nothing is alive

Exit code: 0 no finding, 1 any finding, 2 usage error.
KRYOS_BIN overrides the compiler path (default compiler/target/release/kryos).

Usage:
  python run_memdiff.py --gen fuzz --seeds 1-40
  python run_memdiff.py --file prog.kry --legs jit,ll -v
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
GENS = {"fuzz": [HERE / "gen_fuzz.py"], "grammar": [HERE / "gen_grammar.py"],
        "wasm": [HERE / "gen_fuzz.py", "--subset", "wasm"]}
KRYOS = REPO / "compiler" / "target" / "release" / "kryos.exe"
if not KRYOS.exists():
    KRYOS = REPO / "compiler" / "target" / "release" / "kryos"
if os.environ.get("KRYOS_BIN"):
    KRYOS = Path(os.environ["KRYOS_BIN"])
WASM_HOST = REPO / "tools" / "wasm-host" / "run.mjs"
ALL_LEGS = ["jit", "cl", "ll", "wasm"]
DEFAULT_LEGS = ["jit", "cl", "ll"]
KINDS = ["arr", "str", "arc", "box", "raw"]
# With the Wasm leg, kinds are compared projected: a native struct is a box
# (Cranelift) or inline (LLVM) and a Cranelift tuple is an array, while the
# Wasm host keeps structs, tuples and arrays in one table.
PROJECTED = ["str", "arr+box", "arc", "raw"]
WASM_RE = re.compile(r"^\[alloc-stats\] (box|str|arr) allocs=\d+ frees=\d+ live=(-?\d+)", re.M)
WASM_COUNT_RE = re.compile(r"^\[alloc-stats\] (overfree|untracked)=(\d+)", re.M)
RUN_TIMEOUT = 60
BUILD_TIMEOUT = 300
OVERFREE_RE = re.compile(r"DOUBLE-FREE|double free|AFTER-FREE", re.IGNORECASE)
MS_RE = re.compile(
    r"^\[memstats\] arr_new=(\d+) arr_freeCALL=\d+ arr_dealloc=(\d+).*"
    r"str_new=(\d+) str_freeCALL=\d+ str_dealloc=(\d+)", re.M)
AS_RE = re.compile(r"^\[alloc-stats\] (arc|box|raw) allocs=\d+ frees=\d+ live=(-?\d+)", re.M)
STATS_LINE = re.compile(r"^\[(memstats|alloc-stats)\]")
# The stats pass's own over-free signal: a raw block freed twice (v1.6 M8).
RAW_DF_RE = re.compile(r"^\[alloc-stats\] raw double-frees=(\d+)", re.M)
VERDICT_ORDER = ["gen-broken", "harness-error", "build-failed", "out-of-subset", "nostats",
                 "overfree", "stdout-divergent", "exit-nonzero", "leak-divergent", "leak-uniform",
                 "ok"]
# Self-test knobs only (memdiff_selftest.sh): append a line to one leg's
# stdout, or break one leg's build, to drive those verdicts from a real run.
TEST_STDOUT_LEG = os.environ.get("MEMDIFF_TEST_STDOUT")
TEST_BREAK_BUILD_LEG = os.environ.get("MEMDIFF_TEST_BREAK_BUILD")


def stats_overfree(stderr):
    """Raw double frees the stats pass counted (0 without the line)."""
    return sum(int(n) for n in RAW_DF_RE.findall(stderr))


def leg_gen_problem(legs, gen):
    """A usage error for a leg / generator pairing that cannot mean anything,
    or None (v1.6 M3)."""
    if gen == "wasm" and "wasm" not in legs:
        return "--gen wasm claims the Wasm subset; include the wasm leg (--legs ...,wasm)"
    if gen != "wasm" and all(l == "wasm" for l in legs):
        return ("--legs wasm alone needs --gen wasm: outside the claimed subset a refused build "
                "drops the leg and nothing is left to compare")
    return None


def toolchain_problem(legs):
    """What the driver needs before any case runs, or None (v1.6 M2)."""
    if not KRYOS.is_file():
        return f"compiler not found at {KRYOS} (build it, or set KRYOS_BIN)"
    if "wasm" in legs and shutil.which("node") is None:
        return "the wasm leg needs node on PATH"
    if "wasm" in legs and not WASM_HOST.is_file():
        return f"wasm host not found at {WASM_HOST}"
    return None


def wasm_run_status(rc, stderr):
    """The host refused the module's ledger import shapes (exit 3): a harness
    error, not a missing report (v1.6 M6). None for any other run."""
    if rc == 3 and "wasm-host: harness-error:" in stderr:
        return "harness-error"
    return None


def parse_seeds(spec):
    out = []
    for part in spec.split(","):
        part = part.strip()
        if "-" in part:
            a, b = part.split("-", 1)
            out.extend(range(int(a), int(b) + 1))
        elif part:
            out.append(int(part))
    return out


def parse_live(stderr):
    """-> {kind: live} or None when a stats line is missing."""
    ms = MS_RE.findall(stderr)
    found = dict(AS_RE.findall(stderr))
    if not ms or any(k not in found for k in ("arc", "box", "raw")):
        return None
    an, ad, sn, sd = (int(x) for x in ms[-1])
    return {"arr": an - ad, "str": sn - sd, "arc": int(found["arc"]),
            "box": int(found["box"]), "raw": int(found["raw"])}


def run(cmd, env, timeout, cwd):
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout,
                           env=env, cwd=cwd, errors="replace")
        return r.returncode, r.stdout, r.stderr
    except subprocess.TimeoutExpired:
        return "timeout", "", ""
    except OSError as e:
        return "oserror", "", str(e)


def base_env():
    env = dict(os.environ)
    for k in ("KRYOS_MEMSTATS", "KRYOS_ALLOC_STATS", "KRYOS_FREE_DIAG", "KRYOS_FREE_DIAG_MAX"):
        env.pop(k, None)
    env.setdefault("KRYOS_STDLIB_DIR", str(REPO / "compiler" / "stdlib"))
    return env


def leg_command(leg, src, work, env):
    """-> (argv to run the program, None) or (None, failure note)."""
    if leg == "jit":
        return [str(KRYOS), "run", str(src)], None
    exe = work / f"{src.stem}.{leg}.exe"
    flags = ["--release"] if leg == "ll" else []
    if TEST_BREAK_BUILD_LEG == leg:  # self-test knob only
        flags.append("--memdiff-test-no-such-flag")
    rc, out, err = run([str(KRYOS), "build", *flags, str(src), "-o", str(exe)],
                       env, BUILD_TIMEOUT, work)
    if rc != 0 or not exe.exists():
        return None, f"build rc={rc}: {(out + err).strip()[-400:]}"
    return [str(exe)], None


def parse_wasm_live(stderr):
    """-> ({box, str, arr}: live, overfree, note); live None when the ledger
    report is missing or not trustworthy (a handle it never registered)."""
    found = dict(WASM_RE.findall(stderr))
    counts = {k: int(v) for k, v in WASM_COUNT_RE.findall(stderr)}
    if any(k not in found for k in ("box", "str", "arr")) or "overfree" not in counts:
        return None, 0, "no ledger report"
    if counts.get("untracked", 0):
        return None, 0, f"ledger saw {counts['untracked']} untracked handle(s)"
    return {k: int(v) for k, v in found.items()}, counts["overfree"], None


def wasm_build_status(rc, text):
    """A failed Wasm build is `out-of-subset` only when the backend cleanly
    refused a construct; a panic, ICE, timeout or OS error is `build-failed`
    (never dropped from a case)."""
    if rc == 1 and "does not yet support" in text and "internal compiler error" not in text:
        return "out-of-subset"
    return "build-failed"


def run_wasm_leg(src, work):
    env = dict(base_env(), KRYOS_WASM_OWN_LEDGER="1")
    mod = work / f"{src.stem}.wasm"
    rc, out, err = run([str(KRYOS), "build", "--backend", "wasm", str(src), "-o", str(mod)],
                       env, BUILD_TIMEOUT, work)
    if rc != 0 or not mod.exists():
        status = wasm_build_status(rc, out + err) if rc != 0 else "build-failed"
        return {"status": status, "note": f"build rc={rc}: {(out + err).strip()[-400:]}"}
    rc, out, err = run(["node", str(WASM_HOST), str(mod)], env, RUN_TIMEOUT, work)
    if wasm_run_status(rc, err):
        return {"status": "harness-error", "note": err.strip()[-400:]}
    if os.environ.get("MEMDIFF_TEST_STRIP_STATS") == "wasm":  # self-test knob only
        err = "\n".join(l for l in err.splitlines() if not STATS_LINE.match(l))
    live, overfree, note = parse_wasm_live(err)
    stdout = "\n".join(l for l in out.replace("\r", "").splitlines() if not STATS_LINE.match(l))
    r = {"status": "ran", "rc": rc, "stdout": stdout,
         "stdout_sha": hashlib.sha256(stdout.encode()).hexdigest()[:12],
         "live": live, "overfree": overfree}
    if note:
        r["note"] = note
    return r


def run_leg(leg, src, work):
    if leg == "wasm":
        return run_wasm_leg(src, work)
    env = base_env()
    argv, note = leg_command(leg, src, work, env)
    if argv is None:
        return {"status": "build-failed", "note": note}
    menv = dict(env, KRYOS_MEMSTATS="1", KRYOS_ALLOC_STATS="1")
    rc, out, err = run(argv, menv, RUN_TIMEOUT, work)
    if os.environ.get("MEMDIFF_TEST_STRIP_STATS") == leg:  # self-test knob only
        err = "\n".join(l for l in err.splitlines() if not STATS_LINE.match(l))
    denv = dict(env, KRYOS_FREE_DIAG="1", KRYOS_FREE_DIAG_MAX="50")
    drc, dout, derr = run(argv, denv, RUN_TIMEOUT, work)
    overfree = len(OVERFREE_RE.findall(dout + derr)) + stats_overfree(err)
    live = parse_live(err)
    if TEST_STDOUT_LEG == leg:  # self-test knob only
        out += "\nmemdiff-test: this leg differs\n"
        dout += "\nmemdiff-test: this leg differs\n"
    stdout = "\n".join(l for l in out.replace("\r", "").splitlines() if not STATS_LINE.match(l))
    # FREE_DIAG never deallocates, so a use-after-free reads intact memory
    # there: output that differs between the two passes is a finding even
    # when every leg agrees with every other.
    dstdout = "\n".join(l for l in dout.replace("\r", "").splitlines() if not STATS_LINE.match(l))
    return {"status": "ran", "rc": rc, "diag_rc": drc, "stdout": stdout,
            "stdout_sha": hashlib.sha256(stdout.encode()).hexdigest()[:12],
            "diag_sha": hashlib.sha256(dstdout.encode()).hexdigest()[:12],
            "live": live, "overfree": overfree}


def projected(live):
    """Live counts on the kinds every leg (Wasm included) can report."""
    return (live.get("str", 0), live.get("arr", 0) + live.get("box", 0),
            live.get("arc", 0), live.get("raw", 0))


def classify(legs, strict_wasm):
    """`strict_wasm`: the program claims the Wasm subset, so a Wasm build
    refusal is a finding; otherwise the Wasm leg just drops out."""
    if not strict_wasm and legs.get("wasm", {}).get("status") == "out-of-subset":
        legs = {k: v for k, v in legs.items() if k != "wasm"}
        if not legs:  # nothing left to compare (v1.6 M3; main() rejects this pairing)
            return "out-of-subset"
    res = list(legs.values())
    if any(r["status"] == "harness-error" for r in res):
        return "harness-error"
    if any(r["status"] == "build-failed" for r in res):
        return "build-failed"
    if any(r["status"] == "out-of-subset" for r in res):
        return "out-of-subset"
    # A FREE_DIAG pass that timed out or exited differently from the stats
    # pass lost its over-free reports: not evidence of a clean run.
    if any(r["live"] is None or r["rc"] == "timeout" or r.get("diag_rc", r["rc"]) != r["rc"]
           for r in res):
        return "nostats"
    if any(r["overfree"] or any(v < 0 for v in r["live"].values()) for r in res):
        return "overfree"
    if len({(r["rc"], r["stdout_sha"]) for r in res}) > 1:
        return "stdout-divergent"
    if any(r.get("diag_sha", r["stdout_sha"]) != r["stdout_sha"] for r in res):
        return "stdout-divergent"
    # Every leg agrees from here on; `ok` still needs a clean exit (v1.6 M1).
    if res[0]["rc"] != 0:
        return "exit-nonzero"
    if "wasm" in legs:
        lives = {projected(r["live"]) for r in res}
    else:
        lives = {tuple(r["live"][k] for k in KINDS) for r in res}
    if len(lives) > 1:
        return "leak-divergent"
    if any(lives.pop()):
        return "leak-uniform"
    return "ok"


def check_compiles(src, work):
    rc, out, err = run([str(KRYOS), "check", str(src)], base_env(), BUILD_TIMEOUT, work)
    return rc == 0, (out + err).strip()[-400:]


def one_case(src, legs, work, strict_wasm):
    ok, note = check_compiles(src, work)
    if not ok:
        return "gen-broken", {"check": note}
    results = {}
    for leg in legs:
        try:
            results[leg] = run_leg(leg, src, work)
        except Exception as e:  # noqa: BLE001 - reported, never swallowed
            results[leg] = {"status": "harness-error", "note": repr(e)}
    return classify(results, strict_wasm), results


def summary_line(leg, r):
    if r["status"] != "ran":
        return f"    {leg}: {r['status']} {r.get('note', '')[:200]}"
    note = f" ({r['note']})" if r.get("note") else ""
    return f"    {leg}: rc={r['rc']} out={r['stdout_sha']} live={r['live']} overfree={r['overfree']}{note}"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    src_g = ap.add_mutually_exclusive_group(required=True)
    src_g.add_argument("--seeds")
    src_g.add_argument("--file")
    ap.add_argument("--gen", choices=sorted(GENS), default="fuzz")
    ap.add_argument("--legs", default=None,
                    help="default jit,cl,ll; with --gen wasm jit,cl,ll,wasm")
    ap.add_argument("--jsonl")
    ap.add_argument("--keep-dir")
    ap.add_argument("-v", "--verbose", action="store_true")
    args = ap.parse_args()
    strict_wasm = args.gen == "wasm"
    if args.legs is None:
        args.legs = ",".join(ALL_LEGS if strict_wasm else DEFAULT_LEGS)
    legs = [l.strip() for l in args.legs.split(",") if l.strip()]
    unknown = [l for l in legs if l not in ALL_LEGS]
    if unknown or not legs:
        print(f"unknown leg(s): {unknown}; known: {ALL_LEGS}", file=sys.stderr)
        return 2
    problem = leg_gen_problem(legs, args.gen)
    if problem:
        print(f"memdiff: usage: {problem}", file=sys.stderr)
        return 2
    problem = toolchain_problem(legs)
    if problem:
        # Checked before generating, so a missing compiler is never read as
        # every generated program failing to type-check (v1.6 M2).
        print(f"memdiff: harness-error: {problem}")
        if args.file:
            print(f"verdict=harness-error seed=file", flush=True)
        return 1
    work = Path(tempfile.mkdtemp(prefix="kryos_memdiff_"))
    keep = Path(args.keep_dir) if args.keep_dir else None
    if keep:
        keep.mkdir(parents=True, exist_ok=True)
    cases = []
    if args.file:
        cases.append(("file", Path(args.file).resolve()))
    else:
        for seed in parse_seeds(args.seeds):
            p = work / f"{args.gen}_{seed}.kry"
            gen, *gen_args = GENS[args.gen]
            g = subprocess.run([sys.executable, str(gen), *gen_args, "--seed", str(seed), "-o", str(p)],
                               capture_output=True, text=True, timeout=60)
            if g.returncode != 0:
                p.write_text("", encoding="utf-8")
            cases.append((seed, p))
    counts = {v: 0 for v in VERDICT_ORDER}
    jf = open(args.jsonl, "a", encoding="utf-8") if args.jsonl else None
    for seed, src in cases:
        verdict, detail = one_case(src, legs, work, strict_wasm)
        counts[verdict] += 1
        if jf:
            slim = {k: {kk: vv for kk, vv in v.items() if kk != "stdout"} if isinstance(v, dict) else v
                    for k, v in detail.items()}
            jf.write(json.dumps({"seed": seed, "gen": args.gen, "verdict": verdict, "legs": slim}) + "\n")
        if verdict != "ok" or args.verbose:
            print(f"[{args.gen} {seed}] {verdict}")
            for leg, r in detail.items():
                print(summary_line(leg, r) if isinstance(r, dict) else f"    {leg}: {r}")
            if keep and verdict != "ok":
                (keep / f"{args.gen}_{seed}.kry").write_bytes(src.read_bytes())
        print(f"verdict={verdict} seed={seed}", flush=True) if args.file else None
    if jf:
        jf.close()
    found = sum(n for v, n in counts.items() if v != "ok")
    print("memdiff: " + " ".join(f"{v}={n}" for v, n in counts.items() if n) +
          f" (legs {','.join(legs)}, {len(cases)} cases)")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
