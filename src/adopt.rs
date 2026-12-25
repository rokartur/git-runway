use crate::add::{watch_signals, DIR};
use crate::git::{self, Repo, Worktree};
use crate::index::Index;
use crate::share::git_dir;
use crate::state::Snapshot;
use crate::{cmd, drain};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const SUBMODULE: u32 = 0o160000;

/// Puts the main checkout and its worktrees side by side: `<root>/main`, `<root>/<branch>`.
/// Without `yes` it only shows the moves. With `only` it moves that one.
pub fn adopt(repo: &Repo, root: Option<&Path>, only: Option<&Path>, yes: bool) -> Result<Value> {
    let root = match root {
        Some(root) => resolve(root)?,
        None => repo.git(&["config", "--type=path", "--get", DIR]).context("name the directory for the worktrees: --worktrees-dir <dir>")?.into(),
    };
    let checkouts: Vec<Worktree> = git::worktrees(repo)?.into_iter().filter(|wt| wt.path.join(".git").exists()).collect();
    let moves = plan(repo, &checkouts, &root, only)?;
    let list: Vec<Value> = moves.iter().map(|(from, to)| json!({ "from": from, "to": to })).collect();
    if !yes {
        let next = format!("git airfield adopt --yes --worktrees-dir {}   # close the programs that use them first", root.display());
        return Ok(json!({ "moved": false, "moves": list, "next": [next] }));
    }
    watch_signals()?;
    let paths: Vec<PathBuf> = checkouts.into_iter().map(|wt| wt.path).collect();
    apply(&root, &moves, &paths)?;
    let main = after(&moves, &repo.common);
    git::git(&main, &["config", DIR, root.to_str().context("non-utf8 path")?])?;
    Ok(json!({ "moved": true, "moves": list, "next": [format!("cd {}", after(&moves, &repo.root).display())] }))
}

fn plan(repo: &Repo, checkouts: &[Worktree], root: &Path, only: Option<&Path>) -> Result<Vec<(PathBuf, PathBuf)>> {
    let only = only.map(|path| Repo::discover(path).map(|repo| repo.root)).transpose()?;
    ensure!(only.as_ref().is_none_or(|only| checkouts.iter().any(|wt| wt.path == *only)), "that is a worktree of another repository");
    ensure!(repo.common.ends_with(".git"), "{} is not in a main checkout, so there is none to move", repo.common.display());
    ensure!(drain::drain_pid(&Snapshot::load(repo)?)?.is_none(), "the queue is running: let it finish, or git airfield pause");

    let own = repo.main_root().join(cmd::worktrees_dir(repo));
    let mut moves = vec![];
    for wt in checkouts {
        // The queue and `warm` find their worktrees by the place these have in the main checkout.
        let is_ours = wt.path.starts_with(&repo.common) || wt.path.parent() == Some(&own) && wt.path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("slot-"));
        if is_ours || only.as_ref().is_some_and(|only| *only != wt.path) {
            continue;
        }
        let name = match &wt.branch {
            _ if wt.path.join(".git").is_dir() => "main".to_string(),
            Some(branch) => branch.replace('/', "-"),
            None => wt.path.file_name().context("a worktree without a name")?.to_string_lossy().into_owned(),
        };
        let to = root.join(name);
        if to == wt.path {
            continue;
        }
        let admin = git_dir(&wt.path)?;
        ensure!(!admin.join("locked").exists(), "{} is locked: git worktree unlock it first", wt.path.display());
        ensure!(!admin.join("index.lock").exists(), "git is working in {}", wt.path.display());
        let has_submodule = Index::read(&admin.join("index"), wt.head.len() / 2).is_ok_and(|index| index.entries.iter().any(|entry| entry.mode == SUBMODULE));
        ensure!(!has_submodule, "{} has a submodule, which would lose its git directory", wt.path.display());
        moves.push((wt.path.clone(), to));
    }
    let mut taken = HashSet::new();
    for (_, to) in &moves {
        ensure!(taken.insert(to), "two checkouts would go to {}: move one of them alone, by naming it", to.display());
        let moves_away = moves.iter().any(|(from, _)| to.starts_with(from));
        ensure!(moves_away || to.symlink_metadata().is_err(), "{} already exists", to.display());
    }
    Ok(moves)
}

/// `path` without `..` and links, also when the end of it does not exist yet.
fn resolve(path: &Path) -> Result<PathBuf> {
    if let Ok(real) = path.canonicalize() {
        return Ok(real);
    }
    let path = std::path::absolute(path)?;
    let (parent, name) = path.parent().zip(path.file_name()).with_context(|| format!("{} is not a directory", path.display()))?;
    Ok(resolve(parent)?.join(name))
}

/// Where `path` is once the moves are done: with the innermost checkout that holds it.
fn after(moves: &[(PathBuf, PathBuf)], path: &Path) -> PathBuf {
    let holder = moves.iter().filter(|(from, _)| path.starts_with(from)).max_by_key(|(from, _)| from.components().count());
    // By components: joining an empty rest would add a slash.
    holder.map_or_else(|| path.to_path_buf(), |(from, to)| to.components().chain(path.strip_prefix(from).unwrap().components()).collect())
}

/// Moves everything or nothing. `checkouts` are all worktrees of the repository, the moved ones too.
fn apply(root: &Path, moves: &[(PathBuf, PathBuf)], checkouts: &[PathBuf]) -> Result<()> {
    if moves.is_empty() {
        return Ok(());
    }
    // By way of a directory next to the main checkout: `repo` can become `repo/main`, and two can swap places.
    let stage = checkouts[0].with_file_name(format!(".airfield-{}", std::process::id()));
    std::fs::create_dir(&stage)?;
    let mut inner_first: Vec<&(PathBuf, PathBuf)> = moves.iter().collect();
    inner_first.sort_by_key(|(from, _)| std::cmp::Reverse(from.components().count()));
    let staged = |at: usize| stage.join(at.to_string());
    let out = inner_first.iter().enumerate().map(|(at, (from, _))| (from.clone(), staged(at)));
    let back = inner_first.iter().enumerate().map(|(at, (_, to))| (staged(at), to.clone()));

    let mut done: Vec<(PathBuf, PathBuf)> = vec![];
    let mut moved = Ok(());
    for (from, to) in out.chain(back) {
        moved = std::fs::create_dir_all(to.parent().unwrap())
            .and_then(|()| std::fs::rename(&from, &to))
            .with_context(|| format!("cannot move {} to {}", from.display(), to.display()));
        if moved.is_err() {
            break;
        }
        done.push((from, to));
    }
    let new: Vec<PathBuf> = checkouts.iter().map(|path| after(moves, path)).collect();
    let result = moved.and_then(|()| repair(&new));
    if let Err(error) = result {
        for (from, to) in done.iter().rev() {
            // The directory made for `<root>` can be in the way. It is empty by now, and a rename replaces it.
            std::fs::rename(to, from).with_context(|| format!("{} has to go back to {}, after: {error:#}", to.display(), from.display()))?;
        }
        repair(checkouts)?;
        let _ = std::fs::remove_dir(&stage);
        let _ = std::fs::remove_dir(root);
        bail!("nothing is moved: {error:#}");
    }
    std::fs::remove_dir(&stage)?;
    Ok(())
}

/// Tells git where the checkouts are. The first one is the main checkout.
fn repair(checkouts: &[PathBuf]) -> Result<()> {
    let mut args = vec!["worktree", "repair"];
    for path in &checkouts[1..] {
        args.push(path.to_str().context("non-utf8 worktree path")?);
    }
    git::git(&checkouts[0], &args).map(drop)
}
