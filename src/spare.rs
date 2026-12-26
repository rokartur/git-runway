use crate::git::{self, Repo};
use crate::remove::remove;
use crate::share::{self, disabled, git_dir};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::fs::File;
use std::path::PathBuf;

/// Git config: the branch whose checkout is kept ready. Not set: there is no spare.
const BRANCH: &str = "airfield.warm";
/// Git writes this many files sooner than the clones of a big checkout are made.
const NEAR: usize = 1000;

/// The spare is a worktree like any other, in a place where nobody works.
pub fn path(repo: &Repo) -> PathBuf {
    repo.common.join("airfield").join("spare")
}

/// Holds the commit that the spare is at, while it has all files of it.
fn ready(repo: &Repo) -> PathBuf {
    path(repo).with_file_name("ready")
}

/// Exclusive use of the spare while the file is open, and the commit it is at. None: there is none, or it is being prepared.
pub fn hold(repo: &Repo) -> Option<(File, String)> {
    if disabled("POOL") {
        return None;
    }
    let lock = File::open(path(repo).with_file_name("lock")).ok()?;
    lock.try_lock().ok()?;
    Some((lock, std::fs::read_to_string(ready(repo)).ok()?))
}

/// Puts the spare, which is at the commit `at`, in the place of the empty `wt` at `head`. False: it is of no use there.
pub fn take(wt: &Repo, at: &str, head: &str) -> Result<bool> {
    if at != head {
        let changed = git::changed(wt, &["--no-renames", at, head])?;
        // Git writes an unchanged file in another form when its attributes changed.
        if changed.len() > NEAR || changed.iter().any(|path| path.ends_with(".gitattributes")) {
            return Ok(false);
        }
    }
    let (spare, link) = (path(wt), wt.root.join(".git"));
    let (index, new_index) = (git_dir(&spare)?.join("index"), git_dir(&wt.root)?.join("index"));
    std::fs::remove_file(ready(wt))?;
    let to_git_dir = std::fs::read(&link)?;
    std::fs::remove_file(&link)?;
    // As one directory. A file that is renamed itself gets a new ctime, and git would read it again.
    let moved = std::fs::rename(&spare, &wt.root);
    std::fs::write(&link, to_git_dir)?;
    if moved.is_err() {
        // The worktree is on another disk.
        std::fs::write(ready(wt), at)?;
        return Ok(false);
    }
    std::fs::rename(index, new_index)?;
    if at != head {
        wt.git(&["reset", "--quiet", "--hard", "--no-recurse-submodules"])?;
    }
    share::trace("moved the spare here");
    Ok(true)
}

/// Keeps a checkout of `branch` ready. A worktree that starts near it takes the files over by renaming them.
pub fn warm(repo: &Repo, branch: &str) -> Result<Value> {
    ensure!(repo.try_git(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])?.ok(), "no branch {branch}");
    repo.git(&["config", BRANCH, branch])?;
    refill(repo)?;
    Ok(json!({ "warm": branch, "spare": path(repo), "next": ["git airfield add -b <branch>", "git airfield cool   # stops this"] }))
}

/// Brings the spare to the tip of its branch, or makes it when a worktree took the last one.
pub fn refill(repo: &Repo) -> Result<()> {
    let _lock = lock(repo)?;
    // Read under the lock: `cool` may just have ended this, and the last of several refills sees the newest tip.
    let branch = repo.try_git(&["config", "--get", BRANCH])?;
    if !branch.ok() {
        return Ok(());
    }
    let (spare, ready) = (path(repo), ready(repo));
    let tip = repo.git(&["rev-parse", "--verify", &format!("refs/heads/{}", branch.stdout.trim())])?;
    if std::fs::read_to_string(&ready).is_ok_and(|at| at == tip) {
        return Ok(());
    }
    if std::fs::remove_file(&ready).is_ok() {
        git::git(&spare, &["-c", "core.hooksPath=/dev/null", "checkout", "--quiet", "--detach", "--force", &tip])?;
    } else {
        if spare.exists() {
            // Left half done.
            std::fs::remove_dir_all(&spare)?;
        }
        let place = spare.to_str().context("non-utf8 worktree path")?;
        let reason = "prepared by git airfield warm";
        repo.git(&["worktree", "add", "--quiet", "--force", "--force", "--lock", "--reason", reason, "--no-checkout", "--detach", place, &tip])?;
        let donors: Vec<PathBuf> = git::worktrees(repo)?.into_iter().map(|other| other.path).filter(|path| *path != spare).collect();
        share::fill(&spare, &tip, &donors, &share::settings(&spare)?)?;
    }
    Ok(std::fs::write(ready, tip)?)
}

pub fn cool(repo: &Repo) -> Result<Value> {
    // Fails when it is not set, which is what is wanted here.
    repo.try_git(&["config", "--unset", BRANCH])?;
    let spare = path(repo);
    let _lock = lock(repo)?;
    let _ = std::fs::remove_file(ready(repo));
    let existed = spare.exists();
    if !remove(repo, &spare, 2)? {
        // A worktree took the spare a moment ago, and git still knows the place.
        repo.try_git(&["worktree", "remove", "--force", "--force", spare.to_str().context("non-utf8 worktree path")?])?;
    }
    ensure!(!spare.exists(), "cannot remove {}", spare.display());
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
