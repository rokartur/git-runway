use crate::add::{forget_caller, pass_to_git};
use crate::git::{self, Repo, Worktree};
use crate::share::git_dir;
use crate::{clean, hook, spare};
use anyhow::{bail, Context, Result};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

/// `git airfield remove`: as `git worktree remove`, without the wait for a big checkout to be deleted.
pub fn command(args: &[String]) -> Result<i32> {
    let repo = Repo::discover_bare(Path::new("."))?;
    let (force, rest): (Vec<&str>, Vec<&str>) = args[1..].iter().map(String::as_str).partition(|arg| matches!(*arg, "-f" | "--force"));
    // Git also takes the end of a path. That, and an option this tool does not know, is left to it.
    if let [place] = rest[..] {
        if remove(&repo, Path::new(place), force.len())? {
            return Ok(0);
        }
    }

    let before = git::worktrees(&repo)?;
    let code = pass_to_git(args)?;
    if code == 0 {
        return Ok(0);
    }
    // Git forgets a worktree also when it could not delete all of it: macOS refuses paths above 1024 bytes.
    // The rest is deleted here, unless another worktree is in it.
    let after = git::worktrees(&repo)?;
    let gone: Vec<&Worktree> = before.iter().filter(|wt| wt.path.exists() && !after.iter().any(|left| left.path.starts_with(&wt.path))).collect();
    let [wt] = gone[..] else { return Ok(code) };
    std::fs::remove_dir_all(&wt.path).with_context(|| format!("cannot delete the rest of {}", wt.path.display()))?;
    Ok(0)
}

/// Takes a worktree away at once and deletes its files in the background. `force` counts the --force of git.
/// False: nothing is done. Git has to remove it, or to say why not.
pub fn remove(repo: &Repo, place: &Path, force: usize) -> Result<bool> {
    let Ok(place) = place.canonicalize() else { return Ok(false) };
    forget_caller()?;
    let all = git::worktrees(repo)?;
    // The first one is the main checkout.
    let Some(wt) = all.iter().skip(1).find(|wt| wt.path == place) else { return Ok(false) };
    let git_dir = git_dir(&place)?;
    let inner = all.iter().find(|other| other.path != place && other.path.starts_with(&place) && other.path.exists());
    if let Some(inner) = inner.filter(|_| force == 0) {
        // In an ignored directory, git would delete it with everything in it and not say so.
        bail!("{} stays: another worktree is in it, {}", place.display(), inner.path.display());
    }
    // Git keeps the repositories of submodules there.
    let is_clean = || !git_dir.join("modules").exists() && clean::is_clean(&place, wt.head.len() / 2);
    if (force < 2 && git_dir.join("locked").exists()) || (force == 0 && !is_clean()) {
        return Ok(false);
    }

    let trash = trash(repo);
    std::fs::create_dir_all(&trash)?;
    let away = trash.join(format!("{}-{}", git_dir.file_name().unwrap_or_default().display(), std::process::id()));
    if std::fs::rename(&place, &away).is_err() {
        // On another disk.
        return Ok(false);
    }
    // The directory is missing: git only forgets it.
    let name = place.to_str().context("non-utf8 worktree path")?;
    if !git::run(&repo.common, &["worktree", "remove", "--force", "--force", name], &[], None)?.ok() {
        std::fs::rename(&away, place)?;
        return Ok(false);
    }
    hook::in_background(repo, "empty-trash")?;
    Ok(true)
}

fn trash(repo: &Repo) -> PathBuf {
    spare::path(repo).with_file_name("trash")
}

/// Also deletes what is left of an earlier run that was cut short.
pub fn empty_trash(repo: &Repo) -> Result<()> {
    let trash = trash(repo);
    // Two at once would stop at what the other has just deleted.
    let lock = File::open(&trash)?;
    lock.lock()?;
    for entry in std::fs::read_dir(trash)? {
        let path = entry?.path();
        if std::fs::remove_dir_all(&path).is_err() {
            // Directories without write permission, as in Go's module cache.
            Command::new("chmod").args(["-R", "u+w"]).arg(&path).status()?;
            std::fs::remove_dir_all(&path)?;
        }
    }
    Ok(())
}
