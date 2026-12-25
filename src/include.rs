use crate::git::{self, Repo};
use crate::share;
use anyhow::{bail, ensure, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{DirBuilder, File};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// In the root of a worktree, in the syntax of .gitignore: the ignored files that a new worktree gets.
const FILE: &str = ".worktreeinclude";

/// Fails unless each path is ignored and has no tracked file in it: git checks tracked files out itself.
pub fn check(source: &Path, paths: &[String]) -> Result<Vec<String>> {
    if paths.is_empty() {
        return Ok(vec![]);
    }
    let mut args = vec!["--exclude-standard", "--"];
    args.extend(paths.iter().map(String::as_str));
    let ignored = ignored(source, &args)?;
    paths
        .iter()
        .map(|path| match ignored.iter().find(|ignored| Path::new(ignored) == Path::new(path.trim_start_matches("./"))) {
            Some(ignored) => Ok(ignored.clone()),
            None => bail!("cannot include {path}: {} has no ignored file or directory of that name, or git tracks a file in it", source.display()),
        })
        .collect()
}

/// What `.worktreeinclude` lists, of the files that git ignores.
pub fn listed(source: &Path) -> Result<Vec<String>> {
    if !source.join(FILE).exists() {
        return Ok(vec![]);
    }
    let ignored = ignored(source, &["--exclude-standard"])?;
    let wanted = self::ignored(source, &[&format!("--exclude-from={FILE}")])?;
    // Git names a directory instead of all its files, so one list can name what the other has a part of.
    let within = |path: &str, list: &HashSet<&Path>| Path::new(path).ancestors().any(|up| list.contains(up));
    let (ignored_set, wanted_set) = (ignored.iter().map(Path::new).collect(), wanted.iter().map(Path::new).collect());
    let mut both: Vec<String> = ignored.iter().filter(|path| within(path, &wanted_set)).cloned().collect();
    both.extend(wanted.iter().filter(|path| within(path, &ignored_set)).cloned());
    both.sort();
    both.dedup_by(|path, before| path == before || before.ends_with('/') && path.starts_with(before.as_str()));
    Ok(both)
}

fn ignored(source: &Path, args: &[&str]) -> Result<Vec<String>> {
    let mut call = vec!["--literal-pathspecs", "ls-files", "-z", "--others", "--ignored", "--directory"];
    call.extend(args);
    let out = git::git(source, &call)?;
    Ok(out.split('\0').filter(|path| !path.is_empty()).map(String::from).collect())
}

/// Clones the files into `wt`. Returns those it left out, each with the reason.
pub fn place(repo: &Repo, source: &Path, wt: &Path, paths: &[String]) -> Result<Vec<(String, String)>> {
    let mut skipped = vec![];
    if paths.is_empty() {
        return Ok(skipped);
    }
    let checkouts: Vec<PathBuf> = git::worktrees(repo)?.into_iter().map(|other| other.path).filter(|path| path != source).collect();
    for path in paths {
        let (from, to) = (source.join(path), wt.join(path));
        let missing = to.ancestors().skip(1).take_while(|up| !up.exists()).last();
        let reason = if to.symlink_metadata().is_ok() {
            "it exists"
        } else if !is_ignored(wt, path)? {
            // Without this a `git add` in a branch with an older .gitignore could commit the .env.
            "git does not ignore it there"
        } else if checkouts.iter().any(|checkout| checkout.starts_with(&from)) {
            "it holds another worktree"
        } else if missing.map_or(Ok(false), |up| is_ignored(wt, &format!("{}/", up.strip_prefix(wt)?.display())).map(|ignored| !ignored))? {
            "the directory it belongs in is not checked out"
        } else {
            let dir = to.parent().unwrap();
            std::fs::create_dir_all(dir)?;
            // Under another name until it is complete, so that a run cut short can be repeated.
            let part = dir.join(format!(".airfield-{}", std::process::id()));
            if let Err(error) = copy(&from, &part).and_then(|()| std::fs::rename(&part, &to)) {
                let _ = std::fs::remove_dir_all(&part).or_else(|_| std::fs::remove_file(&part));
                skipped.push((path.clone(), error.to_string()));
            }
            continue;
        };
        skipped.push((path.clone(), reason.to_string()));
    }
    Ok(skipped)
}

fn is_ignored(wt: &Path, path: &str) -> Result<bool> {
    Ok(git::run(wt, &["check-ignore", "--quiet", "--", path], &[], None)?.ok())
}

/// Clones a file or a directory, or copies what this filesystem cannot clone.
fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = from.symlink_metadata()?;
    if meta.is_symlink() {
        return std::os::unix::fs::symlink(std::fs::read_link(from)?, to);
    }
    if !meta.is_file() && !meta.is_dir() {
        // A socket or a pipe belongs to a process that runs in the other worktree.
        return Ok(());
    }
    let cloned = (meta.is_file() || cfg!(target_os = "macos")) && share::clone(from, to).is_ok();
    if meta.is_dir() && !cloned {
        // Closed to others until it gets its own mode, which comes last.
        DirBuilder::new().mode(0o700).create(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else if !cloned {
        std::fs::copy(from, to)?;
        // Build tools compare times: a copy that looks new would be built again.
        File::open(to)?.set_modified(meta.modified()?)?;
    }
    std::fs::set_permissions(to, meta.permissions())
}

/// Brings the listed files into a worktree that exists already.
pub fn include(repo: &Repo, path: &Path) -> Result<Value> {
    let wt = Repo::discover(path)?;
    ensure!(wt.common == repo.common, "{} is a worktree of another repository", wt.root.display());
    ensure!(wt.root != repo.root, "run this in the worktree to take the files from, not in the one that gets them");
    let paths = listed(&repo.root)?;
    let skipped = place(repo, &repo.root, &wt.root, &paths)?;
    let included: Vec<&String> = paths.iter().filter(|path| !skipped.iter().any(|(skipped, _)| skipped == *path)).collect();
    let skipped: Vec<Value> = skipped.iter().map(|(path, why)| json!({ "path": path, "why": why })).collect();
    Ok(json!({ "worktree": wt.root, "from": repo.root, "included": included, "skipped": skipped }))
}
