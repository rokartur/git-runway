# Add the queue to a repo

The queue and GitHub PR merges cannot both move the target branch. Setup is a change of how the repo lands work, so it starts with the user's answers.

1. **Ask the user**, both questions at once:
   - Does the queue replace PR merges in this repo? If yes, the queue pushes the target straight to the remote (`push = "<remote>"`). If no, stop: the repo keeps PRs and gets no queue.
   - Which command is the gate? Offer the commands the repo's CI runs.
2. **Preflight**, in the main checkout. Report each finding before you go on:
   - `git status --short --branch`, `git remote -v`: the target branch and the remote name (it is not always `origin`).
   - `ls "$(git rev-parse --git-path hooks)"` and `git config core.hooksPath`: hooks already there (Git LFS, husky, lefthook).
   - `gh api repos/<owner>/<repo>/branches/<target> -q .protected`: a rule that requires PRs rejects the queue's push.
   - Other agent sessions in the checkout: they get the new flow in the middle of their work.
3. **Init.** `git airfield init` writes `.runway.toml` and the `pre-push`, `pre-commit` and `post-receive` hooks. A hook reported with `"installed":false` already existed: add the line from its `fix` field to that hook. `pre-push` gets the pushed refs on stdin, and so does `git lfs pre-push`: read stdin once (`refs=$(cat)`) and give it to each command with `printf '%s\n' "$refs" |`.
4. **Edit `.runway.toml`:** `target`, `push`, the optional `worktrees` and `worktree_cmd` when the project keeps worktrees elsewhere or makes them with its own git subcommand, and the `[[gate]]` `run` command with a `timeout` above its slowest run. The starter gate is an `echo`: a queue left with it lands everything.
5. **Check.** `git airfield doctor` prints `"ok":true`.
6. **Land the config through the queue.** `git airfield start runway-config`, copy `.runway.toml` into the printed worktree, commit it, `git airfield submit --wait`.

Done when all four hold:
- the submit printed `"state":"landed"`;
- the newest file in `"$(git rev-parse --git-common-dir)/runway/logs"` shows the real checks ran (test counts, not an echo);
- `git ls-remote <remote> <target>` equals the `tip` of the submit;
- the gate command exits non-zero on a failure: run it once against a failing input. A wrapper around the checks (a remote runner, a script) must pass their exit code on.

Undo: `git airfield uninstall` removes the hooks. Config, refs and worktrees stay.
