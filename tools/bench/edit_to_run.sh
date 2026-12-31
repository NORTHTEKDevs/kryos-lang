#!/usr/bin/env bash
# Edit-to-run benchmark (docs/benchmarks/edit-to-run.md).
#
# For each fixture in tools/bench/fixtures: cold `check`, cold `run`, then an
# edit (append a comment line) followed by `check` / `run` again. Every
# measurement is REPS runs, serial, and the median wall time is reported in
# ms, plus the median of every stage `KRYOS_TIME_STAGES=1` prints.
#
# Usage: tools/bench/edit_to_run.sh [kryos-binary] [reps]
# Prints a markdown report on stdout. Keep the machine otherwise idle.
set -u

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
KRYOS="${1:-$ROOT/compiler/target/release/kryos}"
REPS="${2:-5}"
export KRYOS_STDLIB_DIR="${KRYOS_STDLIB_DIR:-$ROOT/compiler/stdlib}"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

now_ns() { date +%s%N; }

median() { sort -n | awk '{a[NR]=$1} END {if (NR==0) {print "-"} else if (NR%2) {print a[(NR+1)/2]} else {printf "%.2f\n", (a[NR/2]+a[NR/2+1])/2}}'; }

# measure <label> <cmd> <file> <edit:0|1>: REPS timed runs; writes
# "$WORK/<label>.wall" (ms per run) and "$WORK/<label>.stages" (stage ms).
measure() {
    local label="$1" cmd="$2" file="$3" edit="$4" i t0 t1
    : > "$WORK/$label.wall"
    : > "$WORK/$label.stages"
    for ((i = 0; i < REPS; i++)); do
        if [ "$edit" = 1 ]; then
            printf '// edit %s\n' "$i" >> "$file"
        fi
        t0=$(now_ns)
        if ! KRYOS_TIME_STAGES=1 "$KRYOS" "$cmd" "$file" > /dev/null 2> "$WORK/err"; then
            echo "bench: \`kryos $cmd $file\` failed:" >&2
            cat "$WORK/err" >&2
            exit 1
        fi
        t1=$(now_ns)
        echo $(( (t1 - t0) / 1000000 )) >> "$WORK/$label.wall"
        sed -n 's/^kryos-time: \([a-z_]*\) \([0-9.]*\)ms$/\1 \2/p' "$WORK/err" >> "$WORK/$label.stages"
    done
}

stage_median() { awk -v s="$2" '$1 == s {print $2}' "$WORK/$1.stages" | median; }

echo "# edit-to-run benchmark"
echo
echo "- commit: $(git -C "$ROOT" rev-parse --short HEAD)"
echo "- machine: $(uname -sm), $(nproc 2>/dev/null || echo '?') logical CPUs"
echo "- binary: $KRYOS"
echo "- reps: $REPS (median), serial"
floor=$(for ((i = 0; i < REPS; i++)); do t0=$(now_ns); "$KRYOS" --version > /dev/null; t1=$(now_ns); echo $(( (t1 - t0) / 1000000 )); done | median)
echo "- process floor (\`kryos --version\`, wall ms): $floor"
echo
echo "| fixture | lines | cold check | edit+check | cold run | edit+run |"
echo "|---|---:|---:|---:|---:|---:|"

STAGES="lex parse resolve types ownership capabilities mir verify_own codegen link exec total"
BREAKDOWN=""
for fx in "$ROOT"/tools/bench/fixtures/*.kry; do
    name="$(basename "$fx" .kry)"
    file="$WORK/$name.kry"
    cp "$fx" "$file"
    measure "$name.check" check "$file" 0
    measure "$name.run" run "$file" 0
    measure "$name.echeck" check "$file" 1
    measure "$name.erun" run "$file" 1
    echo "| $name | $(wc -l < "$fx" | tr -d ' ') | $(median < "$WORK/$name.check.wall") | $(median < "$WORK/$name.echeck.wall") | $(median < "$WORK/$name.run.wall") | $(median < "$WORK/$name.erun.wall") |"
    for m in check run; do
        row="| $name $m |"
        for s in $STAGES; do row="$row $(stage_median "$name.$m" "$s") |"; done
        BREAKDOWN="$BREAKDOWN$row"$'\n'
    done
done

echo
echo "In-process stage breakdown of cold \`check\` and \`run\` (median ms; \`resolve\` includes lexing and parsing imported stdlib modules; \`-\` = stage not run; wall time minus \`total\` is process start-up):"
echo
hdr="| fixture |"; sep="|---|"
for s in $STAGES; do hdr="$hdr $s |"; sep="$sep---:|"; done
echo "$hdr"
echo "$sep"
printf '%s' "$BREAKDOWN"
