---
name: git-airfield
description: Land work through git-airfield, the local merge queue. Use in a repo whose main checkout has a `.runway.toml`, before the first edit, when a `git airfield` command fails or a submit comes back `failed`, `blocked` or `paused`, and when the user wants the queue added to a repo.
---

In a queue repo the target branch moves only through `git airfield`. The queue gives the worktree, runs the gate, lands the commits and pushes them. It stands in for a worktree you make by hand, for a commit on the target branch, and for a pull request and its merge.

The user wants the queue in a repo that has no `.runway.toml`: follow [SETUP.md](SETUP.md) and stop reading here.

## Land a task

1. **Read the flow.** `git airfield guide` prints it, and its text is the authority: this file adds only what it leaves out. `git airfield doctor` must print `"ok":true`; a failed check names its own fix.
2. **Start.** `git airfield start <task>` prints a worktree path. Add `--goal "short description"` at creation so other agents can see the task in `status` and `top`. Every edit and commit happens under that path. The main checkout stays as it is.
3. **Check your change** the way the repo's rules say. The queue runs the gate again on the batch, so run here only the checks that give a faster answer than a failed submit.
4. **Submit.** `git airfield submit --wait` lands the branch and pushes the target, so it is the commit-and-push moment: run it when the user asked to commit, ship or land. Without that ask, stop with the work in the worktree and report its path.
   A gate can run longer than your command time limit: start the submit in the background. A call that was cut off: `git airfield wait`.
5. **Read the verdict.** Every command prints JSON, and `next` lists the commands that fit now.
   - `landed`: done. The proof for the report is `tip` from the JSON, equal to `git ls-remote <remote> <target>` when the config has `push`.
   - `failed`: `card` names the gate, the end of its output, the log path and the fix. Commit the fix on the same branch and submit again. `git airfield retry <id>` only when the card shows a failure your change cannot cause.
   - `blocked`: the branch named in `blocked_on` failed first. Fix that one, or wait for its owner.
   - `paused`: `reason` says why the queue stopped. Report it and wait for the user.
6. **Leave.** A landed task returns its worktree to the pool on its own. A task you give up: `git airfield release <task>`.

## Rules the guide does not state

- The `slot-N` worktrees (in `worktrees` of `.runway.toml`, by default `.worktrees/`) and `.git/runway/` belong to the queue. Worktree cleanup, `git worktree remove` and `git clean` stay out of them.
- `--no-verify` on a commit or a push to the target is the user's call. Ask first.
- `.runway.toml` is read from the main checkout. A change to it lands like any other change and takes effect once the main checkout has it.
- The `runway_*` MCP tools are the same commands. Use whichever the session has.
- If `git airfield` is missing, use `brew install rokartur/tap/git-airfield` with Homebrew. Otherwise, `curl -fsSL https://raw.githubusercontent.com/rokartur/git-airfield/main/install.sh | sh` installs it to `~/.local/bin`.
