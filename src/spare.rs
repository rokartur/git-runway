use crate::git::{self, Repo};
use crate::share::{disabled, share};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::fs::File;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Git config: the branch whose checkout is kept ready. Not set: there is no spare.
const BRANCH: &str = "airfield.warm";
/// Git config: the hook that brings the spare up to date after the branch moved. Read by git 2.54 and newer.
const HOOK: &str = "hook.airfield";

/// The spare is a worktree like any other, in a place where nobody works.
pub fn path(repo: &Repo) -> PathBuf {
    repo.common.join("airfield").join("spare")
}

/// Exclusive use of the spare while the file is open. None: there is none, or it is being prepared.
pub fn hold(repo: &Repo) -> Option<File> {
    if disabled("POOL") || !path(repo).join(".git").exists() {
        return None;
    }
    let lock = File::open(path(repo).with_file_name("lock")).ok()?;
    lock.try_lock().ok().map(|()| lock)
}

/// Keeps a checkout of `branch` ready. A worktree that starts near it takes the files over by renaming them.
pub fn warm(repo: &Repo, branch: &str) -> Result<Value> {
    let name = format!("refs/heads/{branch}");
    ensure!(repo.try_git(&["rev-parse", "--verify", "--quiet", &name])?.ok(), "no branch {branch}");
    repo.git(&["config", BRANCH, branch])?;

    let quoted = name.replace('\'', r"'\''");
    // A hook that fails here would stop every ref update, so it only ever returns 0. The refill has to
    // forget which index and directory git gave the hook: they are those of the user's command.
    let command = format!(
        "f() {{ [ \"$1\" = committed ] || return 0; while read -r old new ref; do if [ \"$ref\" = '{quoted}' ]; then (unset $(git rev-parse --local-env-vars); exec git airfield hook refill) </dev/null >/dev/null 2>&1 & fi; done; :; }}; f",
    );
    repo.git(&["config", &format!("{HOOK}.event"), "reference-transaction"])?;
    repo.git(&["config", &format!("{HOOK}.command"), &command])?;
    refill(repo)?;
    let follows = repo.try_git(&["hook", "list", "reference-transaction"])?.stdout.lines().any(|hook| hook == "airfield");
    Ok(json!({ "warm": branch, "spare": path(repo), "follows_branch": follows, "next": ["git airfield add -b <branch>", "git airfield cool   # stops this"] }))
}

/// Brings the spare to the tip of its branch, or makes it when a worktree took the last one.
pub fn refill(repo: &Repo) -> Result<()> {
    let _lock = lock(repo)?;
    // Read under the lock: `cool` may just have ended this, and the last of several refills sees the newest tip.
    let branch = repo.try_git(&["config", "--get", BRANCH])?;
    if !branch.ok() {
        return Ok(());
    }
    let spare = path(repo);
    let tip = repo.git(&["rev-parse", "--verify", &format!("refs/heads/{}", branch.stdout.trim())])?;
    if spare.join(".git").exists() {
        git::git(&spare, &["-c", "core.hooksPath=/dev/null", "checkout", "--quiet", "--detach", "--force", &tip])?;
        return Ok(());
    }
    let place = spare.to_str().context("non-utf8 worktree path")?;
    let reason = "prepared by git airfield warm";
    repo.git(&["worktree", "add", "--quiet", "--force", "--force", "--lock", "--reason", reason, "--no-checkout", "--detach", place, &tip])?;
    let donors: Vec<PathBuf> = git::worktrees(repo)?.into_iter().map(|other| other.path).filter(|path| *path != spare).collect();
    // Without clones git writes every file.
    let _ = share(&spare, &tip, &donors, None);
    git::git(&spare, &["reset", "--quiet", "--hard", "--no-recurse-submodules"])?;
    Ok(())
}

/// Forgets a spare whose files were taken, and prepares the next one in the background.
pub fn replace(repo: &Repo, hold: File) -> Result<()> {
    repo.git(&["worktree", "remove", "--force", "--force", path(repo).to_str().context("non-utf8 worktree path")?])?;
    drop(hold);
    Command::new(std::env::current_exe()?)
        .args(["hook", "refill"])
        .current_dir(&repo.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    Ok(())
}

pub fn cool(repo: &Repo) -> Result<Value> {
    // Fails when it is not set, which is what is wanted here.
    repo.try_git(&["config", "--unset", BRANCH])?;
    repo.try_git(&["config", "--remove-section", HOOK])?;
    let spare = path(repo);
    let _lock = lock(repo)?;
    let existed = spare.join(".git").exists();
    if existed {
        repo.git(&["worktree", "remove", "--force", "--force", spare.to_str().context("non-utf8 worktree path")?])?;
    }
    Ok(json!({ "warm": null, "removed": existed.then_some(spare) }))
}

/// Waits until no other process prepares, takes or removes the spare.
fn lock(repo: &Repo) -> Result<File> {
    let file = path(repo).with_file_name("lock");
    std::fs::create_dir_all(file.parent().unwrap())?;
    let lock = File::create(file)?;
    lock.lock()?;
    Ok(lock)
}
