#!/usr/bin/env bash
# DELIBERATE BUGS. NEVER MERGE THIS BRANCH.
# Runs one whole test binary in release and records one row:
#   <bug> <binary> <passed|caught|timeout|build-error> <seconds>
# A timeout or a build error is never counted as a caught bug.
# usage: run_binary.sh <bug> <package> <test-binary> <out.tsv> [test-harness args...]
set -uo pipefail
bug=$1 package=$2 binary=$3 out=$4
shift 4
mkdir -p results
log="results/$bug-$binary.log"
start=$(date +%s)
timeout 3600 cargo test --locked --release -p "$package" --test "$binary" -- "$@" > "$log" 2>&1
code=$?
seconds=$(( $(date +%s) - start ))
if [ "$code" -eq 0 ]; then
  result=passed
elif [ "$code" -eq 124 ]; then
  result=timeout
elif grep -q "test result: FAILED" "$log"; then
  result=caught
else
  result=build-error
fi
printf '%s\t%s\t%s\t%s\n' "$bug" "$binary" "$result" "$seconds" | tee -a "$out"
