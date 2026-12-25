use crate::config::Config;
use crate::git::{self, Repo};
use crate::include;
use crate::state::{del, meta, now, put, Entry, Lease, Snapshot, NS};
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
    if !repo.try_git(&["check-ref-format", "--branch", task])?.ok() {
        bail!("{task:?} is not a valid branch name");
    }
    if repo.try_git(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{task}")])?.ok() {
        bail!("branch {task} already exists: pick another task name");
    }
    let parent = from.unwrap_or(&config.target);
    let Some(base) = branch_tip(repo, parent)? else { bail!("no branch {parent} to start from") };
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
        // Without this a failed checkout would keep the slot leased forever.
        repo.git(&["update-ref", "-d", &format!("{}wt/{slot}", crate::state::NS)])?;
    }
    prepared?;
    Ok(started(repo, config, &slot, &lease, true))
}

fn prepare(repo: &Repo, config: &Config, base: &str, slot: &str, task: &str) -> Result<()> {
    let path = slot_path(repo, config, slot);
    git::checkout_clean(repo, &path, base, config.worktree_cmd.as_deref(), include::listed(&repo.root)?)?;
    git::git(&path, &["checkout", "--quiet", "-b", task])?;
    Ok(())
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

/// Why the leased worktree must not be recycled yet, or None when nothing would be lost.
/// Why the task's worktree cannot be recycled. `landed` is the head of its item that just
/// landed: a stacked branch at that head still holds its parent's commits, which is fine.
pub fn busy(repo: &Repo, config: &Config, lease: &Entry<Lease>, landed: Option<&str>) -> Result<Option<String>> {
    let target = &config.target;
    let path = slot_path(repo, config, &lease.name);
    if path.join(".git").exists() && !git::git(&path, &["status", "--porcelain"])?.is_empty() {
        return Ok(Some("it has uncommitted or untracked files".into()));
    }
    let Some(tip) = branch_tip(repo, &lease.value.task)? else { return Ok(None) };
    if landed == Some(tip.as_str()) {
        return Ok(None);
    }
    let pending = git::unlanded(repo, target, &tip, &[])?.len();
    Ok((pending > 0).then(|| format!("{pending} commits of {} are not on {target}", lease.value.task)))
}

/// Returns the worktree to the pool: detached at the target, task branch deleted.
pub fn free(repo: &Repo, config: &Config, lease: &Entry<Lease>) -> Result<()> {
    let path = slot_path(repo, config, &lease.name);
    if path.join(".git").exists() {
        git::git(&path, &["checkout", "--quiet", "--detach", "--force", &config.target])?;
        git::git(&path, &["clean", "--quiet", "-fd"])?;
    }
    repo.try_git(&["branch", "--quiet", "-D", "--", &lease.value.task])?;
    git::tx(repo, &[del(&format!("wt/{}", lease.name), &lease.sha)])?;
    Ok(())
}

pub fn release(repo: &Repo, config: &Config, task: &str, force: bool) -> Result<Value> {
    let snap = Snapshot::load(repo)?;
    let leases: Vec<Entry<Lease>> = snap.list("wt/")?;
    let Some(lease) = leases.iter().find(|lease| lease.value.task == task) else {
        bail!("no leased worktree for task {task}");
    };
    let mut reply = json!({ "released": task, "worktree": slot_path(repo, config, &lease.name) });
    if let Some(reason) = busy(repo, config, lease, None)? {
        if !force {
            bail!("{task} is kept: {reason}. Land it, or take it out of the worktree with: git airfield release {task} --force");
        }
        let kept = keep(repo, config, lease)?;
        reply["next"] = json!([format!("git branch {task} {kept}   # brings the work back")]);
        reply["kept"] = json!(kept);
    }
    free(repo, config, lease)?;
    Ok(reply)
}

/// Snapshots the task's commits and uncommitted files into refs/runway/kept/<task>.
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
    Ok(name)
}
