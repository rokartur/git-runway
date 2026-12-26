# git-airfield

Worktrees and a merge queue for parallel coding agents. `git airfield add` makes a worktree
that shares the disk space of unchanged files with the ones you have. `git airfield submit`
verifies branches in batches, and only passing work reaches `main`.

Up to v0.2.0 this tool was called git-runway and had only the queue. The queue keeps that
name inside: `.runway.toml`, `refs/runway` and the `runway_*` MCP tools are as they were.

## A worktree for 28 MiB, not 327

```sh
git airfield add -b feat/login               # ../repo-feat-login, on a new branch
git airfield add -b fix ../fix origin/main   # the arguments of git worktree add
git airfield remove ../fix
```

A worktree of next.js (37,825 files), median of 5 runs on a Mac Studio (M1 Max, APFS, Git 2.54):

| | `git worktree` | `git airfield` | with a spare from `warm` |
| --- | ---: | ---: | ---: |
| disk space | 327 MiB | 28 MiB | |
| `add` | 4.9 s | 1.2 s | 0.1 s |
| `remove` | 4.3 s | 0.3 s | |

It works on APFS, and on Btrfs and XFS with reflinks. Elsewhere git writes the files as usual.
The result is an ordinary worktree with the files, modes and index that git would make. A file
is a clone of the one in the nearest checkout, and an edit on one side stays there. `remove`
returns while the files are still being deleted in the background.

<details>
<summary><b>Worktree commands</b>: ignored files, a spare, worktrees you have already</summary>

| command | does |
| --- | --- |
| `add`, `new` | a worktree, with the options of `git worktree add`. Without a path: next to the main checkout, or where `adopt` put the others. `--include <path>` clones an ignored file or directory along |
| `include <worktree>` | clone the files that `.worktreeinclude` lists into a worktree that exists |
| `warm <branch>`, `cool` | keep a spare checkout of the branch, which the next `add` takes over; stop that |
| `compact [worktree]` | make a worktree share the files that another checkout has too. `--yes` does it, without it you see how much |
| `adopt --worktrees-dir <dir>` | move the main checkout and its worktrees to `<dir>/main` and `<dir>/<branch>`. `--yes` does it, without it you see the moves |
| `remove` | as `git worktree remove`, but the files are deleted in the background. It refuses when another worktree is inside |
| `list`, `move`, `lock`, `unlock`, `prune`, `repair` | the command of `git worktree` |

**Ignored files.** `.worktreeinclude` in the root of a checkout lists, in the syntax of
`.gitignore`, what a new worktree gets as well: a `.env`, `node_modules/`. Only files that git
ignores in both checkouts are cloned, and none is overwritten. They are there before the
`post-checkout` hook runs. The reply names each one that was left out, and why.

**How `add` works.** Git registers the worktree without files. Whole directories are cloned where
every file fits, single files elsewhere. A clone counts as checked out when the file it comes from
is unchanged by the same times, inode and size that `git status` goes by, and has the size of the
blob. In doubt `git hash-object` reads it. Git writes the rest: files with a filter such as Git
LFS, `ident`, another encoding or CRLF, and all that differ. With a sparse checkout,
`core.autocrlf=true` or `core.eol=crlf` git writes everything. A clone keeps the modification
time of the file it comes from, on macOS also its extended attributes. A failed or interrupted
`add` removes the worktree again.

**`warm`** keeps the spare in `.git/airfield/spare`. The next `add` or `start` moves it into place,
and git writes what differs, up to 1,000 files. A new spare is then made in the background. The
queue also brings the spare up to date after each batch that lands.

**`compact`** and **`adopt`** are for a quiet moment: close the editors, agents and builds in
those worktrees first. `compact` compares the bytes, swaps the files in one step and, on macOS,
puts a file back that a program has open. `adopt` moves everything or nothing, and refuses a
locked worktree, one with a submodule and a place that is taken.

**Claude Code** makes its worktrees this way with these hooks in `.claude/settings.json`:

```json
{
  "hooks": {
    "WorktreeCreate": [{ "hooks": [{ "type": "command", "command": "git airfield hook worktree-create" }] }],
    "WorktreeRemove": [{ "hooks": [{ "type": "command", "command": "git airfield hook worktree-remove" }] }]
  }
}
```

They follow its settings `worktree.baseRef`, `symlinkDirectories` and `sparsePaths`. Claude Code
leaves the worktrees of its subagents behind: `git airfield hook worktree-cleanup` removes those
without changes.

`AIRFIELD_TRACE=1` shows how many files were cloned, from where, and the time of each step.
`AIRFIELD_NO_CLONE=1` leaves all files to git, `AIRFIELD_NO_BULK=1` clones no whole directories,
`AIRFIELD_NO_POOL=1` ignores the spare.

The ideas come from [git-coworktree](https://github.com/dwisiswant0/git-coworktree),
[git-twig](https://github.com/leostera/git-twig) and [sap](https://github.com/rtzll/sap).

</details>

## The merge queue

A Rust reimplementation of the ideas in [git-mq](https://github.com/stefanpenner/git-mq).
Branches are verified in batches on warm worktrees.

![Agents submit branches to a queue in git refs. A batch is replayed onto main and all gates run at once. A pass lands in one ref transaction. A failure starts a parallel culprit search: the prefixes that passed land, the culprit gets a failure card.](docs/flow.svg)

## A failed batch costs 3 gate runs, not 5

![Item 7 of a batch of 8 is bad. A sequential bisect takes 5 gate runs of wall time. git-airfield with 7 jobs verifies all 7 prefixes at once and takes 3.](docs/search.svg)

When a batch fails, up to `jobs` prefixes of the batch are verified at once, each in its
own worktree. When the search ends, items 1 to 6 land. All gates of a run also start
together and the first failure kills the rest: a run costs the slowest gate, not the sum.

## Measured against git-mq

With 100 one-commit branches, git-airfield v0.2.0 drained the queue in **2.16 s**
at batch size 64, compared with **4.79 s** for [git-mq at `f77195b`](https://github.com/stefanpenner/git-mq/tree/f77195b).
With one failing branch out of 16 and a one-second gate, both tools landed 15 changes
and isolated the failure. git-airfield took **3.85 s** and git-mq took **11.75 s**.

![Median queue drain time on a Mac Studio M1 Max. git-airfield took less time in all five scenarios. Exact times follow in the table.](docs/bench.svg)

<details>
<summary><b>Method and numbers</b></summary>

| Branches | Batch size | Failures | git-mq | git-airfield | Speedup |
| -------: | ---------: | -------: | -----: | ---------: | ------: |
| 100 | 4 | 0 | 12.70 s | 8.08 s | 1.57× |
| 100 | 16 | 0 | 7.26 s | 3.79 s | 1.92× |
| 100 | 32 | 0 | 5.89 s | 3.51 s | 1.68× |
| 100 | 64 | 0 | 4.79 s | 2.16 s | 2.22× |
| 16 | 16 | 1 | 11.75 s | 3.85 s | 3.05× |

Times are medians of three paired rounds on a Mac Studio (M1 Max, macOS 27.3,
Apple Git 2.54.0). Speedup is the git-mq median divided by the git-airfield median.
Batch size 4 showed the most variation. git-airfield took 7.99–12.83 s across the three
rounds, while git-mq took 12.33–12.91 s.

Each pair ran [git-mq's benchmark](https://github.com/stefanpenner/git-mq/blob/f77195b/examples/bench.rs)
first, then [bench.sh](bench.sh). Timing starts after submission and includes pushing
each verified batch to a local bare remote. The git-mq harness calls `drain --once --push`
and checks `status` until the queue is empty. git-airfield runs one foreground `drain`.
The 100-branch runs use a file check with no added delay. The failure case adds a
one-second sleep to each gate run.

[Raw results](docs/bench-v0.2.0-macos.txt) · [Earlier macOS and Linux measurements against git-mq `10ecee9`](https://github.com/rokartur/git-airfield/blob/v0.2.0/README.md#measured-against-git-mq)

To run the git-airfield side locally:

```sh
cargo build --release --locked
./bench.sh 4 16 32 64
ITEMS=16 GATE_SECS=1 BAD=1 ./bench.sh 16
```

</details>

## A small surface

One path instead of switches. The worktree commands are counted here too.

|                             | git-mq | git-airfield |
| --------------------------- | -----: | ---------: |
| commands                    |     27 |    21 + 13 |
| command-line flags          |     58 |          8 |
| config keys                 |     62 |         16 |
| Rust lines in `src/`        | 15,901 |      5833 |
| direct crate dependencies   |     11 |         10 |

## Use

Install with [Homebrew](https://github.com/rokartur/homebrew-tap) on macOS or Linux (arm64 and x86_64):

```sh
brew install rokartur/tap/git-airfield
```

Or put the release binary in `~/.local/bin`:

```sh
curl -fsSL https://raw.githubusercontent.com/rokartur/git-airfield/main/install.sh | sh
```

Both keep `git runway` as a second name, for hooks and scripts from v0.2.0. If you have git-runway
from Homebrew, run `brew uninstall git-runway` first: `brew upgrade` does not move you to the new
name. If `git runway --version` still prints 0.2.0 or older, `which -a git-runway` shows the old
copy that comes first in your PATH. From source:
`cargo install --git https://github.com/rokartur/git-airfield`.

```sh
cd your-repo
git airfield init        # writes .runway.toml, installs pre-push and pre-commit hooks
$EDITOR .runway.toml   # set the gates
git airfield doctor
```

```sh
git airfield start fix-login        # {"worktree": ".../.worktrees/slot-1", ...}
cd .worktrees/slot-1
# edit, git commit
git airfield submit --wait          # {"id":"fix-login","state":"landed",...}
```

<details>
<summary><b>For agents</b>: JSON replies, exit codes, failure cards, stacks</summary>

- Every command prints JSON: compact when piped, indented on a terminal. Only `list`, `remove` and
  the other commands of `git worktree` print what git prints.
- `git airfield submit --wait` is one call from "I committed" to the verdict. Exit 0 landed,
  exit 1 did not, exit 2 the command itself failed (`{"error": ...}` on stderr).
- A failure card is at most 2 KB of JSON: the gate, its exit code, the end of its output
  without color codes or progress rewrites, the full log path, the items it was tested on
  top of, and the fix.
- Replies carry `next`: the commands that make sense now.
- No rebase before submit: the queue replays the commits onto `main` in the object store.
- Give a task a goal with `RUNWAY_AGENT=alice git airfield start login --goal "Fix login on mobile"`.
  Both `git airfield status` (under `worktrees`) and `git airfield top` show who started it and why,
  even before submission. Starting the same task again keeps the original owner and goal.
  MCP clients can pass `goal` to `runway_start`.
- A stack: `git airfield start <task> --from <parent>`. A branch that contains another queued
  branch waits for it, lands only its own commits, and survives an amend of its parent.
  `git airfield sync` moves those commits onto the parent's new head, or onto `main`.
- `git airfield claim` without an id takes the oldest failure nobody holds.
- A red `main` pauses the queue with a reason instead of blaming whoever submitted next.
- `git airfield guide` prints the workflow for `AGENTS.md`; `git airfield mcp` serves the same
  commands as MCP tools and sends that guide as the server instructions.
- An agent skill is in [`skills/git-airfield`](skills/git-airfield): how to land a task, read
  the verdict, and add the queue to a repo. Install it with
  `npx skills add rokartur/git-airfield`.

</details>

<details>
<summary><b>Queue commands</b>: all 21, and what replaces the git-mq ones</summary>

| command | does |
| --- | --- |
| `init` | starter config, hooks |
| `start <task> [--from <branch>] [--goal <text>]` | worktree on a new branch, from the pool when one is free; `--from` stacks it on a branch |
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
| `top` | live queue, failures and active worktrees. Select a row with j/k to see details |
| `guide`, `mcp` | agent guide, MCP server |
| `uninstall` | remove the hooks that `init` wrote; config, refs and worktrees stay |

git-mq commands without a command here, and what does their job:

| git-mq | git-airfield |
| --- | --- |
| `failures` | `status` lists the failures, `claim` takes the oldest free one and prints its card. |
| `watch` | `top`. |
| `submit --after`, `--replaces`, `--priority` | A stack is found from the commits, a submit under the same id replaces the earlier one, `--urgent`. |
| `[[gates]] needs` | Gates run together. Steps that need an order are one gate: `run = "make build && make test"`. |
| `queue_sync = "remote"` | `git config runway.remote origin` in the clone, see below. |
| `wt renew` | A lease has no expiry, so a slow task cannot lose its worktree. `status` shows each lease with its age. |
| `wt dag` | `status`: each queued item has `after` (its stack parents) and `blocked_on`. |
| `wt adopt` | `submit` works from any worktree. Only worktrees from `start` are recycled. |

</details>

<details>
<summary><b>Config</b>: gates, impact, fixer, hooks</summary>

`.runway.toml` is read from the main checkout, never from a submitted branch, so a branch
cannot change which commands the queue runs. An unknown key is an error.

```toml
target = "main"
push = "origin"      # push each verified batch; also follows what lands on the remote
batch = 8            # most items verified together
# urgent_window_secs = 300  # optional head start for urgent items
jobs = 4             # worktrees used at once to find a failing item
worktrees = ".agents/worktrees"  # where the task worktrees are; default .worktrees
worktree_cmd = "worktree"        # git subcommand whose `add` makes a task worktree; default git airfield
impact = "tools/affected.sh"
fixer = "claude -p 'Fix the failure described on stdin, commit, run: git airfield submit'"

[hooks]
landed = "notify-send \"$RUNWAY_ITEM landed\""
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

**Priority.** By default, ready `--urgent` items go first. Set `urgent_window_secs = 300`
to let them pass ordinary items submitted less than five minutes earlier. At exactly five
minutes the older item goes first. Zero gives both priorities the same order by submission
time, with branch name breaking ties. Dependencies always take precedence. The window uses
submission times, so restarting the queue leaves the order intact.

**Task worktrees** are made as by `git airfield add`, or by `git <worktree_cmd> add --detach
--force <path> <commit>`, in `worktrees`, a path below the main checkout. They get what
`.worktreeinclude` lists. The worktrees a gate runs in do not, so a gate sees only what is
committed. Change `worktrees` when `git airfield status` lists no worktree: a task that has
one stays at the old path.

**Gates** of one run start together on the same tree, and the first that fails stops the
others. Steps that need an order go in one gate: `run = "make build && make test"`.
A retry needs a reason: `retries` without `retry_exit` or `retry_output` is a config
error, and a timeout is never retried. A gate that knows what failed writes it to the file
`$RUNWAY_FAILED`, one target or file per line: the card lists it, and the culprit search
tests the first item that touches it before it halves the batch.

**impact** gets the batch's changed files on stdin, one per line, and prints affected
targets, one per line. Gates read them from `$RUNWAY_TARGETS`; a gate that uses that
variable is skipped when the list is empty. `git airfield impact` shows the result for the
current branch without running a gate.

**Bazel.** In a Bazel workspace `git airfield init` writes this setup by itself: an `impact`
script around `bazel query "kind(rule, rdeps(//..., set(<changed files>)))"` and one gate,
`bazel test $RUNWAY_TARGETS`. A changed build file, a deleted file, a file name Bazel could
misread or a failed query selects `//...`: the list can be too long, never too short.
`the_bazel_starter_builds_only_what_a_change_affects` in `tests/e2e.rs` runs it against
a real Bazel.

**fixer** runs in the failed item's worktree with the failure as JSON on stdin, for the
first 3 attempts of an item. **hooks** run in the main checkout with `$RUNWAY_ITEM` set and
the event as JSON on stdin.

</details>

<details>
<summary><b>One queue for several clones</b></summary>

![Clones push requests to refs/runway/in on the runner. Its post-receive hook takes each request once and starts the drain. The status and wait commands fetch the refs of the runner.](docs/remote.svg)

The repository that runs the gates is the runner:
`git airfield init` there installs a `post-receive` hook. A clone that sets
`git config runway.remote origin` runs no drain of its own. Its `submit`, `cancel`, `retry`
and `claim` push a request to the runner, and `status` and `wait` read the runner's refs.
Worktree leases stay local to each clone.

</details>

<details>
<summary><b>State in git refs</b>: no state file, nothing to repair after a kill</summary>

![One git update-ref transaction moves main and green and deletes the queue refs of the landed items, or changes nothing.](docs/refs.svg)

Queue, failures, claims, worktree leases, the drain lock and the event log all live under
`refs/runway/*`. There is no `state.json`, no state lock and no reconcile step: a drain
killed with `SIGKILL` leaves nothing to repair (`tests/e2e.rs`,
`a_killed_drain_leaves_nothing_to_repair`).

```
refs/runway/q/<id>        queued item; the commit keeps its head reachable
refs/runway/failed/<id>   item plus failure card
refs/runway/claim/<id>    who is fixing it
refs/runway/wt/<slot>     worktree lease, with the branch it is stacked on
refs/runway/kept/<task>   work that `release --force` took out of a worktree
refs/runway/in/<id>       request pushed by a clone, taken once by the runner
refs/runway/drain         drain lock (pid)
refs/runway/paused        reason the queue is stopped
refs/runway/green         last target sha that passed the gates
refs/runway/log           event chain, one commit per batch
```

A drain cycle: read all refs in one `for-each-ref`, plan a batch (priority and submission
time, a stack's parent before its child), replay each item's own commits onto the previous
one with `git merge-tree`, and run the gates on the last tip. If they pass, land. If they
fail, search for the first failing prefix, land the prefixes that passed, and move the
culprit to `failed`. An item whose commits are already on the target by patch id is
dropped as landed, so a retry after a crash lands nothing twice.

</details>

<details>
<summary><b>Verified</b>: TLA+ models, Lean proofs, an exhaustive search test</summary>

`formal/Runway.tla` is the TLA+ model of the queue protocol: submit, cancel, retry, claim,
pause, commits that land on the remote from outside, and two drains of which one can be
killed at any step. `formal/Stack.tla` models a stack of three branches, `formal/Lease.tla`
the worktree pool. `formal/check.sh` runs TLC on them and Lean on the proofs:

| config | checks | distinct states |
| --- | --- | ---: |
| `Runway.cfg` | safety, with a push remote | 9,807,171 |
| `RunwayLocal.cfg` | safety, local only | 4,109,028 |
| `RunwayLive.cfg` | liveness: the queue never sits unpaused with work and no drain | 61,336 |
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

`formal/lean/Runway.lean` has 26 Lean 4 theorems, without Mathlib and without `sorry`, about
a Lean model of the search, the drain loop and the card cut. For every batch size, every
number of jobs and every gate, a flaky one included: the search ends within
log base `jobs + 1` rounds on a prefix that passed with the item that failed right on top
of it (`search_finds`, `culprit_sound`); a right guess from `$RUNWAY_FAILED` ends it in the
round that tests it (`right_guess`); every item ends up landed or failed exactly once
(`drain_conserves`); what lands was verified as it lands (`drain_keeps_target_green`);
when items pass or fail on their own, exactly the good ones land
(`drain_sound_and_complete`); a cut card tail fits its byte limit (`keepEnd_bounded`).

The culprit search is also checked exhaustively in Rust: `search.rs` runs every
combination of bad items and one clashing pair for batches up to 6 with 1 to 4 jobs, and
asserts that the target stays green, that no item is lost or duplicated, and that the
culprit is next to a prefix that passed.

</details>

<details>
<summary><b>Limits</b></summary>

- Unix only (process groups, `sh`, `kill`). Needs git 2.38 or newer.
- A drain lock whose pid was reused by another process looks live until that process ends.
- A gate still running when its drain is killed keeps running in the verify worktree.
- A worktree lease never expires: after an agent dies, `git airfield release <task>` frees it.
- TLC covers 2 items, 2 versions per item, 1 agent and 2 drains; a stack of 3; 3 tasks on
  2 worktrees. Larger bounds are not checked. The Lean proofs are about a model of the
  search and the drain loop written in Lean, not about the Rust source.
- The remote queue trusts everyone who can push to the runner: a request names its own
  author.

</details>
