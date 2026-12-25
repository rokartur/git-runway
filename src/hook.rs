use crate::git::{self, Repo};
use crate::{cmd, config, drain, spare};
use anyhow::Result;
use serde_json::{json, Value};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

pub const NAMES: [&str; 3] = ["pre-push", "pre-commit", "post-receive"];
const MARK: &str = "# git-airfield managed hook";
/// In the hooks from before the tool had this name.
const OLD_MARK: &str = "# git-runway managed hook";

pub fn path(repo: &Repo, name: &str) -> Result<PathBuf> {
    let hooks = repo.git(&["rev-parse", "--path-format=absolute", "--git-path", "hooks"])?;
    Ok(PathBuf::from(hooks).join(name))
}

pub fn installed(repo: &Repo, name: &str) -> Result<bool> {
    let script = std::fs::read_to_string(path(repo, name)?);
    Ok(script.is_ok_and(|script| script.contains(MARK) || script.contains(OLD_MARK)))
}

/// Installs the hooks. A hook someone else wrote is left alone and reported.
pub fn install(repo: &Repo) -> Result<Vec<Value>> {
    let mut report = vec![];
    for name in NAMES {
        let path = path(repo, name)?;
        // git runs post-receive inside the git directory with GIT_DIR set to it.
        let call = match name {
            "post-receive" => "(unset GIT_DIR; cd .. && git airfield hook post-receive)".to_string(),
            _ => format!("git airfield hook {name} \"$@\""),
        };
        if path.exists() && !installed(repo, name)? {
            report.push(json!({ "hook": name, "installed": false, "fix": format!("add to {}: {call} || exit 1", path.display()) }));
            continue;
        }
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, format!("#!/bin/sh\n{MARK}\n{call}\n"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        report.push(json!({ "hook": name, "installed": true }));
    }
    Ok(report)
}

/// Removes the hooks this tool wrote. A hook someone else wrote stays.
pub fn uninstall(repo: &Repo) -> Result<Vec<&'static str>> {
    let mut removed = vec![];
    for name in NAMES {
        if installed(repo, name)? {
            std::fs::remove_file(path(repo, name)?)?;
            removed.push(name);
        }
    }
    Ok(removed)
}

/// The exit code for the git hook `name`: 0 lets git continue.
pub fn run(repo: &Repo, name: &str) -> Result<i32> {
    if name == "refill" {
        spare::refill(repo)?;
        return Ok(0);
    }
    let config = config::load(repo)?;
    let target = &config.target;
    if name == "post-receive" {
        if cmd::intake(repo, &config)? > 0 {
            drain::ensure_drain(repo)?;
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
