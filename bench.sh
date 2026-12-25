#!/bin/sh
# Drain time per item on the workload of git-mq's examples/bench.rs: one commit per branch,
# a gate that fails on a BAD_* file, every verified batch pushed to a bare remote.
# Usage: cargo build --release && ./bench.sh [batch sizes, default 4 16 32 64]
# Env: ITEMS=100, GATE_SECS=0 (sleep per gate run), BAD=0 (last items that fail), JOBS=4.
set -eu
bin=$(cd "$(dirname "$0")" && pwd)/target/release/git-airfield
items=${ITEMS:-100} gate_secs=${GATE_SECS:-0} bad=${BAD:-0} jobs=${JOBS:-4}
gate='set -- BAD_*; test ! -e $1'
[ "$gate_secs" = 0 ] || gate="sleep $gate_secs && $gate"

for batch in ${*:-4 16 32 64}; do
  dir=$(mktemp -d)
  git init -q --bare -b main "$dir/origin.git"
  git clone -q "$dir/origin.git" "$dir/repo" 2> /dev/null
  cd "$dir/repo"
  git config user.name bench
  git config user.email bench@localhost
  printf "push = 'origin'\nbatch = %s\njobs = %s\n[[gate]]\nname = 'bench'\nrun = '%s'\n" "$batch" "$jobs" "$gate" > .runway.toml
  git add .runway.toml
  git commit -qm init
  git push -q -u origin main
  "$bin" pause > /dev/null
  i=0
  while [ "$i" -lt "$items" ]; do
    i=$((i + 1))
    git checkout -q -b "b$i" main
    file="f$i"
    [ "$i" -le $((items - bad)) ] || file="BAD_$i"
    echo "$i" > "$file"
    git add "$file"
    git commit -qm "b$i"
    "$bin" submit > /dev/null
  done
  git checkout -q main
  # Not `resume`: it starts a background drain, and the drain timed here runs in the foreground.
  git update-ref -d refs/runway/paused
  secs=$({ /usr/bin/time -p "$bin" drain > /dev/null; } 2>&1 | awk '/^real/ { print $2 }')
  landed=$(($(git rev-list --count origin/main) - 1))
  failed=$(git for-each-ref refs/runway/failed | wc -l)
  jq -cn --argjson batch "$batch" --argjson items "$items" --argjson landed "$landed" --argjson failed "$failed" --argjson secs "$secs" \
    '{batch: $batch, items: $items, landed: $landed, failed: $failed, drain_s: $secs, ms_per_item: ($secs * 1000 / $items | round)}'
  cd /
  rm -rf "$dir"
done
