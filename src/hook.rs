use crate::git::{self, Repo};
use crate::state::Snapshot;
use crate::{cmd, config, drain, remove, spare};
use anyhow::Result;
use serde_json::{json, Value};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const NAMES: [&str; 3] = ["pre-push", "pre-commit", "post-receive"];
const MARK: &str = "# git-airfield managed hook";
/// In the hooks from before the tool had this name.
const OLD_MARK: &str = "# git-runway managed hook";

pub fn dir(repo: &Repo) -> Result<PathBuf> {
    Ok(repo.git(&["rev-parse", "--path-format=absolute", "--git-path", "hooks"])?.into())
}

pub fn installed(dir: &Path, name: &str) -> bool {
    let script = std::fs::read_to_string(dir.join(name));
    script.is_ok_and(|script| script.contains(MARK) || script.contains(OLD_MARK))
}

/// Installs the hooks. A hook someone else wrote is left alone and reported.
pub fn install(repo: &Repo) -> Result<Vec<Value>> {
    let mut report = vec![];
    let dir = dir(repo)?;
    std::fs::create_dir_all(&dir)?;
    for name in NAMES {
        let path = dir.join(name);
        // git runs post-receive inside the git directory with GIT_DIR set to it.
        let call = match name {
            "post-receive" => "(unset GIT_DIR; cd .. && git airfield hook post-receive)".to_string(),
            _ => format!("git airfield hook {name} \"$@\""),
        };
        if path.exists() && !installed(&dir, name) {
            report.push(json!({ "hook": name, "installed": false, "fix": format!("add to {}: {call} || exit 1", path.display()) }));
            continue;
        }
        std::fs::write(&path, format!("#!/bin/sh\n{MARK}\n{call}\n"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        report.push(json!({ "hook": name, "installed": true }));
    }
    Ok(report)
}

/// Removes the hooks this tool wrote. A hook someone else wrote stays.
pub fn uninstall(repo: &Repo) -> Result<Vec<&'static str>> {
    let mut removed = vec![];
    let dir = dir(repo)?;
    for name in NAMES {
        if installed(&dir, name) {
            std::fs::remove_file(dir.join(name))?;
            removed.push(name);
        }
    }
    Ok(removed)
}

/// Runs `git airfield hook <name>` without waiting for it: "refill" for the spare, or "empty-trash".
pub fn in_background(repo: &Repo, name: &str) -> Result<()> {
    drain::in_background(
        Command::new(std::env::current_exe()?)
            .args(["hook", name])
            // Not in a worktree: that can be removed before the work is done.
            .current_dir(&repo.common)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
}

/// The exit code for the git hook `name`: 0 lets git continue.
pub fn run(repo: &Repo, name: &str) -> Result<i32> {
    match name {
        "refill" => return spare::refill(repo).map(|()| 0),
        "empty-trash" => return remove::empty_trash(repo).map(|()| 0),
        _ => {}
    }
    let config = config::load(repo)?;
    let target = &config.target;
    if name == "post-receive" {
        if cmd::intake(repo, &config)? > 0 {
            drain::ensure_drain(repo, &Snapshot::load(repo)?)?;
        }
        return Ok(0);
    }
    if name == "pre-commit" {
        if git::current_branch(&repo.root)?.as_deref() != Some(target) {
            return Ok(0);
        }
        eprintln!("git-airfield: {target} only moves through the queue.");
        eprintln!("  git airfield start <task>, commit there, git airfield submit --wait");
        eprintln!("  bypass once: git commit --no-verify");
        return Ok(1);
    }
    // Without a push remote the queue never pushes, so pushing the target by hand is the only way.
    if name != "pre-push" || config.push.is_none() || std::env::var_os("RUNWAY_DRAIN").is_some() {
        return Ok(0);
    }
    let mut pushed = String::new();
    std::io::stdin().read_to_string(&mut pushed)?;
    let target_ref = format!("refs/heads/{target}");
    if !pushed.lines().any(|line| line.split(' ').nth(2) == Some(&target_ref)) {
        return Ok(0);
    }
    eprintln!("git-airfield: {target} is pushed by the queue after its gates pass.");
    eprintln!("  git airfield submit --wait");
    eprintln!("  bypass once: git push --no-verify");
    Ok(1)
}
