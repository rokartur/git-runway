use crate::add::{self, Request};
use crate::git::{self, Repo};
use crate::{include, remove};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};

const PLACE: &str = ".claude/worktrees";

/// The hooks that Claude Code calls instead of making and removing worktrees itself.
/// `worktree-cleanup` is for a person: Claude Code leaves the worktrees of its subagents behind.
pub fn run(name: &str) -> Result<i32> {
    if name == "worktree-cleanup" {
        return cleanup();
    }
    let input: Value = serde_json::from_reader(std::io::stdin()).context("the hook's input is not JSON")?;
    match name {
        "worktree-create" => println!("{}", create(&input)?.display()),
        "worktree-remove" => {
            let path = Path::new(input["worktree_path"].as_str().context("no worktree_path in the hook's input")?);
            if let Some(kept) = remove(&Repo::discover(path)?, path)? {
                eprintln!("{kept}");
            }
        }
        _ => bail!("no hook {name}"),
    }
    Ok(0)
}

/// The checkout that Claude Code was started in, or else the one at `dir`.
fn project(dir: Option<&str>) -> Result<Repo> {
    let dirs = [std::env::var("CLAUDE_PROJECT_DIR").ok(), dir.map(String::from)];
    dirs.iter().flatten().find_map(|dir| Repo::discover(Path::new(dir)).ok()).context("no git checkout at CLAUDE_PROJECT_DIR or cwd")
}

/// Makes `.claude/worktrees/<name>` on the branch `worktree-<name>`, as Claude Code does without the hook.
fn create(input: &Value) -> Result<PathBuf> {
    let name = input["name"].as_str().context("no name in the hook's input")?;
    ensure!(is_inside(name), "{name:?} cannot be the name of a worktree");
    let repo = project(input["cwd"].as_str())?;
    let dir = repo.root.join(PLACE);
    let place = dir.join(name);
    if place.is_dir() && git::worktrees(&repo)?.iter().any(|wt| wt.path == place) {
        return Ok(place);
    }
    std::fs::create_dir_all(&dir)?;
    ensure!(dir.canonicalize()? == dir, "{} goes through a symlink, which Claude Code refuses", dir.display());

    let settings = settings(&repo.root);
    let setting = |key: &str| settings.iter().map(|file| &file["worktree"][key]).find(|value| !value.is_null()).cloned().unwrap_or_default();
    let mut commit = "HEAD".to_string();
    if setting("baseRef") != "head" {
        let default = repo.try_git(&["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])?.stdout.trim().to_string();
        if !default.is_empty() && repo.try_git(&["rev-parse", "--verify", "--quiet", &default])?.ok() {
            commit = default;
        }
    }
    let request = Request {
        options: vec!["-b".into(), format!("worktree-{name}")],
        place: place.clone(),
        commit: Some(commit),
        include: include::listed(&repo, &repo.root)?,
        sparse: paths(&setting("sparsePaths")),
    };
    for (path, why) in add::create(&repo, &request)?.1 {
        eprintln!("{path} is not included: {why}");
    }
    for path in paths(&setting("symlinkDirectories")) {
        let (from, to) = (repo.root.join(&path), place.join(&path));
        let parent = to.parent().and_then(|dir| dir.canonicalize().ok());
        if from.exists() && to.symlink_metadata().is_err() && parent.is_some_and(|dir| dir.starts_with(&place)) {
            std::os::unix::fs::symlink(from, to)?;
        } else {
            eprintln!("{path} is not linked: it is missing, or already in the worktree, or the directory it belongs in is not");
        }
    }
    Ok(place)
}

/// Removes a worktree without changes, and its branch when that is merged. Some: the branch stays, and why.
fn remove(repo: &Repo, path: &Path) -> Result<Option<String>> {
    let branch = git::current_branch(path)?;
    let name = path.to_str().context("non-utf8 worktree path")?;
    if !remove::remove(repo, path, 0)? {
        git::git(&repo.common, &["worktree", "remove", name]).with_context(|| format!("{name} stays: commit or drop its changes, or unlock it"))?;
    }
    let Some(branch) = branch.filter(|branch| branch.starts_with("worktree-")) else { return Ok(None) };
    let deleted = git::run(&repo.common, &["branch", "--delete", &branch], &[], None)?;
    Ok((!deleted.ok()).then(|| format!("the branch {branch} stays: {}", deleted.stderr.trim())))
}

fn cleanup() -> Result<i32> {
    let repo = project(Some("."))?;
    let (mut removed, mut kept) = (vec![], vec![]);
    for wt in git::worktrees(&repo)?.into_iter().filter(|wt| wt.path.starts_with(repo.root.join(PLACE))) {
        match remove(&repo, &wt.path) {
            Ok(note) => removed.push(json!({ "worktree": wt.path, "note": note })),
            Err(error) => kept.push(json!({ "worktree": wt.path, "why": format!("{error:#}") })),
        }
    }
    println!("{}", json!({ "removed": removed, "kept": kept }));
    Ok(i32::from(!kept.is_empty()))
}

/// Claude Code's settings files, the one that wins first.
fn settings(root: &Path) -> Vec<Value> {
    let managed = if cfg!(target_os = "macos") { "/Library/Application Support/ClaudeCode" } else { "/etc/claude-code" };
    let user = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).or_else(|| Some(std::env::home_dir()?.join(".claude")));
    let files = [
        Some(Path::new(managed).join("managed-settings.json")),
        Some(root.join(".claude/settings.local.json")),
        Some(root.join(".claude/settings.json")),
        user.map(|dir| dir.join("settings.json")),
    ];
    let mut found = vec![];
    for file in files.into_iter().flatten() {
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        match serde_json::from_str(&text) {
            Ok(settings) => found.push(settings),
            Err(error) => eprintln!("{} is ignored: {error}", file.display()),
        }
    }
    found
}

fn paths(setting: &Value) -> Vec<String> {
    let list = setting.as_array().into_iter().flatten().filter_map(Value::as_str);
    let (inside, outside): (Vec<_>, Vec<_>) = list.map(|path| path.trim_end_matches('/').to_string()).partition(|path| is_inside(path));
    for path in outside {
        eprintln!("{path:?} is ignored: it is not a path in the repository");
    }
    inside
}

fn is_inside(path: &str) -> bool {
    !path.is_empty() && Path::new(path).components().all(|part| matches!(part, Component::Normal(_)))
}
