#!/usr/bin/env bash
# Differential check of capability rows against the capability checker.
#   tools/loop/cap_row_diff.sh [OUT_DIR]        full corpus (examples, stdlib,
#                                               tests/zero_holes, self-host)
#   tools/loop/cap_row_diff.sh --self-test      classifier + two-file fixture
# Exit 1 on any row-narrower mismatch or a self-test failure.
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 2
K="${KRYOS:-compiler/target/release/kryos.exe}"
[ -x "$K" ] || K="compiler/target/release/kryos"
PY="${PYTHON:-python}"

if [ "${1:-}" = "--self-test" ]; then
    "$PY" tools/loop/cap_row_diff.py --self-test || exit 1
    got="$("$PY" tools/loop/cap_row_diff.py "$K" tests/cap_row_diff/a_reader.kry tests/cap_row_diff/b_writer.kry | head -n 3)"
    want="$(tr -d '\r' < tests/cap_row_diff/EXPECTED.txt)"
    if [ "$(printf '%s' "$got" | tr -d '\r')" != "$want" ]; then
        echo "cap_row_diff fixture FAIL"
        printf 'want:\n%s\ngot:\n%s\n' "$want" "$got"
        exit 1
    fi
    echo "cap_row_diff fixture PASS"
    exit 0
fi

OUT="${1:-$ROOT/.scratch-cap-row-diff}"
"$PY" tools/loop/cap_row_diff.py "$K" --out "$OUT" \
    examples stdlib tests/zero_holes compiler/self-host/main.kry
