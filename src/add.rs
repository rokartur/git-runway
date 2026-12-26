use crate::git::{self, Repo, Worktree};
use crate::share::{self, trace};
use crate::{hook, include, spare};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// Git config: the directory for worktrees made without a path. `adopt` sets it.
pub const DIR: &str = "airfield.worktreesDir";

const FLAGS: [&str; 11] = [
    "--detach",
    "--force",
    "--guess-remote",
    "--lock",
    "--no-guess-remote",
    "--no-lock",
    "--no-relative-paths",
    "--no-track",
    "--quiet",
    "--relative-paths",
    "--track",
];

/// A worktree to make.
#[derive(Default)]
pub struct Request {
    /// For `git worktree add`, without the path and the commit.
    pub options: Vec<String>,
    pub place: PathBuf,
    pub commit: Option<String>,
    /// Ignored files and directories to clone along, as `include::check` and `include::listed` name them.
    pub include: Vec<String>,
    /// Directories of a sparse checkout. Empty: every file.
    pub sparse: Vec<String>,
}

/// `git airfield add`. None: git has to do this one alone.
pub fn add(repo: &Repo, args: &[String]) -> Result<Option<Value>> {
    let Some((mut request, branch)) = parse(args)? else { return Ok(None) };
    // Without any commit git makes a branch without one, as with `--orphan`.
    if request.commit.is_none() && repo.head.is_none() {
        return Ok(None);
    }
    if request.place.as_os_str().is_empty() {
        request.place = default_place(repo, &branch.context("name a path, or a branch with -b")?)?;
    }
    let occupied = std::fs::read_dir(&request.place).map_or_else(|_| request.place.symlink_metadata().is_ok(), |mut dir| dir.next().is_some());
    // Git looks at the path only after it made the branch, and would leave that behind.
    ensure!(!occupied, "{} already exists", request.place.display());
    let source = source(repo)?;
    request.include = include::check(&source, &request.include)?;
    request.include.extend(include::listed(repo, &source)?);
    request.include.sort();
    request.include.dedup();

    watch_signals()?;
    let (wt, skipped) = create(repo, &request)?;
    Ok(Some(json!({
        "worktree": wt.path,
        "branch": wt.branch,
        "skipped": skipped.iter().map(|(path, why)| json!({ "path": path, "why": why })).collect::<Vec<_>>(),
        "next": [format!("cd {}", wt.path.display())],
    })))
}

/// The request and the branch it creates. None: it has no checkout, or an option this tool does not know.
fn parse(args: &[String]) -> Result<Option<(Request, Option<String>)>> {
    let mut request = Request::default();
    let mut branch = None;
    let mut positional = vec![];
    let mut left = args.iter();
    while let Some(arg) = left.next() {
        let mut value = || left.next().with_context(|| format!("{arg} needs a value"));
        if arg == "--" {
            positional.extend(left.by_ref());
        } else if arg == "-" || !arg.starts_with('-') {
            positional.push(arg);
        } else if arg == "--include" {
            request.include.push(value()?.clone());
        } else if let Some(path) = arg.strip_prefix("--include=") {
            request.include.push(path.to_string());
        } else if arg == "--reason" {
            request.options.extend([arg.clone(), value()?.clone()]);
        } else if FLAGS.contains(&arg.as_str()) || arg.starts_with("--reason=") {
            request.options.push(arg.clone());
        } else if arg != "--checkout" {
            // A cluster such as `-fb name` ends at the option that takes a value.
            let (flags, name) = arg[1..].split_once(['b', 'B']).map_or((&arg[1..], None), |(flags, name)| (flags, Some(name)));
            if !flags.chars().all(|flag| "dfq".contains(flag)) {
                ensure!(request.include.is_empty(), "--include does not go with {arg}");
                return Ok(None);
            }
            request.options.push(arg.clone());
            if name == Some("") {
                request.options.push(value()?.clone());
                branch = request.options.last().cloned();
            } else if let Some(name) = name {
                branch = Some(name.to_string());
            }
        }
    }
    if positional.len() > 2 {
        bail!("too many arguments: {}", positional[2]);
    }
    if let Some(path) = positional.first() {
        request.place = std::path::absolute(path)?;
    }
    request.commit = positional.get(1).map(|commit| commit.to_string());
    Ok(Some((request, branch)))
}

/// Runs `git worktree <args>` as it is.
pub fn pass_to_git(args: &[String]) -> Result<i32> {
    git::show(Path::new("."), &[&["worktree".to_string()], args].concat())
}

fn default_place(repo: &Repo, branch: &str) -> Result<PathBuf> {
    let name = branch.replace('/', "-");
    let set = repo.try_git(&["config", "--type=path", "--get", DIR])?;
    if set.ok() {
        return Ok(Path::new(set.stdout.trim_end_matches('\n')).join(name));
    }
    let main = git::worktrees(repo)?.swap_remove(0).path;
    let project = main.file_name().context("the main checkout has no name")?.to_string_lossy();
    Ok(main.with_file_name(format!("{project}-{name}")))
}

/// The checkout that the command runs in. In a bare repository: the first one there is.
pub fn source(repo: &Repo) -> Result<PathBuf> {
    if repo.root != repo.common {
        return Ok(repo.root.clone());
    }
    let first = git::worktrees(repo)?.into_iter().map(|wt| wt.path).find(|path| path.join(".git").exists());
    Ok(first.unwrap_or_else(|| repo.root.clone()))
}

/// Makes the worktree as `git worktree add` does, but with clones of the files that another checkout has.
/// Also returns the ignored files it left out, each with the reason.
pub fn create(repo: &Repo, request: &Request) -> Result<(Worktree, Vec<(String, String)>)> {
    let source = source(repo)?;
    // The spare becomes the directory of the worktree, but not in the place of one that somebody made.
    let spare = if request.sparse.is_empty() && !request.place.exists() { spare::hold(repo) } else { None };

    let mut args = vec!["worktree", "add", "--no-checkout"];
    args.extend(request.options.iter().map(String::as_str));
    args.extend(["--", request.place.to_str().context("non-utf8 worktree path")?]);
    args.extend(request.commit.as_deref());
    repo.git(&args)?;
    trace("git worktree add --no-checkout");
    forget_caller()?;
    let place = request.place.canonicalize()?;
    let (made, others): (Vec<_>, Vec<_>) = git::worktrees(repo)?.into_iter().partition(|wt| wt.path == place);
    let made = made.into_iter().next().with_context(|| format!("git does not list {}", place.display()))?;
    let wt = Repo::at(place, repo.common.clone());

    let fill = || -> Result<(String, Vec<(String, String)>)> {
        if !request.sparse.is_empty() {
            let mut args = vec!["sparse-checkout", "set", "--cone", "--"];
            args.extend(request.sparse.iter().map(String::as_str));
            wt.git(&args)?;
        }
        let settings = share::settings(&wt.root)?;
        let taken = match &spare {
            Some((_, at)) if !share::converts(&settings) => spare::take(&wt, at, &made.head)?,
            _ => false,
        };
        if !taken {
            let mut donors: Vec<PathBuf> = others.into_iter().map(|wt| wt.path).filter(|path| spare.is_some() || *path != spare::path(repo)).collect();
            // The first of equally near donors is the one that is used.
            donors.sort_by_key(|path| *path != source);
            share::fill(&wt.root, &made.head, &donors, &settings)?;
        }
        Ok((settings, include::place(&wt, &source, &wt.root, &request.include)?))
    };
    let filled = fill();
    if spare.is_some() {
        // It is gone, or its branch may have moved on.
        hook::in_background(repo, "refill")?;
    }
    if filled.is_err() || interrupted() {
        // What went wrong matters more than a failed removal.
        let _ = git::git(&wt.common, &["worktree", "remove", "--force", "--force", &wt.root.to_string_lossy()]);
        filled?;
        bail!("interrupted: {} is removed", wt.root.display());
    }
    let (settings, skipped) = filled?;

    // A relative path, as husky sets it, is one in the checkout that the command runs in.
    let hooks = if settings.contains("core.hookspath ") { wt.git(&["config", "--type=path", "--get", "core.hooksPath"])? } else { String::new() };
    let hooks_path = format!("core.hooksPath={}", source.join(&hooks).display());
    let mut args = if hooks.is_empty() { vec![] } else { vec!["-c", &hooks_path] };
    let none = "0".repeat(made.head.len());
    args.extend(["hook", "run", "--ignore-missing", "post-checkout", "--", &none, &made.head, "1"]);
    let code = git::show(&wt.root, &args)?;
    ensure!(code == 0, "{} is ready, but the post-checkout hook failed with exit code {code}", wt.root.display());
    trace("post-checkout hook");
    Ok((made, skipped))
}

/// Inside a hook or an alias git names its repository and index in variables. With those the commands for
/// another worktree would act on the checkout they came from.
pub fn forget_caller() -> Result<()> {
    // `git airfield` itself sets only this one.
    let is_git = |name: &std::ffi::OsStr| name.as_encoded_bytes().starts_with(b"GIT_") && name != "GIT_EXEC_PATH";
    if !std::env::vars_os().any(|(name, _)| is_git(&name)) {
        return Ok(());
    }
    let names = git::git(Path::new("."), &["rev-parse", "--local-env-vars"])?;
    for name in names.lines().filter(|name| !name.starts_with("GIT_CONFIG")) {
        std::env::remove_var(name);
    }
    Ok(())
}

static STOP: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// From here on a signal does not end the process, it asks it to stop and to clean up.
pub fn watch_signals() -> Result<()> {
    let stop = STOP.get_or_init(Arc::default);
    for signal in [SIGHUP, SIGINT, SIGQUIT, SIGTERM] {
        signal_hook::flag::register(signal, stop.clone())?;
    }
    Ok(())
}

pub fn interrupted() -> bool {
    STOP.get().is_some_and(|stop| stop.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn reads_the_options_of_git_worktree_add() {
        let read = |line: &str| parse(&line.split(' ').map(String::from).collect::<Vec<_>>()).unwrap();
        let (request, branch) = read("--lock --reason why -fb new/x --include .env /tmp/x main --include=a/b").unwrap();
        assert_eq!(branch.as_deref(), Some("new/x"));
        assert_eq!(request.options, ["--lock", "--reason", "why", "-fb", "new/x"]);
        assert_eq!((request.place.to_str(), request.commit.as_deref()), (Some("/tmp/x"), Some("main")));
        assert_eq!(request.include, [".env", "a/b"]);
        assert_eq!(read("-qBnew").unwrap().1.as_deref(), Some("new"));
        assert_eq!(read("-d -- /tmp/-x -").unwrap().0.commit.as_deref(), Some("-"));

        for alone in ["--no-checkout /tmp/x", "--orphan /tmp/x", "--det /tmp/x", "-xb new"] {
            assert!(read(alone).is_none(), "{alone}");
        }
        for bad in ["a b c", "-b", "--include .env --orphan"] {
            assert!(parse(&bad.split(' ').map(String::from).collect::<Vec<_>>()).is_err(), "{bad}");
        }
    }
}
