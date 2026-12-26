use crate::add::{self, Request};
use crate::{clean, include};
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

pub struct Repo {
    pub root: PathBuf,
    pub common: PathBuf,
    /// The commit that was checked out when the command started. None: there is no commit yet.
    pub head: Option<String>,
    remote: OnceLock<Option<String>>,
}

pub struct Out {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

pub struct Worktree {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
}

pub enum Replay {
    Tip { sha: String, tree: String },
    Conflict(Vec<String>),
}

pub struct Commit {
    sha: String,
    parent: String,
    tree: String,
    /// Author name, email, date, then the committer's.
    ident: [String; 6],
    message: String,
}

impl Repo {
    pub fn discover(dir: &Path) -> Result<Repo> {
        let out = run(dir, &["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir", "HEAD"], &[], None)?;
        // Without a commit git fails at HEAD, after it has printed the paths.
        let lines: Vec<&str> = out.stdout.lines().collect();
        let [root, common, head] = lines[..] else { bail!("not inside a git worktree: {}", out.stderr.trim()) };
        Ok(Repo { head: out.ok().then(|| head.to_string()), ..Repo::at(root.into(), common.into()) })
    }

    /// Also from a bare repository or a git directory, which has no root: there it is the git directory.
    pub fn discover_bare(dir: &Path) -> Result<Repo> {
        Repo::discover(dir).or_else(|_| {
            let common = git(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).context("not inside a git repository")?;
            let repo = Repo::at(common.clone().into(), common.into());
            let head = repo.try_git(&["rev-parse", "--verify", "--quiet", "HEAD"])?;
            Ok(Repo { head: head.ok().then(|| head.stdout.trim().to_string()), ..repo })
        })
    }

    pub fn at(root: PathBuf, common: PathBuf) -> Repo {
        Repo { root, common, head: None, remote: OnceLock::new() }
    }

    /// The runner this clone follows (`git config runway.remote <name>`): its queue is the
    /// one this clone's commands read and file requests with.
    pub fn remote(&self) -> Option<&str> {
        let read = || {
            let out = run(&self.root, &["config", "--get", "runway.remote"], &[], None).ok()?;
            out.ok().then(|| out.stdout.trim().to_string())
        };
        self.remote.get_or_init(read).as_deref()
    }

    pub fn main_root(&self) -> PathBuf {
        self.common.parent().unwrap_or(&self.common).to_path_buf()
    }

    pub fn runway_dir(&self) -> PathBuf {
        self.common.join("runway")
    }

    pub fn git(&self, args: &[&str]) -> Result<String> {
        git(&self.root, args)
    }

    pub fn try_git(&self, args: &[&str]) -> Result<Out> {
        run(&self.root, args, &[], None)
    }
}

pub fn run(dir: &Path, args: &[&str], envs: &[(&str, &str)], stdin: Option<&str>) -> Result<Out> {
    let mut child = Command::new(program())
        .arg("-C")
        .arg(dir)
        .args(args)
        .envs(envs.iter().copied())
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run git")?;
    let pipe = child.stdin.take();
    let out = std::thread::scope(|scope| {
        if let Some((mut pipe, input)) = pipe.zip(stdin) {
            // Git can answer before it has read everything. Written from here, two full pipes would wait for each other.
            scope.spawn(move || pipe.write_all(input.as_bytes()));
        }
        child.wait_with_output()
    })?;
    Ok(Out {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// Runs git with the output on this terminal. Returns its exit code.
pub fn show<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<i32> {
    let status = Command::new(program()).arg("-C").arg(dir).args(args).status().context("failed to run git")?;
    Ok(status.code().unwrap_or(1))
}

// macOS /usr/bin/git is an xcrun shim that adds about 6 ms to every call: find the real binary once.
fn program() -> &'static Path {
    static PROGRAM: OnceLock<PathBuf> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        let exec_path = std::env::var("GIT_EXEC_PATH").ok().or_else(|| {
            let out = Command::new("git").arg("--exec-path").output().ok()?;
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        });
        exec_path.map(|dir| Path::new(&dir).join("git")).filter(|path| path.is_file()).unwrap_or_else(|| "git".into())
    })
}

pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = run(dir, args, &[], None)?;
    if !out.ok() {
        bail!("git {} failed: {}", args.join(" "), out.stderr.trim());
    }
    Ok(out.stdout.trim_end().to_string())
}

/// Applies ref updates atomically. Ok(false) means a compare-and-swap lost: reload and retry.
pub fn tx(repo: &Repo, lines: &[String]) -> Result<bool> {
    tx_in(&repo.root, lines)
}

/// The same from the worktree `dir`, whose HEAD the updates can then name.
pub fn tx_in(dir: &Path, lines: &[String]) -> Result<bool> {
    let out = run(dir, &["update-ref", "--stdin"], &[], Some(&(lines.join("\n") + "\n")))?;
    if out.ok() {
        return Ok(true);
    }
    let lost = ["cannot lock ref", "already exists", "but expected"];
    if lost.iter().any(|m| out.stderr.contains(m)) {
        return Ok(false);
    }
    bail!("git update-ref failed: {}", out.stderr.trim())
}

/// For commits this tool writes itself: they must not need a configured user.
pub const IDENT: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "git-airfield"),
    ("GIT_AUTHOR_EMAIL", "git-airfield@localhost"),
    ("GIT_COMMITTER_NAME", "git-airfield"),
    ("GIT_COMMITTER_EMAIL", "git-airfield@localhost"),
];

/// A commit whose message is `json`. With `pin`, the commit keeps that sha reachable.
pub fn meta_commit(repo: &Repo, json: &str, pin: Option<&str>) -> Result<String> {
    let tree = match pin {
        Some(sha) => format!("{sha}^{{tree}}"),
        None => {
            let empty = run(&repo.root, &["mktree"], &[], Some(""))?;
            empty.stdout.trim().to_string()
        }
    };
    let mut args = vec!["commit-tree", tree.as_str()];
    if let Some(sha) = pin {
        args.extend(["-p", sha]);
    }
    let out = run(&repo.root, &args, &IDENT, Some(json))?;
    if !out.ok() {
        bail!("git commit-tree failed: {}", out.stderr.trim());
    }
    Ok(out.stdout.trim().to_string())
}

pub fn is_ancestor(repo: &Repo, ancestor: &str, descendant: &str) -> Result<bool> {
    Ok(repo.try_git(&["merge-base", "--is-ancestor", ancestor, descendant])?.ok())
}

/// Files that differ in `git diff <range>`.
pub fn changed(repo: &Repo, range: &[&str]) -> Result<Vec<String>> {
    // -z: without it git quotes non-ASCII names and no `paths` glob would match them.
    let mut args = vec!["diff", "--name-only", "-z"];
    args.extend(range);
    let out = repo.git(&args)?;
    Ok(out.split('\0').filter(|file| !file.is_empty()).map(String::from).collect())
}

/// Commits of `head`, above every one of `cuts`, whose patch is not on `tip` yet, oldest first.
pub fn unlanded(repo: &Repo, tip: &str, head: &str, cuts: &[String]) -> Result<Vec<String>> {
    let cherry = |limit: Option<&str>| -> Result<Vec<String>> {
        let mut args = vec!["cherry", tip, head];
        args.extend(limit);
        Ok(repo.git(&args)?.lines().filter_map(|l| l.strip_prefix("+ ")).map(String::from).collect())
    };
    let mut left = cherry(None)?;
    for cut in cuts {
        let above = cherry(Some(cut))?;
        left.retain(|sha| above.contains(sha));
    }
    Ok(left)
}

/// For each head, its commits that `target` lacks, oldest first, read with one `git log`.
/// A commit whose change is on `target` under another sha is left out, as `git cherry` does.
/// The walk from a head stops at one of its `cuts`: below it is the work of a stack parent.
pub fn pending(repo: &Repo, target: &str, heads: &[(&str, Vec<&str>)]) -> Result<Vec<Vec<Commit>>> {
    // With no revision on stdin `git log` would walk HEAD.
    if heads.is_empty() {
        return Ok(vec![]);
    }
    let ranges: String = heads.iter().map(|(head, _)| format!("{target}...{head}\n")).collect();
    let format = "--format=%m%n%H%n%P%n%T%n%an%n%ae%n%aI%n%cn%n%ce%n%cI%n%B";
    let out = run(&repo.root, &["log", "-z", "--stdin", "--cherry-mark", "--right-only", format], &[], Some(&ranges))?;
    if !out.ok() {
        bail!("git log failed: {}", out.stderr.trim());
    }
    let mut found = HashMap::new();
    for record in out.stdout.split('\0').filter(|record| !record.is_empty()) {
        let field: Vec<&str> = record.splitn(11, '\n').collect();
        found.insert(field[1], field);
    }
    let mut lists = vec![];
    for (head, cuts) in heads {
        let mut list = vec![];
        let mut at = *head;
        // A root or a merge has no single parent in `found`: the walk ends and `replay` reports it.
        while let Some(field) = found.get(at).filter(|_| !cuts.contains(&at)) {
            if field[0] != "=" {
                list.push(Commit {
                    sha: field[1].to_string(),
                    parent: field[2].to_string(),
                    tree: field[3].to_string(),
                    ident: [4, 5, 6, 7, 8, 9].map(|index| field[index].to_string()),
                    message: format!("{}\n", field[10].trim_end()),
                });
            }
            at = field[2];
        }
        list.reverse();
        lists.push(list);
    }
    Ok(lists)
}

/// Applies `commits` on `tip` without a working tree. `tip_tree` is the tree of `tip`.
pub fn replay(repo: &Repo, tip: &str, tip_tree: &str, commits: &[Commit]) -> Result<Replay> {
    let (mut tip, mut tip_tree) = (tip.to_string(), tip_tree.to_string());
    for commit in commits {
        if commit.parent.is_empty() || commit.parent.contains(' ') {
            return Ok(Replay::Conflict(vec![format!("{} is a root or merge commit", commit.sha)]));
        }
        if commit.parent == tip {
            tip = commit.sha.clone();
            tip_tree = commit.tree.clone();
            continue;
        }
        let merge_base = format!("--merge-base={}", commit.parent);
        let merged = repo.try_git(&[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            &merge_base,
            &tip,
            &commit.sha,
        ])?;
        let mut lines = merged.stdout.lines();
        let tree = lines.next().unwrap_or_default().to_string();
        if merged.code == Some(1) {
            return Ok(Replay::Conflict(lines.filter(|l| !l.is_empty()).map(String::from).collect()));
        }
        if !merged.ok() {
            bail!("git merge-tree failed: {}", merged.stderr.trim());
        }
        if tree == tip_tree {
            continue;
        }
        let names = [
            "GIT_AUTHOR_NAME",
            "GIT_AUTHOR_EMAIL",
            "GIT_AUTHOR_DATE",
            "GIT_COMMITTER_NAME",
            "GIT_COMMITTER_EMAIL",
            "GIT_COMMITTER_DATE",
        ];
        let envs: Vec<(&str, &str)> = names.into_iter().zip(commit.ident.iter().map(String::as_str)).collect();
        let new = run(&repo.root, &["commit-tree", &tree, "-p", &tip], &envs, Some(&commit.message))?;
        if !new.ok() {
            bail!("git commit-tree failed: {}", new.stderr.trim());
        }
        tip = new.stdout.trim().to_string();
        tip_tree = tree;
    }
    Ok(Replay::Tip { sha: tip, tree: tip_tree })
}

/// Puts `wt` at `sha`, on `branch` if one is named, with no untracked files; ignored build caches stay warm.
/// A missing worktree is made with `git <add_cmd> add`, or without one with clones of this checkout's files.
/// It gets the ignored files that `include` names, unless it has them.
pub fn checkout_clean(repo: &Repo, wt: &Path, sha: &str, branch: Option<&str>, add_cmd: Option<&str>, include: Vec<String>) -> Result<()> {
    let on = branch.map_or(vec!["--detach"], |branch| vec!["-B", branch]);
    if wt.join(".git").exists() {
        git(wt, &[&["checkout", "--quiet", "--force"], &on[..], &[sha]].concat())?;
        clean::clean(wt, sha.len() / 2)?;
        include::place(repo, &repo.root, wt, &include)?;
        return Ok(());
    }
    repo.git(&["worktree", "prune"])?;
    if wt.exists() {
        std::fs::remove_dir_all(wt)?;
    }
    if let Some(cmd) = add_cmd {
        let path = wt.to_str().context("non-utf8 worktree path")?;
        repo.git(&[cmd, "add", "--quiet", "--detach", "--force", path, sha])?;
        if branch.is_some() {
            git(wt, &[&["checkout", "--quiet"], &on[..]].concat())?;
        }
        return Ok(());
    }
    let options = [&["--quiet", "--force"], &on[..]].concat().into_iter().map(String::from).collect();
    add::create(repo, &Request { options, place: wt.into(), commit: Some(sha.into()), include, sparse: vec![] })?;
    Ok(())
}

pub fn worktrees(repo: &Repo) -> Result<Vec<Worktree>> {
    let out = repo.git(&["worktree", "list", "--porcelain"])?;
    let mut list = vec![];
    for block in out.split("\n\n") {
        let mut wt = Worktree { path: PathBuf::new(), head: String::new(), branch: None };
        for line in block.lines() {
            if let Some(path) = line.strip_prefix("worktree ") {
                // Git keeps the letter case it was given, also where the disk has another.
                wt.path = Path::new(path).canonicalize().unwrap_or(path.into());
            }
            if let Some(head) = line.strip_prefix("HEAD ") {
                wt.head = head.into();
            }
            if let Some(branch) = line.strip_prefix("branch refs/heads/") {
                wt.branch = Some(branch.into());
            }
        }
        if !wt.path.as_os_str().is_empty() {
            list.push(wt);
        }
    }
    Ok(list)
}

pub fn current_branch(dir: &Path) -> Result<Option<String>> {
    let out = run(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"], &[], None)?;
    Ok(out.ok().then(|| out.stdout.trim().to_string()))
}

pub fn short(sha: &str) -> &str {
    &sha[..sha.len().min(8)]
}

#[cfg(test)]
mod tests {
    #[test]
    fn git_may_answer_before_it_has_read_everything() {
        let dir = std::env::temp_dir().join(format!("airfield-pipes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = "n".repeat(50);
        std::fs::write(dir.join(&name), "").unwrap();
        // 500 KB in and 400 KB out: on macOS the pipe and git's buffer hold 64 KB each.
        let out = super::run(&dir, &["hash-object", "--stdin-paths"], &[], Some(&format!("{name}\n").repeat(10_000))).unwrap();
        assert_eq!(out.stdout.lines().count(), 10_000, "{}", out.stderr);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
