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
(`kryos build --release`, LLVM AOT), wasm (Task 3).

Verdicts, worst first (a case gets the first that applies):
  gen-broken        the generated program does not type-check (generator bug)
  harness-error     the driver itself could not run a leg
  build-failed      a leg could not build a program that type-checks
  nostats           a leg exited without printing its stats lines
  overfree          a negative live count or a FREE_DIAG over-free report
  stdout-divergent  stdout or exit code differ between legs
  leak-divergent    live counts differ between legs
  leak-uniform      every leg agrees, but something is alive at exit
  ok

Exit code: 0 no finding, 1 any finding, 2 usage error.

Usage:
  python run_memdiff.py --gen fuzz --seeds 1-40
  python run_memdiff.py --file prog.kry --legs jit,ll -v
"""
import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
GENS = {"fuzz": HERE / "gen_fuzz.py", "grammar": HERE / "gen_grammar.py"}
KRYOS = REPO / "compiler" / "target" / "release" / "kryos.exe"
if not KRYOS.exists():
    KRYOS = REPO / "compiler" / "target" / "release" / "kryos"
ALL_LEGS = ["jit", "cl", "ll"]
KINDS = ["arr", "str", "arc", "box", "raw"]
RUN_TIMEOUT = 60
BUILD_TIMEOUT = 300
OVERFREE_RE = re.compile(r"DOUBLE-FREE|double free|AFTER-FREE", re.IGNORECASE)
MS_RE = re.compile(
    r"^\[memstats\] arr_new=(\d+) arr_freeCALL=\d+ arr_dealloc=(\d+).*"
    r"str_new=(\d+) str_freeCALL=\d+ str_dealloc=(\d+)", re.M)
AS_RE = re.compile(r"^\[alloc-stats\] (arc|box|raw) allocs=\d+ frees=\d+ live=(-?\d+)", re.M)
STATS_LINE = re.compile(r"^\[(memstats|alloc-stats)\]")
VERDICT_ORDER = ["gen-broken", "harness-error", "build-failed", "nostats", "overfree",
                 "stdout-divergent", "leak-divergent", "leak-uniform", "ok"]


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
    rc, out, err = run([str(KRYOS), "build", *flags, str(src), "-o", str(exe)],
                       env, BUILD_TIMEOUT, work)
    if rc != 0 or not exe.exists():
        return None, f"build rc={rc}: {(out + err).strip()[-400:]}"
    return [str(exe)], None


def run_leg(leg, src, work):
    env = base_env()
    argv, note = leg_command(leg, src, work, env)
    if argv is None:
        return {"status": "build-failed", "note": note}
    menv = dict(env, KRYOS_MEMSTATS="1", KRYOS_ALLOC_STATS="1")
    rc, out, err = run(argv, menv, RUN_TIMEOUT, work)
    if os.environ.get("MEMDIFF_TEST_STRIP_STATS") == leg:  # self-test knob only
        err = "\n".join(l for l in err.splitlines() if not STATS_LINE.match(l))
    denv = dict(env, KRYOS_FREE_DIAG="1", KRYOS_FREE_DIAG_MAX="50")
    _, dout, derr = run(argv, denv, RUN_TIMEOUT, work)
    overfree = len(OVERFREE_RE.findall(dout + derr))
    live = parse_live(err)
    stdout = "\n".join(l for l in out.replace("\r", "").splitlines() if not STATS_LINE.match(l))
    return {"status": "ran", "rc": rc, "stdout": stdout,
            "stdout_sha": hashlib.sha256(stdout.encode()).hexdigest()[:12],
            "live": live, "overfree": overfree}


def classify(legs):
    res = list(legs.values())
    if any(r["status"] == "harness-error" for r in res):
        return "harness-error"
    if any(r["status"] == "build-failed" for r in res):
        return "build-failed"
    if any(r["live"] is None or r["rc"] == "timeout" for r in res):
        return "nostats"
    if any(r["overfree"] or any(v < 0 for v in r["live"].values()) for r in res):
        return "overfree"
    if len({(r["rc"], r["stdout_sha"]) for r in res}) > 1:
        return "stdout-divergent"
    lives = {tuple(r["live"][k] for k in KINDS) for r in res}
    if len(lives) > 1:
        return "leak-divergent"
    if any(lives.pop()):
        return "leak-uniform"
    return "ok"


def check_compiles(src, work):
    rc, out, err = run([str(KRYOS), "check", str(src)], base_env(), BUILD_TIMEOUT, work)
    return rc == 0, (out + err).strip()[-400:]


def one_case(src, legs, work):
    ok, note = check_compiles(src, work)
    if not ok:
        return "gen-broken", {"check": note}
    results = {}
    for leg in legs:
        try:
            results[leg] = run_leg(leg, src, work)
        except Exception as e:  # noqa: BLE001 - reported, never swallowed
            results[leg] = {"status": "harness-error", "note": repr(e)}
    return classify(results), results


def summary_line(leg, r):
    if r["status"] != "ran":
        return f"    {leg}: {r['status']} {r.get('note', '')[:200]}"
    return f"    {leg}: rc={r['rc']} out={r['stdout_sha']} live={r['live']} overfree={r['overfree']}"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    src_g = ap.add_mutually_exclusive_group(required=True)
    src_g.add_argument("--seeds")
    src_g.add_argument("--file")
    ap.add_argument("--gen", choices=sorted(GENS), default="fuzz")
    ap.add_argument("--legs", default=",".join(ALL_LEGS))
    ap.add_argument("--jsonl")
    ap.add_argument("--keep-dir")
    ap.add_argument("-v", "--verbose", action="store_true")
    args = ap.parse_args()
    legs = [l.strip() for l in args.legs.split(",") if l.strip()]
    unknown = [l for l in legs if l not in ALL_LEGS]
    if unknown or not legs:
        print(f"unknown leg(s): {unknown}; known: {ALL_LEGS}", file=sys.stderr)
        return 2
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
            g = subprocess.run([sys.executable, str(GENS[args.gen]), "--seed", str(seed), "-o", str(p)],
                               capture_output=True, text=True, timeout=60)
            if g.returncode != 0:
                p.write_text("", encoding="utf-8")
            cases.append((seed, p))
    counts = {v: 0 for v in VERDICT_ORDER}
    jf = open(args.jsonl, "a", encoding="utf-8") if args.jsonl else None
    for seed, src in cases:
        verdict, detail = one_case(src, legs, work)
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
