"""Check `kryos check --verify-json` output against expected status counts.

usage: smt_verify_rows.py OUT.json proved=4,refuted=1,unknown=0
Any status not named must have count 0. A refuted row must carry a
counterexample object; every other row must not.
"""
import json
import sys


def main() -> int:
    path, spec = sys.argv[1], sys.argv[2]
    rows = json.load(open(path, encoding="utf-8"))
    want = {"proved": 0, "refuted": 0, "unknown": 0}
    for part in spec.split(","):
        name, n = part.split("=")
        want[name] = int(n)
    got = {"proved": 0, "refuted": 0, "unknown": 0}
    for r in rows:
        for key in ("function", "kind", "contract", "file", "line", "status", "counterexample", "reason"):
            if key not in r:
                print(f"row missing {key}: {r}")
                return 1
        got[r["status"]] = got.get(r["status"], 0) + 1
        has_cex = isinstance(r["counterexample"], dict)
        if has_cex != (r["status"] == "refuted"):
            print(f"counterexample/status mismatch: {r}")
            return 1
    if got != want:
        print(f"counts {got} want {want}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
