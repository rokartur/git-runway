## Landing work with git-lane

The target branch (`main` unless `.lane.toml` says otherwise) moves only through the queue. Do not commit on it, merge into it or push it.

1. `git lane start <task>` prints a worktree path. Work and commit only there.
2. `git lane submit --wait` queues your branch and blocks until the verdict.
   Exit 0: it landed and the worktree went back to the pool. You are done.
   Exit 1: read `state` in the JSON.
   - `failed`: `card` says which gate failed, the end of its output, the full log path
     and the fix. Commit a fix on the same branch and run `git lane submit --wait` again.
     Only when the failure is not from your change (a flaky gate): `git lane retry <id>`,
     then `git lane wait`.
   - `blocked`: your branch is stacked on `blocked_on`, which failed. Fix that one first.
   - `paused`: `reason` says why the whole queue stopped. Do not resubmit.
3. To fix someone else's failure: `git lane status` lists them, `git lane claim <id>`
   takes one and prints its card and worktree. A claim lasts 30 minutes.

Every command prints JSON. A `next` field lists the commands that make sense now.
If a call times out, run `git lane wait`: the queue keeps working without you.
Rebasing on `main` before submit is not needed: the queue replays your commits itself.
