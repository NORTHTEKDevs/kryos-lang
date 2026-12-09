#!/usr/bin/env python3
"""Attribute a red ownership-matrix row to its consumers.

python tools/ownership_matrix/isolate.py <row> [JIT|CL|LL]
Builds one program per consumer unit of <row> (`// consumer: <name>` markers from gen.py: the
body's prolog + that unit + the closing unit), runs it with KRYOS_MEMSTATS at 200 and 400
iterations and once with KRYOS_FREE_DIAG, and prints per unit: live (arr, str) counts at both
iteration counts and LEAK / DOUBLE-FREE / PANIC. Uses KRYOS_BIN or compiler/target/release/kryos.
"""
import os
import re
import subprocess
import sys
import tempfile

here = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, here)
import gen  # noqa: E402

root = os.path.dirname(os.path.dirname(here))
K = os.environ.get("KRYOS_BIN") or os.path.join(root, "compiler", "target", "release", "kryos.exe")
if not os.path.exists(K):
    K = os.path.join(root, "compiler", "target", "release", "kryos")
os.environ.setdefault("KRYOS_STDLIB_DIR", os.path.join(root, "compiler", "stdlib"))
os.environ["NO_COLOR"] = "1"


def split(src):
    lines = src.split("\n")
    start = next(i for i, l in enumerate(lines) if l.startswith("fn body("))
    end = next(i for i in range(start + 1, len(lines)) if l_is(lines[i], "fn main"))
    head, body, tail = lines[:start + 1], lines[start + 1:end - 1], lines[end - 1:]
    units, cur, name = [], [], None
    for l in body:
        m = re.match(r"\s*// consumer: (\w+)", l)
        if m:
            units.append((name, cur))
            name, cur = m.group(1), []
        else:
            cur.append(l)
    units.append((name, cur))
    prolog = units[0][1]
    closing = units[-1][1]
    return head, prolog, units[1:-1], closing, tail


def l_is(line, prefix):
    return line.startswith(prefix)


def run(exe_args, env_extra):
    env = dict(os.environ, **env_extra)
    r = subprocess.run(exe_args, capture_output=True, text=True, env=env, timeout=120)
    return r.stdout, r.stderr


def live(err):
    m = [l for l in err.split("\n") if l.startswith("[memstats] arr_new=")]
    if not m:
        return None
    d = dict(re.findall(r"(\w+)=(\d+)", m[-1]))
    return int(d["arr_new"]) - int(d["arr_dealloc"]), int(d["str_new"]) - int(d["str_dealloc"])


def main():
    row = sys.argv[1]
    leg = sys.argv[2] if len(sys.argv) > 2 else "JIT"
    prod, shape = row.split("-", 1)
    head, prolog, units, closing, tail = split(gen.program(prod, shape))
    work = tempfile.mkdtemp(prefix="omiso_")
    for name, unit in units:
        src = "\n".join(head + prolog + unit + closing + tail)
        f = os.path.join(work, f"{name}.kry")
        open(f, "w", newline="\n").write(src)
        if leg == "JIT":
            cmd = [K, "run", f]
        else:
            exe = os.path.join(work, f"{name}.{leg}.exe")
            b = [K, "build"] + (["--release"] if leg == "LL" else []) + [f, "-o", exe]
            if subprocess.run(b, capture_output=True, cwd=work).returncode != 0:
                print(f"{name:15} BUILD FAILED")
                continue
            cmd = [exe]
        o2, e2 = run(cmd + ["200"], {"KRYOS_MEMSTATS": "1"})
        _, e4 = run(cmd + ["400"], {"KRYOS_MEMSTATS": "1"})
        _, ed = run(cmd + ["200"], {"KRYOS_FREE_DIAG": "1"})
        l2, l4 = live(e2), live(e4)
        flags = []
        if "panic" in (o2 + e2):
            flags.append("PANIC")
        if l2 is None or l4 is None:
            flags.append("NOMEMSTATS")
        elif l2 != l4:
            flags.append("LEAK")
        if "KRYOS-FREE-DIAG" in ed:
            flags.append("DOUBLE-FREE")
        print(f"{name:15} live@200={l2} live@400={l4} {' '.join(flags)}")


if __name__ == "__main__":
    main()
