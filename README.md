# git-lane

A local merge queue for parallel coding agents. Branches are verified in batches on
warm worktrees, and only passing work reaches `main`. A Rust reimplementation of the
ideas in [git-mq](https://github.com/stefanpenner/git-mq), with four changes:

1. **One state, in git refs.** Queue, failures, claims, worktree leases, the drain lock and
   the event log all live under `refs/lane/*`. Landing is one `git update-ref` transaction
   that moves `main` and dequeues the landed items, or does neither. There is no
   `state.json`, no state lock and no reconcile step: a drain killed with `SIGKILL` leaves
   nothing to repair (`tests/e2e.rs`, `a_killed_drain_leaves_nothing_to_repair`).
2. **Parallel culprit search.** When a batch fails, up to `jobs` prefixes of the batch are
   verified at once, each in its own worktree. One bad item in a batch of 8 costs 3 gate
   durations of wall time with 7 jobs, where a sequential bisect costs 5.
3. **Gates that do not wait for each other.** All gates of a run start together and the
   first failure kills the rest: a run costs the slowest gate, not the sum.
4. **A small surface.** One path instead of switches.

|                             | git-mq | git-lane |
| --------------------------- | -----: | -------: |
| commands                    |     27 |       21 |
| command-line flags          |     58 |        4 |
| config keys                 |     62 |       16 |
| Rust lines in `src/`        | 15,901 |    3,617 |
| direct crate dependencies   |     11 |        7 |

## Measured against git-mq

Same machine (Mac Studio, M1 Max), same session, git-mq at `10ecee9`. The workload is the
one from git-mq's `examples/bench.rs`: 100 branches of one commit, every verified batch
pushed to a bare remote. Drain time per item, median of three interleaved rounds, on
macOS 27 and in an Alpine Linux container (tmpfs) on the same machine:

| batch | git-mq, macOS | git-lane, macOS | git-mq, Linux | git-lane, Linux |
| ----: | ------------: | --------------: | ------------: | --------------: |
|     4 |        125 ms |           82 ms |         21 ms |           14 ms |
|    16 |         68 ms |           39 ms |         11 ms |            5 ms |
|    32 |         59 ms |           32 ms |         10 ms |            4 ms |
|    64 |         47 ms |           22 ms |          8 ms |            3 ms |

With a 1 s gate, 16 items and one of them bad, the queue is empty after 11.9 s with git-mq
and after 4.0 s with git-lane (Linux: 9.6 s and 4.2 s): the prefixes that find the culprit
run at the same time.

Part of the macOS gap is one lookup: `/usr/bin/git` there is an `xcrun` shim that adds about
6 ms to every call, and a drain makes about 28 calls per batch. git-lane asks
`git --exec-path` once and calls the binary it names.

```sh
cargo build --release
./bench.sh 4 16 32 64                      # the table
ITEMS=16 GATE_SECS=1 BAD=1 ./bench.sh 16   # the bad item
```

## For agents

- Every command prints JSON: compact when piped, indented on a terminal.
- `git lane submit --wait` is one call from "I committed" to the verdict. Exit 0 landed,
  exit 1 did not, exit 2 the command itself failed (`{"error": ...}` on stderr).
- A failure card is at most 2 KB of JSON: the gate, its exit code, the end of its output
  without color codes or progress rewrites, the full log path, the items it was tested on
  top of, and the fix.
- Replies carry `next`: the commands that make sense now.
- No rebase before submit: the queue replays the commits onto `main` in the object store.
- A stack: `git lane start <task> --from <parent>`. A branch that contains another queued
  branch waits for it, lands only its own commits, and survives an amend of its parent.
  `git lane sync` moves those commits onto the parent's new head, or onto `main`.
- `git lane claim` without an id takes the oldest failure nobody holds.
- A red `main` pauses the queue with a reason instead of blaming whoever submitted next.
- `git lane guide` prints the workflow for `AGENTS.md`; `git lane mcp` serves the same
  commands as MCP tools and sends that guide as the server instructions.

## Use

```sh
cargo install --path .
cd your-repo
git lane init        # writes .lane.toml, installs pre-push and pre-commit hooks
$EDITOR .lane.toml   # set the gates
git lane doctor
```

```sh
git lane start fix-login        # {"worktree": ".../.worktrees/slot-1", ...}
cd .worktrees/slot-1
# edit, git commit
git lane submit --wait          # {"id":"fix-login","state":"landed",...}
```

| command | does |
| --- | --- |
| `init` | starter config, hooks |
| `start <task> [--from <branch>]` | worktree on a new branch, from the pool when one is free; `--from` stacks it on a branch |
| `sync` | rebase this branch's own commits onto its stack parent, or onto the target |
| `submit [--urgent] [--wait]` | queue the current branch; the drain starts by itself |
| `wait [id]` | block until the verdict |
| `status [id]` | queue, failures, next actions; with an id the full failure card |
| `claim [id]` | take a failure for 30 minutes, print its card and worktree; no id: the oldest free one |
| `retry <id>` | queue a failed item again unchanged: for a flaky gate |
| `fix <id>` | start the configured fixer on a failed item now |
| `cancel <id>` | drop an item |
| `impact [branch]` | what the queue would run for this branch: changed files, targets, gates; with a branch, what the two share |
| `release <task> [--force]` | return a worktree to the pool; refuses to drop unlanded work |
| `pause [reason]`, `resume` | stop and continue landing |
| `drain` | run the queue in the foreground |
| `stats` | landed, failed, gate runs, queue overhead |
| `doctor` | git version, config, hooks, remote |
| `top` | the queue for a person: live, with keys to claim, retry, fix, cancel and pause |
| `guide`, `mcp` | agent guide, MCP server |
| `uninstall` | remove the hooks that `init` wrote; config, refs and worktrees stay |

git-mq commands without a command here, and what does their job:

| git-mq | git-lane |
| --- | --- |
| `failures` | `status` lists the failures, `claim` takes the oldest free one and prints its card. |
| `watch` | `top`. |
| `submit --after`, `--replaces`, `--priority` | A stack is found from the commits, a submit under the same id replaces the earlier one, `--urgent`. |
| `[[gates]] needs` | Gates run together. Steps that need an order are one gate: `run = "make build && make test"`. |
| `queue_sync = "remote"` | `git config lane.remote origin` in the clone, see below. |
| `wt renew` | A lease has no expiry, so a slow task cannot lose its worktree. `status` shows each lease with its age. |
| `wt dag` | `status`: each queued item has `after` (its stack parents) and `blocked_on`. |
| `wt adopt` | `submit` works from any worktree. Only worktrees from `start` are recycled. |

## Config

`.lane.toml` is read from the main checkout, never from a submitted branch, so a branch
cannot change which commands the queue runs. An unknown key is an error.

```toml
target = "main"
push = "origin"      # push each verified batch; also follows what lands on the remote
batch = 8            # most items verified together
jobs = 4             # worktrees used at once to find a failing item
impact = "tools/affected.sh"
fixer = "claude -p 'Fix the failure described on stdin, commit, run: git lane submit'"

[hooks]
landed = "notify-send \"$LANE_ITEM landed\""
failed = "cat >> failures.jsonl"

[[gate]]
name = "test"
run = "cargo test"
paths = ["src/**", "Cargo.*"]   # run only when a changed file matches
timeout = 600                   # seconds; the gate's whole process group is killed
retries = 2                     # run again, only for a failure listed in the next two keys
retry_exit = [75]               # exit codes that mean "not this change"
retry_output = ["connection reset"]
```

**Gates** of one run start together on the same tree, and the first that fails stops the
others. Steps that need an order go in one gate: `run = "make build && make test"`.
A retry needs a reason: `retries` without `retry_exit` or `retry_output` is a config
error, and a timeout is never retried. A gate that knows what failed writes it to the file
`$LANE_FAILED`, one target or file per line: the card lists it, and the culprit search
tests the first item that touches it before it halves the batch.

**impact** gets the batch's changed files on stdin, one per line, and prints affected
targets, one per line. Gates read them from `$LANE_TARGETS`; a gate that uses that
variable is skipped when the list is empty. `git lane impact` shows the result for the
current branch without running a gate.

**Bazel.** In a Bazel workspace `git lane init` writes this setup by itself: an `impact`
script around `bazel query "kind(rule, rdeps(//..., set(<changed files>)))"` and one gate,
`bazel test $LANE_TARGETS`. A changed build file, a deleted file, a file name Bazel could
misread or a failed query selects `//...`: the list can be too long, never too short.
`the_bazel_starter_builds_only_what_a_change_affects` in `tests/e2e.rs` runs it against
a real Bazel.

**One queue for several clones.** The repository that runs the gates is the runner:
`git lane init` there installs a `post-receive` hook. A clone that sets
`git config lane.remote origin` runs no drain of its own. Its `submit`, `cancel`, `retry`
and `claim` push a request to the runner, and `status` and `wait` read the runner's refs.
Worktree leases stay local to each clone.

**fixer** runs in the failed item's worktree with the failure as JSON on stdin, for the
first 3 attempts of an item. **hooks** run in the main checkout with `$LANE_ITEM` set and
the event as JSON on stdin.

## How it works

```
refs/lane/q/<id>        queued item; the commit keeps its head reachable
refs/lane/failed/<id>   item plus failure card
refs/lane/claim/<id>    who is fixing it
refs/lane/wt/<slot>     worktree lease, with the branch it is stacked on
refs/lane/kept/<task>   work that `release --force` took out of a worktree
refs/lane/in/<id>       request pushed by a clone, taken once by the runner
refs/lane/drain         drain lock (pid)
refs/lane/paused        reason the queue is stopped
refs/lane/green         last target sha that passed the gates
refs/lane/log           event chain, one commit per batch
```

A drain cycle: read all refs in one `for-each-ref`, plan a batch (urgent first, then
oldest, a stack's parent before its child), replay each item's own commits onto the previous
one with `git merge-tree`, and run the gates on the last tip. If they pass, land. If they
fail, search for the first failing prefix, land the prefixes that passed, and move the
culprit to `failed`. An item whose commits are already on the target by patch id is
dropped as landed, so a retry after a crash lands nothing twice.

## Verified

`formal/Lane.tla` is the TLA+ model of the queue protocol: submit, cancel, retry, claim,
pause, commits that land on the remote from outside, and two drains of which one can be
killed at any step. `formal/Stack.tla` models a stack of three branches, `formal/Lease.tla`
the worktree pool. `formal/check.sh` runs TLC on them and Lean on the proofs:

| config | checks | distinct states |
| --- | --- | ---: |
| `Lane.cfg` | safety, with a push remote | 9,807,171 |
| `LaneLocal.cfg` | safety, local only | 4,109,028 |
| `LaneLive.cfg` | liveness: the queue never sits unpaused with work and no drain | 61,336 |
| `Stack.cfg` | an item never lands without what it was stacked on | 1,183 |
| `Lease.cfg` | one task per worktree, cleaning deletes no unlanded commit | 59,157 |

The safety invariants: only work that passed the gates is on the target or the remote,
an item is blamed only for its own work, no submitted version is lost, cancelled or
replaced work never lands, an item is never queued and failed at once, a claim exists
only on a failure, and only the lock holder drains.

Each of the seven mutant configs removes one guard that the code has, and TLC must
report the violation: without the ref check before `git push`, cancelled work is pushed;
without the failure check in `claim`, a claim outlives its failure; without the second
look at the queue before a drain exits, an item waits forever; without the hold on a
stacked item, or without `cancel` taking the stack, a child lands without its parent;
without the create-only write of a lease, two tasks get one worktree; without the check
before a worktree is cleaned, a commit made after the landing is deleted. The first two guards have
the same mutant as a Rust test (`a_cancel_during_verification_never_reaches_the_remote`,
`a_claim_on_a_failure_that_is_gone_meanwhile_takes_nothing`).

`formal/lean/Lane.lean` has 26 Lean 4 theorems, without Mathlib and without `sorry`, about
a Lean model of the search, the drain loop and the card cut. For every batch size, every
number of jobs and every gate, a flaky one included: the search ends within
log base `jobs + 1` rounds on a prefix that passed with the item that failed right on top
of it (`search_finds`, `culprit_sound`); a right guess from `$LANE_FAILED` ends it in the
round that tests it (`right_guess`); every item ends up landed or failed exactly once
(`drain_conserves`); what lands was verified as it lands (`drain_keeps_target_green`);
when items pass or fail on their own, exactly the good ones land
(`drain_sound_and_complete`); a cut card tail fits its byte limit (`keepEnd_bounded`).

The culprit search is also checked exhaustively in Rust: `search.rs` runs every
combination of bad items and one clashing pair for batches up to 6 with 1 to 4 jobs, and
asserts that the target stays green, that no item is lost or duplicated, and that the
culprit is next to a prefix that passed.

## Limits

- Unix only (process groups, `sh`, `kill`). Needs git 2.38 or newer.
- A drain lock whose pid was reused by another process looks live until that process ends.
- A gate still running when its drain is killed keeps running in the verify worktree.
- A worktree lease never expires: after an agent dies, `git lane release <task>` frees it.
- TLC covers 2 items, 2 versions per item, 1 agent and 2 drains; a stack of 3; 3 tasks on
  2 worktrees. Larger bounds are not checked. The Lean proofs are about a model of the
  search and the drain loop written in Lean, not about the Rust source.
- The remote queue trusts everyone who can push to the runner: a request names its own
  author.
- `.github/workflows/ci.yml` has not run yet: this repository has no remote. The same
  commands pass on macOS 27 (arm64) and in an Alpine Linux container (aarch64).
