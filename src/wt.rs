use crate::config::Config;
use crate::git::{self, Repo};
use crate::state::{del, meta, now, put, Entry, Lease, Snapshot, NS};
use crate::{clean, include};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn slot_path(repo: &Repo, config: &Config, slot: &str) -> PathBuf {
    repo.main_root().join(&config.worktrees).join(slot)
}

/// A worktree on a new branch `task` cut from the target, or from the branch `from` to stack
/// on it. Reuses a free slot, so ignored build caches stay warm. Running it again for the
/// same task returns the same worktree.
pub fn start(repo: &Repo, config: &Config, task: &str, by: &str, from: Option<&str>, goal: Option<&str>) -> Result<Value> {
    let snap = Snapshot::load(repo)?;
    let leases: Vec<Entry<Lease>> = snap.list("wt/")?;
    if let Some(lease) = leases.iter().find(|lease| lease.value.task == task) {
        return Ok(started(repo, config, &lease.name, &lease.value, false));
    }
    // Git makes a ref of these two, but takes neither as the name of a branch.
    if task.starts_with('-') || task == "HEAD" {
        bail!("{task:?} is not a valid branch name");
    }
    let parent = from.unwrap_or(&config.target);
    let Some(base) = branch_tip(repo, parent)? else { bail!("no branch {parent} to start from") };
    // Git looks and creates in one step: of two agents with the same task one gets an error, and the branch
    // that is deleted after a failure below is always the one made here.
    let branch = format!("refs/heads/{task}");
    let made = repo.try_git(&["update-ref", &branch, &base, ""])?;
    if !made.ok() {
        bail!("no new branch {task}, pick another task name: {}", made.stderr.trim());
    }
    let lease = Lease {
        task: task.to_string(),
        goal: goal.map(String::from),
        by: by.to_string(),
        at: now(),
        from: from.map(String::from),
        base: base.clone(),
    };
    let sha = meta(repo, &lease, None)?;
    let mut number = 0;
    let slot = loop {
        number += 1;
        let slot = format!("slot-{number}");
        let taken = leases.iter().any(|lease| lease.name == slot);
        if !taken && git::tx(repo, &[put(&format!("wt/{slot}"), &sha, None)])? {
            break slot;
        }
    };
    let prepared = prepare(repo, config, &base, &slot, task);
    if prepared.is_err() {
        // Without this a failed checkout would keep the slot leased and the name taken forever.
        git::tx(repo, &[del(&format!("wt/{slot}"), &sha), format!("delete {branch} {base}")])?;
    }
    prepared?;
    Ok(started(repo, config, &slot, &lease, true))
}

fn prepare(repo: &Repo, config: &Config, base: &str, slot: &str, task: &str) -> Result<()> {
    let include = include::listed(repo, &repo.root)?;
    git::checkout_clean(repo, &slot_path(repo, config, slot), base, Some(task), config.worktree_cmd.as_deref(), include)
}

fn branch_tip(repo: &Repo, branch: &str) -> Result<Option<String>> {
    let tip = repo.try_git(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])?;
    Ok(tip.ok().then(|| tip.stdout.trim().to_string()))
}

/// Rebases the current branch onto its stack parent, or onto the target when it has none
/// or the parent's branch is gone. Only the branch's own commits move.
pub fn sync(repo: &Repo, target: &str) -> Result<Value> {
    let branch = git::current_branch(&repo.root)?.context("detached HEAD: check out a branch first")?;
    if branch == target {
        bail!("this is {target}: the queue moves it");
    }
    let leases: Vec<Entry<Lease>> = Snapshot::load(repo)?.list("wt/")?;
    let lease = leases.iter().find(|lease| lease.value.task == branch);
    let mut onto = (target.to_string(), branch_tip(repo, target)?.with_context(|| format!("no branch {target}"))?);
    if let Some(parent) = lease.and_then(|lease| lease.value.from.as_ref()) {
        if let Some(tip) = branch_tip(repo, parent)? {
            onto = (parent.clone(), tip);
        }
    }
    // Where this branch's own work starts: the recorded base, else what the parent's reflog
    // shows. Without it an amended parent would have its old commits replayed on its new ones.
    let fork = repo.try_git(&["merge-base", "--fork-point", &onto.0, "HEAD"])?;
    let mut cut = None;
    for candidate in [lease.map(|lease| lease.value.base.clone()).unwrap_or_default(), fork.stdout.trim().to_string()] {
        if cut.is_none() && !candidate.is_empty() && git::is_ancestor(repo, &candidate, "HEAD")? {
            cut = Some(candidate);
        }
    }
    let mut args = vec!["rebase", "--quiet"];
    match &cut {
        Some(cut) => args.extend(["--onto", &onto.1, cut]),
        None => args.push(&onto.1),
    }
    let rebased = repo.try_git(&args)?;
    if !rebased.ok() {
        let files = repo.git(&["diff", "--name-only", "--diff-filter=U"])?;
        if files.is_empty() {
            bail!("git rebase did not start: {}", rebased.stderr.trim());
        }
        return Ok(json!({
            "state": "conflict",
            "onto": onto.0,
            "files": files.lines().collect::<Vec<_>>(),
            "next": ["resolve the files, git add them, git rebase --continue", "or give up: git rebase --abort"],
        }));
    }
    if let Some(lease) = lease {
        let moved = meta(repo, &Lease { base: onto.1.clone(), ..lease.value.clone() }, None)?;
        git::tx(repo, &[put(&format!("wt/{}", lease.name), &moved, Some(&lease.sha))])?;
    }
    Ok(json!({ "state": "synced", "branch": branch, "onto": onto.0, "head": repo.git(&["rev-parse", "HEAD"])? }))
}

fn started(repo: &Repo, config: &Config, slot: &str, lease: &Lease, created: bool) -> Value {
    let task = &lease.task;
    let path = slot_path(repo, config, slot);
    json!({
        "task": task,
        "branch": task,
        "by": lease.by,
        "goal": lease.goal,
        "worktree": path,
        "created": created,
        "next": [format!("cd {}", path.display()), "git commit ...", "git airfield submit --wait"],
    })
}

/// The commits that a task's worktree and its branch are at. None: it does not exist.
pub struct Tips {
    worktree: Option<String>,
    branch: Option<String>,
}

fn tips(repo: &Repo, config: &Config, lease: &Entry<Lease>) -> Result<Tips> {
    let path = slot_path(repo, config, &lease.name);
    let worktree = if path.join(".git").exists() { Some(git::git(&path, &["rev-parse", "HEAD"])?) } else { None };
    Ok(Tips { worktree, branch: branch_tip(repo, &lease.value.task)? })
}

/// Where the worktree and the branch are when nothing would be lost with them, or else why they cannot go yet.
/// `landed` is the head of the task's item that just landed: a stacked branch at that head still holds its
/// parent's commits, which is fine.
pub fn settled(repo: &Repo, config: &Config, lease: &Entry<Lease>, landed: Option<&str>) -> Result<Result<Tips, String>> {
    let target = &config.target;
    let path = slot_path(repo, config, &lease.name);
    // Before the checks, so that `free` notices a commit made since.
    let tips = tips(repo, config, lease)?;
    let is_clean = tips.worktree.is_none()
        || clean::is_clean(&path, lease.sha.len() / 2)
        || git::git(&path, &["status", "--porcelain"])?.is_empty();
    if !is_clean {
        return Ok(Err("it has uncommitted or untracked files".into()));
    }
    let Some(branch) = tips.branch.as_deref().filter(|tip| landed != Some(*tip)) else { return Ok(Ok(tips)) };
    let pending = git::unlanded(repo, target, branch, &[])?.len();
    Ok(if pending == 0 { Ok(tips) } else { Err(format!("{pending} commits of {} are not on {target}", lease.value.task)) })
}

/// Returns the worktree to the pool: detached, the task branch deleted. `start` brings the files up to date.
/// False: nothing is done, because there was a commit after the look at the `tips`.
pub fn free(repo: &Repo, config: &Config, lease: &Entry<Lease>, tips: &Tips) -> Result<bool> {
    let task = &lease.value.task;
    let path = slot_path(repo, config, &lease.name);
    let mut dir = &repo.root;
    let mut lines = vec![];
    if let Some(head) = &tips.worktree {
        dir = &path;
        // Git refuses to do this together with the branch that HEAD is on. After a run that was cut short
        // between the two the next one starts over.
        lines.extend(["start".into(), "option no-deref".into(), format!("update HEAD {head} {head}"), "commit".into()]);
    }
    lines.push("start".to_string());
    lines.extend(tips.branch.as_ref().map(|tip| format!("delete refs/heads/{task} {tip}")));
    lines.extend([del(&format!("wt/{}", lease.name), &lease.sha), "commit".into()]);
    let freed = git::tx_in(dir, &lines)?;
    if freed && config_names(repo, task) {
        // As `git branch -D` does. A later task of this name would get the upstream of this one.
        repo.try_git(&["config", "--remove-section", &format!("branch.{task}")])?;
    }
    Ok(freed)
}

fn config_names(repo: &Repo, branch: &str) -> bool {
    std::fs::read_to_string(repo.common.join("config")).is_ok_and(|config| config.contains(&format!("[branch \"{branch}\"]")))
}

pub fn release(repo: &Repo, config: &Config, task: &str, force: bool) -> Result<Value> {
    let snap = Snapshot::load(repo)?;
    let leases: Vec<Entry<Lease>> = snap.list("wt/")?;
    let Some(lease) = leases.iter().find(|lease| lease.value.task == task) else {
        bail!("no leased worktree for task {task}");
    };
    let mut reply = json!({ "released": task, "worktree": slot_path(repo, config, &lease.name) });
    let tips = match settled(repo, config, lease, None)? {
        Ok(tips) => tips,
        Err(reason) if !force => {
            bail!("{task} is kept: {reason}. Land it, or take it out of the worktree with: git airfield release {task} --force");
        }
        Err(_) => {
            let kept = keep(repo, config, lease)?;
            reply["next"] = json!([format!("git branch {task} {kept}   # brings the work back")]);
            reply["kept"] = json!(kept);
            self::tips(repo, config, lease)?
        }
    };
    if !free(repo, config, lease, &tips)? {
        bail!("{task} is kept: there was a commit just now");
    }
    Ok(reply)
}

/// Moves the task's commits and uncommitted files out of the worktree, into refs/runway/kept/<task>.
fn keep(repo: &Repo, config: &Config, lease: &Entry<Lease>) -> Result<String> {
    let path = slot_path(repo, config, &lease.name);
    let name = format!("{NS}kept/{}", lease.value.task);
    let mut commit = branch_tip(repo, &lease.value.task)?;
    if path.join(".git").exists() {
        git::git(&path, &["add", "--all"])?;
        let tree = git::git(&path, &["write-tree"])?;
        let made = git::run(&path, &["commit-tree", &tree, "-p", "HEAD", "-m", "uncommitted files at release"], &git::IDENT, None)?;
        if !made.ok() {
            bail!("git commit-tree failed: {}", made.stderr.trim());
        }
        commit = Some(made.stdout.trim().to_string());
    }
    let commit = commit.with_context(|| format!("nothing to keep for {}", lease.value.task))?;
    repo.git(&["update-ref", &name, &commit])?;
    if path.join(".git").exists() {
        // The snapshot has the files that were untracked, and so has the index: this deletes them.
        git::git(&path, &["checkout", "--quiet", "--force", "--detach", &config.target])?;
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;

    #[test]
    fn a_commit_after_the_last_look_keeps_the_task() {
        let dir = std::env::temp_dir().join(format!("runway-late-commit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for args in [&["init", "-q", "-b", "main"][..], &["config", "user.name", "T"], &["config", "user.email", "t@example.com"]] {
            git::git(&dir, args).unwrap();
        }
        std::fs::write(dir.join(config::FILE), config::STARTER).unwrap();
        git::git(&dir, &["add", config::FILE]).unwrap();
        git::git(&dir, &["commit", "-q", "-m", "init"]).unwrap();
        let repo = Repo::discover(&dir).unwrap();
        let config = config::load(&repo).unwrap();
        start(&repo, &config, "job", "me", None, None).unwrap();
        let leases = || Snapshot::load(&repo).unwrap().list::<Lease>("wt/").unwrap();
        let seen = settled(&repo, &config, &leases()[0], None).unwrap().unwrap();
        let wt = slot_path(&repo, &config, "slot-1");
        git::git(&wt, &["commit", "-q", "--allow-empty", "-m", "late"]).unwrap();

        assert!(!free(&repo, &config, &leases()[0], &seen).unwrap());
        assert_eq!((leases().len(), git::current_branch(&wt).unwrap().as_deref()), (1, Some("job")));
        assert_eq!(git::git(&dir, &["log", "-1", "--format=%s", "job"]).unwrap(), "late");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
