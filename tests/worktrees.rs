mod common;

use common::{command, eventually, git, run, BIN};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

struct Lab {
    base: PathBuf,
    root: PathBuf,
}

impl Drop for Lab {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }
}

/// A repository with a file of every kind that git treats in its own way.
fn lab(name: &str) -> Lab {
    let base = std::env::temp_dir().join(format!("airfield-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("repo")).unwrap();
    let base = base.canonicalize().unwrap();
    let root = base.join("repo");
    git(&root, &["init", "-q", "-b", "main"]);
    for (key, value) in [
        ("user.name", "Test"),
        ("user.email", "test@example.com"),
        ("filter.up.smudge", "tr a-z A-Z"),
        ("filter.up.clean", "tr A-Z a-z"),
    ] {
        git(&root, &["config", key, value]);
    }
    for (path, text) in [
        (".gitattributes", "* text=auto\ncrlf.txt eol=crlf\nident.txt ident\n*.up filter=up\n"),
        (".gitignore", ".env\nnode_modules/\ncache/\n"),
        ("README.md", "readme\n"),
        ("crlf.txt", "one\ntwo\n"),
        ("ident.txt", "$Id$\n"),
        ("src/shout.up", "loud\n"),
        ("src/a.rs", "a\n"),
        ("src/b.rs", "b\n"),
        ("src/deep/c.rs", "c\n"),
        ("src/deep/er/d.rs", "d\n"),
        ("src/deep/er/empty", ""),
        ("docs/ąę ó.md", "utf-8 with a space\n"),
        ("docs/\"quoted\nname", "a name git has to quote\n"),
        ("bin/tool", "#!/bin/sh\n"),
        ("bin/other", "not a program\n"),
    ] {
        write(&root, path, text);
    }
    chmod(&root.join("bin/tool"), 0o755);
    symlink("README.md", root.join("link")).unwrap();
    symlink("../a.rs", root.join("src/deep/link")).unwrap();
    git(&root, &["add", "--all"]);
    git(&root, &["commit", "-q", "-m", "init"]);
    Lab { base, root }
}

fn write(root: &Path, path: &str, text: &str) {
    std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
    std::fs::write(root.join(path), text).unwrap();
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
}

/// The reply and what was written to stderr.
fn airfield_with(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> (i32, Value, String) {
    let (code, stdout, stderr) = run(dir, BIN, args, &[&[("AIRFIELD_TRACE", "1")], envs].concat());
    let json = if code == 2 { stderr.lines().last().unwrap_or_default() } else { &stdout };
    let reply = serde_json::from_str(json).unwrap_or_else(|_| panic!("{args:?} exit {code}: {stdout} {stderr}"));
    (code, reply, stderr)
}

/// Runs a command that has to work.
fn airfield(dir: &Path, args: &[&str]) -> (Value, String) {
    let (code, reply, stderr) = airfield_with(dir, args, &[]);
    assert_eq!(code, 0, "{args:?}: {reply} {stderr}");
    (reply, stderr)
}

fn fails(dir: &Path, args: &[&str], why: &str) {
    let (code, reply, _) = airfield_with(dir, args, &[]);
    assert!(code == 2 && reply["error"].as_str().unwrap().contains(why), "{args:?}: exit {code} {reply}");
}

/// Everything in a worktree but `.git`: the kind and mode, then the bytes or the target of a link.
fn contents(dir: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, found: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_path_buf();
            if name == Path::new(".git") {
                continue;
            }
            let meta = path.symlink_metadata().unwrap();
            let bytes = if meta.is_symlink() {
                std::fs::read_link(&path).unwrap().into_os_string().into_encoded_bytes()
            } else if meta.is_dir() {
                walk(root, &path, found);
                vec![]
            } else {
                std::fs::read(&path).unwrap()
            };
            found.insert(name, (meta.mode(), bytes));
        }
    }
    let mut found = BTreeMap::new();
    walk(dir, dir, &mut found);
    found
}

fn assert_same_as_git(ours: &Path, gits: &Path) {
    let (ours_has, git_has) = (contents(ours), contents(gits));
    let names = |has: &BTreeMap<PathBuf, _>| has.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(&ours_has), names(&git_has));
    for (path, entry) in &git_has {
        assert_eq!(&ours_has[path], entry, "{}", path.display());
    }
    // Neither refreshes the index: a wrong record in it shows up as a change.
    assert_eq!(git(ours, &["diff-files", "--name-only"]), "");
    assert_eq!(git(ours, &["ls-files", "--stage", "-z"]), git(gits, &["ls-files", "--stage", "-z"]));
    assert_eq!(git(ours, &["status", "--porcelain", "--ignored"]), "");
    assert_eq!(git(ours, &["fsck", "--no-dangling"]), "");
}

/// Whether this disk can clone. Where it cannot, the tests still check that git does the work.
fn clones(lab: &Lab) -> bool {
    let (_, trace) = airfield(&lab.root, &["add", "--detach", lab.base.join("probe").to_str().unwrap()]);
    git(&lab.root, &["worktree", "remove", "--force", lab.base.join("probe").to_str().unwrap()]);
    let clones = !trace.contains("cloning is off");
    assert!(clones || !cfg!(target_os = "macos"), "{trace}");
    clones
}

#[test]
fn add_makes_the_worktree_that_git_makes() {
    let lab = lab("parity");
    let clones = clones(&lab);
    // What a clone would bring along from this checkout, and git would not.
    write(&lab.root, "src/a.rs", "A\n");
    std::fs::remove_file(lab.root.join("src/b.rs")).unwrap();
    write(&lab.root, "src/deep/untracked", "mine\n");
    write(&lab.root, "bin/node_modules/x.js", "x\n");
    chmod(&lab.root.join("docs"), 0o700);
    chmod(&lab.root.join("src/deep/er/d.rs"), 0o600);

    git(&lab.root, &["worktree", "add", "-q", "-b", "by-git", "../by-git"]);
    // From a subdirectory: the path is relative to it, as in git.
    let (reply, trace) = airfield(&lab.root.join("docs"), &["add", "-b", "feat/ours", "../../ours"]);
    let ours = lab.base.join("ours");
    assert_eq!((reply["worktree"].as_str(), reply["branch"].as_str()), (ours.to_str(), Some("feat/ours")));
    assert_same_as_git(&ours, &lab.base.join("by-git"));

    if clones {
        // git writes 2 dirty files, 2 links, 3 converted ones and the name that hash-object cannot be told.
        assert!(trace.contains("9 of 17 files"), "{trace}");
        // Git would have given it the time of the checkout.
        let time = |wt: &Path| wt.join("src/deep/er/d.rs").metadata().unwrap().modified().unwrap();
        assert_eq!(time(&ours), time(&lab.root));
    }
    std::fs::write(ours.join("src/deep/c.rs"), "changed\n").unwrap();
    assert_eq!(read(lab.root.join("src/deep/c.rs")), "c\n", "the two worktrees share more than disk space");
}

#[test]
fn whole_directories_are_cloned_in_one_call_and_only_when_every_file_fits() {
    let lab = lab("bulk");
    if !clones(&lab) || !cfg!(target_os = "macos") {
        return;
    }
    let trace = |place: &str, envs: &[(&str, &str)]| {
        let (code, reply, trace) = airfield_with(&lab.root, &["add", "--detach", place], envs);
        assert_eq!(code, 0, "{reply}");
        trace
    };
    // src with all below it, and docs. Both have files that git writes itself over the clones.
    write(&lab.root, "bin/untracked", "mine\n");
    for (place, envs, expected) in [
        ("../a", &[][..], "2 directories and 7 files cloned"),
        ("../b", &[("AIRFIELD_NO_BULK", "1")], "0 directories and 15 files cloned"),
        ("../c", &[("AIRFIELD_NO_CLONE", "1")], "cloning is off"),
    ] {
        let trace = trace(place, envs);
        assert!(trace.contains(expected), "{trace}");
    }
    git(&lab.root, &["worktree", "add", "-q", "--detach", "../by-git"]);
    for ours in ["a", "b", "c"] {
        assert_same_as_git(&lab.base.join(ours), &lab.base.join("by-git"));
    }
}

/// Makes the files an hour older than the index. Git reads a file again that is as new as the index.
fn settle(lab: &Lab) {
    for path in git(&lab.root, &["ls-files", "-z"]).split_terminator('\0').map(|path| lab.root.join(path)) {
        if !path.is_symlink() {
            set_time(&path, -3600);
        }
    }
    git(&lab.root, &["update-index", "--refresh"]);
}

fn set_time(path: &Path, seconds: i64) {
    let now = SystemTime::now();
    let time = if seconds < 0 { now - Duration::from_secs(seconds.unsigned_abs()) } else { now + Duration::from_secs(seconds as u64) };
    std::fs::File::open(path).unwrap().set_modified(time).unwrap();
}

#[test]
fn a_clone_is_read_only_when_git_would_read_the_file_too() {
    let lab = lab("trust");
    if !clones(&lab) {
        return;
    }
    settle(&lab);
    let expect = |place: &str, text: &str| {
        let (_, trace) = airfield(&lab.root, &["add", "--detach", place]);
        assert!(trace.contains(text), "{place}: {trace}");
    };
    // The lab has a filter, and one that keeps the size of a file would not show.
    expect("../filter", " 11 read");
    git(&lab.root, &["config", "--remove-section", "filter.up"]);
    expect("../settled", " 0 read");

    // Another text of the same size and time, as `touch -r` leaves it: only the ctime tells.
    let time = lab.root.join("src/a.rs").metadata().unwrap().modified().unwrap();
    write(&lab.root, "src/a.rs", "x\n");
    std::fs::File::open(lab.root.join("src/a.rs")).unwrap().set_modified(time).unwrap();
    // Newer than the index: a second write in the same moment would not show.
    set_time(&lab.root.join("src/b.rs"), 3600);
    git(&lab.root, &["add", "src/b.rs"]);
    expect("../doubts", " 2 read");
    git(&lab.root, &["worktree", "add", "-q", "--detach", "../by-git"]);
    assert_same_as_git(&lab.base.join("doubts"), &lab.base.join("by-git"));
}

#[test]
fn attributes_come_from_the_commit_and_never_from_the_checkout_that_is_cloned() {
    let lab = lab("stale");
    std::fs::remove_file(lab.root.join("src/shout.up")).unwrap();
    git(&lab.root, &["checkout", "-q", "src/shout.up"]);
    settle(&lab);
    write(&lab.root, ".gitattributes", "* text=auto\n");
    git(&lab.root, &["commit", "-q", "-m", "no filter", ".gitattributes"]);
    // Git does not write a file again when only its attributes change.
    assert_eq!((read(lab.root.join("src/shout.up")).as_str(), git(&lab.root, &["status", "--porcelain"]).as_str()), ("LOUD\n", ""));
    git(&lab.root, &["worktree", "add", "-q", "--detach", "../by-git"]);

    let (_, trace) = airfield(&lab.root, &["add", "--detach", "../clean"]);
    assert_same_as_git(&lab.base.join("clean"), &lab.base.join("by-git"));
    assert!(!clones(&lab) || trace.contains("git checkout-index"), "{trace}");

    write(&lab.root, ".gitattributes", "* text=auto\n*.rs filter=up\n");
    std::fs::remove_file(lab.root.join("src/b.rs")).unwrap();
    airfield(&lab.root, &["add", "--detach", "../edited"]);
    assert_same_as_git(&lab.base.join("edited"), &lab.base.join("by-git"));
}

#[test]
fn clones_come_from_the_nearest_worktree_and_git_writes_the_difference() {
    let lab = lab("nearest");
    let clones = clones(&lab);
    git(&lab.root, &["worktree", "add", "-q", "-b", "old", "../old"]);
    for number in 0..5 {
        write(&lab.root, &format!("src/a{number}.rs"), "new\n");
    }
    write(&lab.root, "src/a.rs", "changed\n");
    git(&lab.root, &["add", "--all"]);
    git(&lab.root, &["commit", "-q", "-m", "next"]);

    let (_, trace) = airfield(&lab.root, &["add", "--detach", "../ours", "old"]);
    git(&lab.root, &["worktree", "add", "-q", "--detach", "../by-git", "old"]);
    assert_same_as_git(&lab.base.join("ours"), &lab.base.join("by-git"));
    let from = format!("files from {}:", lab.base.join("old").display());
    assert!(!clones || trace.contains(&from), "{trace}");
}

#[test]
fn add_takes_the_options_of_git_worktree_add() {
    let lab = lab("options");
    git(&lab.base, &["clone", "-q", "repo", "clone"]);
    let clone = lab.base.join("clone");

    airfield(&clone, &["add", "--no-track", "-b", "alone", "../alone", "origin/main"]);
    airfield(&clone, &["add", "-b", "follows", "../follows", "origin/main"]);
    let upstream = |branch: &str| git(&clone, &["for-each-ref", "--format=%(upstream:short)", &format!("refs/heads/{branch}")]);
    assert_eq!((upstream("alone").as_str(), upstream("follows").as_str()), ("", "origin/main"));

    airfield(&clone, &["add", "--lock", "--reason", "mine", "../named"]);
    assert_eq!(git(&lab.base.join("named"), &["branch", "--show-current"]), "named");
    assert_eq!(read(clone.join(".git/worktrees/named/locked")).trim(), "mine");

    let (code, _, _) = run(&clone, BIN, &["add", "--no-checkout", "--detach", "../empty"], &[]);
    assert_eq!((code, contents(&lab.base.join("empty")).len()), (0, 0));
    let (code, _, _) = run(&clone, BIN, &["new", "--orphan", "-b", "fresh", "../orphan"], &[]);
    assert_eq!((code, contents(&lab.base.join("orphan")).len()), (0, 0));

    // Git itself makes the branch before it looks at the path, and leaves it behind.
    fails(&clone, &["add", "-b", "stray", "../alone"], "already exists");
    assert_eq!(git(&clone, &["branch", "--list", "stray"]), "");
    fails(&clone, &["add", "--detach"], "name a path");
    fails(&clone, &["add", "../x", "no-such-commit"], "no-such-commit");

    let (reply, _) = airfield(&clone, &["new", "-b", "feat/auth"]);
    assert_eq!(reply["worktree"].as_str(), lab.base.join("clone-feat-auth").to_str());
    let (code, list, _) = run(&clone, BIN, &["list", "--porcelain"], &[]);
    assert_eq!((code, list), (0, git(&clone, &["worktree", "list", "--porcelain"])));
}

#[test]
fn a_bare_repository_a_sha256_one_and_an_empty_one_get_worktrees() {
    let lab = lab("kinds");
    git(&lab.base, &["clone", "-q", "--bare", "repo", "bare.git"]);
    let bare = lab.base.join("bare.git");
    git(&bare, &["config", "filter.up.smudge", "tr a-z A-Z"]);
    git(&bare, &["config", "filter.up.clean", "tr A-Z a-z"]);
    airfield(&bare, &["add", "../one", "main"]);
    let (_, trace) = airfield(&bare, &["add", "--detach", "../two", "main"]);
    git(&bare, &["worktree", "add", "-q", "--detach", "../by-git", "main"]);
    assert_same_as_git(&lab.base.join("two"), &lab.base.join("by-git"));
    assert!(!clones(&lab) || trace.contains(&format!("files from {}:", lab.base.join("one").display())), "{trace}");

    let sha256 = lab.base.join("sha256");
    git(&lab.base, &["init", "-q", "-b", "main", "--object-format=sha256", "sha256"]);
    let (code, _, stderr) = run(&sha256, BIN, &["add", "-b", "first", "../unborn"], &[]);
    assert_eq!((code, git(&lab.base.join("unborn"), &["branch", "--show-current"]).as_str()), (0, "first"), "{stderr}");
    write(&sha256, "dir/a", "a\n");
    git(&sha256, &["add", "--all"]);
    git(&sha256, &["-c", "user.name=T", "-c", "user.email=t@e", "commit", "-q", "-m", "init"]);
    let (_, trace) = airfield(&sha256, &["add", "--detach", "../long-ids"]);
    assert!(!clones(&lab) || trace.contains("1 of 1 files"), "{trace}");
    assert_eq!(git(&lab.base.join("long-ids"), &["status", "--porcelain"]), "");
}

#[test]
fn settings_that_change_files_on_checkout_are_left_to_git() {
    let lab = lab("settings");
    for (name, key, value) in [("crlf", "core.autocrlf", "true"), ("eol", "core.eol", "crlf")] {
        git(&lab.root, &["config", key, value]);
        let (ours, gits) = (format!("../{name}"), format!("../{name}-by-git"));
        let (_, trace) = airfield(&lab.root, &["add", "--detach", &ours]);
        git(&lab.root, &["worktree", "add", "-q", "--detach", &gits]);
        assert!(trace.contains("cloning is off"), "{trace}");
        assert_eq!(contents(&lab.root.join(ours)), contents(&lab.root.join(gits)), "{key}");
        git(&lab.root, &["config", "--unset", key]);
    }
}

/// A post-checkout hook that notes its arguments, its directory and whether the .env is there.
fn install_hook(lab: &Lab, dir: &str, end: &str) -> PathBuf {
    let log = lab.base.join("hook.log");
    let script = format!("#!/bin/sh\necho \"$* $PWD $(cat .env 2>/dev/null)\" >> '{}'\n{end}\n", log.display());
    write(&lab.root, &format!("{dir}/post-checkout"), &script);
    chmod(&lab.root.join(dir).join("post-checkout"), 0o755);
    log
}

#[test]
fn the_post_checkout_hook_runs_once_in_the_new_worktree_after_the_included_files() {
    let lab = lab("hook");
    write(&lab.root, ".env", "secret");
    write(&lab.root, ".worktreeinclude", ".env\n");
    let head = git(&lab.root, &["rev-parse", "HEAD"]);
    let log = install_hook(&lab, ".git/hooks", "");
    let expected = |wt: &str| format!("{} {head} 1 {} secret\n", "0".repeat(40), lab.base.join(wt).display());
    airfield(&lab.root, &["add", "--detach", "../one"]);
    assert_eq!(read(log.clone()), expected("one"));

    // As husky does it: the directory is ignored, so the new worktree does not have it.
    std::fs::remove_file(&log).unwrap();
    install_hook(&lab, "cache/husky", "");
    git(&lab.root, &["config", "core.hooksPath", "cache/husky"]);
    airfield(&lab.root.join("src"), &["add", "--detach", "../../two"]);
    assert_eq!(read(log), expected("two"));

    install_hook(&lab, "cache/husky", "exit 3");
    fails(&lab.root, &["add", "--detach", "../three"], "exit code 3");
    assert!(lab.base.join("three/README.md").exists(), "a failed hook must not cost the worktree");
}

#[test]
fn a_failed_or_interrupted_checkout_leaves_no_worktree() {
    let lab = lab("stop");
    git(&lab.root, &["config", "filter.up.required", "true"]);
    git(&lab.root, &["config", "filter.up.smudge", "exit 1"]);
    fails(&lab.root, &["add", "-b", "broken", "../broken"], "smudge");
    assert!(!lab.base.join("broken").exists());

    let started = lab.base.join("started");
    git(&lab.root, &["config", "filter.up.smudge", &format!("touch '{}'; sleep 60", started.display())]);
    let mut add = command(&lab.root, BIN, &["add", "--detach", "../stopped"], &[]).process_group(0).spawn().unwrap();
    eventually("the checkout to start", || started.exists());
    // Ctrl+C in a terminal reaches git and the filter as well.
    run(&lab.root, "kill", &["-INT", "--", &format!("-{}", add.id())], &[]);
    assert_eq!(add.wait().unwrap().code(), Some(2));
    assert!(!lab.base.join("stopped").exists());
    assert_eq!(git(&lab.root, &["worktree", "list"]).lines().count(), 1);
}

#[test]
fn add_inside_a_hook_leaves_the_checkout_it_runs_from_alone() {
    let lab = lab("env");
    write(&lab.root, "README.md", "staged\n");
    git(&lab.root, &["add", "README.md"]);
    write(&lab.root, "README.md", "not staged\n");
    let before = git(&lab.root, &["status", "--porcelain"]);
    let git_dir = lab.root.join(".git");
    let index = git_dir.join("index");
    let envs = [
        ("GIT_DIR", git_dir.to_str().unwrap()),
        ("GIT_INDEX_FILE", index.to_str().unwrap()),
        ("GIT_WORK_TREE", lab.root.to_str().unwrap()),
        ("GIT_PREFIX", ""),
    ];
    let (code, reply, _) = airfield_with(&lab.root, &["add", "--detach", "../ours"], &envs);
    assert_eq!(code, 0, "{reply}");
    assert_eq!((git(&lab.root, &["status", "--porcelain"]), read(lab.root.join("README.md"))), (before, "not staged\n".into()));
    git(&lab.root, &["worktree", "add", "-q", "--detach", "../by-git"]);
    assert_same_as_git(&lab.base.join("ours"), &lab.base.join("by-git"));
}

#[test]
fn only_ignored_files_are_included_and_nothing_is_overwritten() {
    let lab = lab("include");
    write(&lab.root, ".env", "secret");
    write(&lab.root, "node_modules/pkg/index.js", "module\n");
    write(&lab.root, "node_modules/pkg/read-only", "locked\n");
    chmod(&lab.root.join("node_modules/pkg/read-only"), 0o444);
    symlink("../pkg/index.js", lab.root.join("node_modules/pkg/link")).unwrap();
    write(&lab.root, "src/cache/one", "1");
    write(&lab.root, "notes.txt", "untracked, not ignored");
    write(&lab.root, ".worktreeinclude", ".env\nnode_modules/\nnotes.txt\nREADME.md\nsrc/cache/one\n");

    let (reply, _) = airfield(&lab.root, &["add", "--detach", "../ours"]);
    let ours = lab.base.join("ours");
    assert_eq!(reply["skipped"], json!([]));
    assert_eq!(read(ours.join(".env")), "secret");
    assert_eq!(read(ours.join("src/cache/one")), "1");
    assert!(!ours.join("notes.txt").exists() && !ours.join(".worktreeinclude").exists());
    assert_eq!(contents(&ours.join("node_modules")), contents(&lab.root.join("node_modules")));
    let time = |wt: &Path| wt.join("node_modules/pkg/index.js").metadata().unwrap().modified().unwrap();
    assert_eq!(time(&ours), time(&lab.root), "build tools would build it again");
    assert_eq!(git(&ours, &["status", "--porcelain"]), "");

    // A worktree made by git gets the rest later, and keeps what it has.
    git(&lab.root, &["worktree", "add", "-q", "--detach", "../late"]);
    write(&lab.base.join("late"), ".env", "its own");
    let (reply, _) = airfield(&lab.root, &["include", "../late"]);
    assert_eq!(reply["skipped"], json!([{ "path": ".env", "why": "it exists" }]));
    assert_eq!(read(lab.base.join("late/.env")), "its own");
    assert_eq!(read(lab.base.join("late/node_modules/pkg/index.js")), "module\n");

    // A commit that does not ignore the .env yet could end up with it in the next commit.
    git(&lab.root, &["checkout", "-q", "--orphan", "older"]);
    git(&lab.root, &["rm", "-q", "--cached", ".gitignore"]);
    git(&lab.root, &["commit", "-q", "-m", "before .gitignore"]);
    git(&lab.root, &["checkout", "-q", "--force", "main"]);
    let (reply, _) = airfield(&lab.root, &["add", "--detach", "../old", "older"]);
    assert!(!lab.base.join("old/.env").exists() && reply["skipped"].to_string().contains("does not ignore it"), "{reply}");
}

#[test]
fn an_included_file_never_leaves_the_worktree() {
    let lab = lab("escape");
    write(&lab.root, "docs/node_modules/token", "secret");
    write(&lab.root, ".worktreeinclude", "node_modules/\n");
    std::fs::create_dir(lab.base.join("outside")).unwrap();
    // The commit to check out has a link where this checkout has a directory.
    git(&lab.root, &["worktree", "add", "-q", "-b", "link", "../link"]);
    let link = lab.base.join("link");
    git(&link, &["rm", "-q", "-r", "docs"]);
    symlink(lab.base.join("outside"), link.join("docs")).unwrap();
    git(&link, &["add", "docs"]);
    git(&link, &["commit", "-q", "-m", "link"]);

    let (reply, _) = airfield(&lab.root, &["add", "--detach", "../ours", "link"]);
    assert_eq!(reply["skipped"][0]["path"], "docs/node_modules/", "{reply}");
    assert_eq!(contents(&lab.base.join("outside")).len(), 0);
}

#[test]
fn include_on_the_command_line_names_ignored_paths_only() {
    let lab = lab("flag");
    write(&lab.root, "node_modules/a.js", "a\n");
    write(&lab.root, "cache/x", "x\n");
    write(&lab.root, ".worktreeinclude", "node_modules/\n");
    let (reply, _) = airfield(&lab.root, &["add", "--detach", "../ours", "--include", "./node_modules"]);
    assert_eq!(reply["skipped"], json!([]), "listed twice, it is cloned once");
    let ours = lab.base.join("ours");
    assert!(ours.join("node_modules/a.js").exists() && !ours.join("cache").exists());

    write(&lab.root, "cache/kept", "tracked in an ignored directory\n");
    git(&lab.root, &["add", "--force", "cache/kept"]);
    for (bad, why) in [("src", "cannot include"), ("cache", "cannot include"), ("missing", "cannot include"), ("../repo/cache", "outside")] {
        fails(&lab.root, &["add", "-b", "none", "../none", "--include", bad], why);
        assert!(!lab.base.join("none").exists());
    }
    assert_eq!(git(&lab.root, &["branch", "--list", "none"]), "");
}

#[test]
fn an_included_directory_never_brings_other_worktrees_along() {
    let lab = lab("nested");
    write(&lab.root, "cache/x", "x\n");
    write(&lab.root, ".worktreeinclude", "cache/\n");
    let (reply, _) = airfield(&lab.root, &["add", "--detach", "cache/inside"]);
    assert_eq!(reply["skipped"][0]["why"], "it holds another worktree", "{reply}");
    assert!(!lab.root.join("cache/inside/cache").exists());
}

#[test]
fn a_warm_spare_is_taken_over_and_follows_its_branch() {
    let lab = lab("warm");
    git(&lab.root, &["config", "alias.unrelated", "!true"]);
    airfield(&lab.root, &["warm", "main"]);
    let spare = lab.root.join(".git/airfield/spare");
    let inode = |path: PathBuf| path.metadata().unwrap().ino();
    let ready = inode(spare.join("src/deep/c.rs"));

    write(&lab.root, "src/a.rs", "dirty\n");
    let (_, trace) = airfield(&lab.root, &["add", "-b", "first", "../first"]);
    git(&lab.root, &["worktree", "add", "-q", "--detach", "../by-git"]);
    assert_same_as_git(&lab.base.join("first"), &lab.base.join("by-git"));
    assert!(trace.contains("moved the spare here"), "{trace}");
    assert_eq!(inode(lab.base.join("first/src/deep/c.rs")), ready);

    let is_ready = || {
        let is_free = std::fs::File::open(spare.with_file_name("lock")).unwrap().try_lock().is_ok();
        let at = std::fs::read_to_string(spare.with_file_name("ready")).unwrap_or_default();
        is_free && at == git(&lab.root, &["rev-parse", "main"])
    };
    eventually("the next spare", is_ready);
    git(&lab.root, &["commit", "-q", "--all", "-m", "next"]);
    let (_, trace) = airfield(&lab.root, &["add", "-b", "second", "../second"]);
    assert!(trace.contains("moved the spare here"), "{trace}");
    git(&lab.root, &["worktree", "add", "-q", "--detach", "../next-by-git"]);
    assert_same_as_git(&lab.base.join("second"), &lab.base.join("next-by-git"));
    eventually("a spare that has caught up with main", is_ready);

    // A run that was cut short leaves no note that the spare is ready.
    std::fs::remove_file(spare.with_file_name("ready")).unwrap();
    std::fs::remove_file(spare.join("src/b.rs")).unwrap();
    let (_, trace) = airfield(&lab.root, &["add", "-b", "between", "../between"]);
    assert!(!trace.contains("moved"), "{trace}");
    assert_eq!(run(&lab.root, BIN, &["hook", "refill"], &[]).0, 0);
    assert!(is_ready() && spare.join("src/b.rs").exists());

    airfield(&lab.root, &["cool"]);
    assert!(!spare.exists());
    assert_eq!(run(&lab.root, "git", &["config", "--get-regexp", "airfield"], &[]).1, "");
    let (_, trace) = airfield(&lab.root, &["add", "-b", "third", "../third"]);
    assert!(!trace.contains("moved"), "{trace}");
    // A refill that was still waiting while `cool` ran.
    assert_eq!(run(&lab.root, BIN, &["hook", "refill"], &[]).0, 0);
    assert!(!spare.exists(), "the spare came back after `cool`");
}

#[test]
fn a_spare_with_other_attributes_is_not_taken_over() {
    let lab = lab("attributes");
    airfield(&lab.root, &["warm", "main"]);
    git(&lab.root, &["checkout", "-q", "-b", "windows"]);
    write(&lab.root, ".gitattributes", "*.rs text eol=crlf\n");
    git(&lab.root, &["add", ".gitattributes"]);
    git(&lab.root, &["commit", "-q", "-m", "crlf"]);
    // Otherwise this checkout is the nearest one, and the spare is out of the question anyway.
    git(&lab.root, &["checkout", "-q", "main"]);
    let (_, trace) = airfield(&lab.root, &["add", "--detach", "../ours", "windows"]);
    assert!(!trace.contains("moved"), "{trace}");
    assert_eq!(read(lab.base.join("ours/src/a.rs")), "a\r\n");
}

#[test]
fn compact_makes_worktrees_of_git_share_their_files() {
    let lab = lab("compact");
    if !clones(&lab) {
        return;
    }
    git(&lab.root, &["worktree", "add", "-q", "--detach", "../plain"]);
    let plain = lab.base.join("plain");
    write(&plain, "src/a.rs", "z\n");
    let before = contents(&plain);
    let time = plain.join("src/b.rs").metadata().unwrap().modified().unwrap();

    let (reply, _) = airfield(&lab.root, &["compact", "../plain"]);
    assert_eq!(reply["shared"], Value::Null);
    let (reply, _) = airfield(&lab.root, &["compact", "--yes", "../plain"]);
    // The filter of shout.up never ran in the main checkout, where the file was made.
    assert_eq!(reply["skipped"], json!([{ "path": "src/a.rs", "why": "the two differ" }, { "path": "src/shout.up", "why": "the two differ" }]));
    assert_eq!(reply["can_share"]["files"].as_u64().unwrap(), reply["shared"]["files"].as_u64().unwrap() + 2);
    assert_eq!(contents(&plain), before);
    assert_eq!(plain.join("src/b.rs").metadata().unwrap().modified().unwrap(), time);
    assert_eq!(git(&plain, &["diff-files", "--name-only"]), "src/a.rs");
    if cfg!(target_os = "macos") {
        let (reply, _) = airfield(&lab.root, &["compact", "../plain"]);
        assert_eq!(reply["can_share"]["files"], 2, "{reply}");

        let used = plain.join("src/b.rs");
        write(&plain, "src/b.rs", "b\n");
        let inode = used.metadata().unwrap().ino();
        let _reader = std::fs::File::open(&used).unwrap();
        let (reply, _) = airfield(&lab.root, &["compact", "--yes", "../plain"]);
        assert_eq!(reply["skipped"][1], json!({ "path": "src/b.rs", "why": "a program is using it" }), "{reply}");
        assert_eq!((used.metadata().unwrap().ino(), contents(&plain)), (inode, before));
    }
}

fn paths(lab: &Lab) -> Vec<String> {
    let base = format!("{}/", lab.base.display());
    let main = [lab.root.join("main"), lab.base.join("all/main"), lab.root.clone()].into_iter().find(|dir| dir.join(".git").is_dir()).unwrap();
    let list = git(&main, &["worktree", "list", "--porcelain"]);
    list.lines().filter_map(|line| line.strip_prefix("worktree ")).map(|path| path.strip_prefix(&base).unwrap().to_string()).collect()
}

#[test]
fn adopt_puts_the_checkouts_side_by_side_with_all_their_changes() {
    let lab = lab("adopt");
    write(&lab.root, ".env", "secret");
    git(&lab.root, &["worktree", "add", "-q", "-b", "feat/x", "cache/nested"]);
    git(&lab.root, &["worktree", "add", "-q", "--detach", "../loose"]);
    git(&lab.root, &["worktree", "add", "-q", "--detach", ".worktrees/slot-1"]);
    let nested = lab.root.join("cache/nested");
    write(&nested, "README.md", "staged\n");
    git(&nested, &["add", "README.md"]);
    write(&nested, "README.md", "not staged\n");
    let (status, files) = (git(&nested, &["status", "--porcelain"]), contents(&nested));

    // The new home of all is the place where the main checkout is now.
    let root = lab.root.to_str().unwrap();
    let (reply, _) = airfield(&lab.root, &["adopt", "--worktrees-dir", root]);
    assert_eq!((reply["moved"].as_bool(), reply["moves"].as_array().unwrap().len()), (Some(false), 3));
    assert_eq!(paths(&lab)[0], "repo");
    let (reply, _) = airfield(&lab.root, &["adopt", "--yes", "--worktrees-dir", root]);
    assert_eq!(reply["next"], json!([format!("cd {root}/main")]));

    let mut places = paths(&lab);
    places.sort();
    assert_eq!(places, ["repo/feat-x", "repo/loose", "repo/main", "repo/main/.worktrees/slot-1"]);
    assert_eq!((git(&lab.root.join("feat-x"), &["status", "--porcelain"]), contents(&lab.root.join("feat-x"))), (status, files));
    assert_eq!(read(lab.root.join("main/.env")), "secret");
    for place in places {
        git(&lab.base.join(place), &["log", "-1"]);
    }
    assert_eq!(std::fs::read_dir(&lab.base).unwrap().count(), 1, "the way station stayed");

    let main = lab.root.join("main");
    let (reply, _) = airfield(&main, &["add", "-b", "feat/next"]);
    assert_eq!(reply["worktree"].as_str(), lab.root.join("feat-next").to_str(), "the directory was not remembered");
    let (again, _) = airfield(&main, &["adopt", "--yes"]);
    assert_eq!(again["moves"], json!([]));
}

#[test]
fn adopt_moves_all_or_nothing() {
    let lab = lab("refuse");
    git(&lab.root, &["worktree", "add", "-q", "-b", "feat/x", "../one"]);
    git(&lab.root, &["worktree", "add", "-q", "-b", "feat-x", "../two"]);
    let before = paths(&lab);
    let adopt = |more: &[&'static str]| [&["adopt", "--yes", "--worktrees-dir", "../all"], more].concat();
    fails(&lab.root, &adopt(&[]), "two checkouts would go to");
    git(&lab.root, &["worktree", "remove", "../two"]);

    write(&lab.base, "all/feat-x/mine", "not yours");
    fails(&lab.root, &adopt(&[]), "already exists");
    std::fs::remove_dir_all(lab.base.join("all")).unwrap();
    git(&lab.root, &["worktree", "lock", "../one"]);
    fails(&lab.root, &adopt(&[]), "is locked");
    git(&lab.root, &["worktree", "unlock", "../one"]);
    fails(&lab.root, &["adopt"], "--worktrees-dir");

    // A git whose first `worktree repair` fails, after everything was moved.
    let bin = lab.base.join("bin");
    let real = run(&lab.root, "git", &["--exec-path"], &[]).1;
    let failed = bin.join("failed");
    let script = format!("#!/bin/sh\ncase \"$*\" in *\"worktree repair\"*) [ -e '{0}' ] || {{ touch '{0}'; exit 9; }};; esac\nGIT_EXEC_PATH='{real}' exec '{real}/git' \"$@\"\n", failed.display());
    write(&bin, "git", &script);
    chmod(&bin.join("git"), 0o755);
    let (code, reply, _) = airfield_with(&lab.root, &adopt(&[]), &[("GIT_EXEC_PATH", bin.to_str().unwrap())]);
    assert!(code == 2 && reply["error"].as_str().unwrap().contains("nothing is moved"), "{reply}");
    assert!(failed.exists() && !lab.base.join("all").exists());
    assert_eq!(paths(&lab), before[..2]);
    git(&lab.base.join("one"), &["status"]);

    airfield(&lab.root, &adopt(&["../one"]));
    assert_eq!(paths(&lab), ["repo", "all/feat-x"]);
}

#[test]
fn remove_takes_a_worktree_away_at_once_but_never_work() {
    let lab = lab("remove");
    let fix = lab.base.join("fix");
    git(&lab.root, &["worktree", "add", "-q", "-b", "fix", "../fix"]);
    let stays = |args: &[&str], why: &str| {
        let (code, _, stderr) = run(&lab.root, BIN, args, &[]);
        assert!(code != 0 && stderr.contains(why) && fix.join("README.md").exists(), "{args:?}: exit {code} {stderr}");
    };
    write(&fix, "src/deep/new", "untracked\n");
    stays(&["remove", "../fix"], "contains modified or untracked files");
    std::fs::remove_file(fix.join("src/deep/new")).unwrap();
    // Git does not look at such a file, and the one that is missing does not make room for another.
    git(&fix, &["update-index", "--assume-unchanged", "src/b.rs"]);
    std::fs::rename(fix.join("src/b.rs"), fix.join("src/c.rs")).unwrap();
    stays(&["remove", "../fix"], "contains modified or untracked files");
    std::fs::rename(fix.join("src/c.rs"), fix.join("src/b.rs")).unwrap();
    write(&fix, "src/a.rs", "z\n");
    stays(&["remove", "../fix"], "contains modified or untracked files");
    git(&fix, &["checkout", "-q", "src/a.rs"]);
    git(&lab.root, &["worktree", "lock", "../fix"]);
    stays(&["remove", "--force", "../fix"], "locked");
    git(&lab.root, &["worktree", "unlock", "../fix"]);
    git(&fix, &["worktree", "add", "-q", "--detach", "cache/inner"]);
    stays(&["remove", "../fix"], "another worktree is in it");
    git(&fix, &["worktree", "remove", "cache/inner"]);

    write(&fix, "cache/mod/x", "ignored\n");
    chmod(&fix.join("cache/mod"), 0o555);
    assert_eq!(run(&lab.root, BIN, &["remove", "../fix"], &[]), (0, String::new(), String::new()));
    assert!(!fix.exists() && !lab.root.join(".git/worktrees/fix").exists());
    let trash = lab.root.join(".git/airfield/trash");
    eventually("its files to be deleted", || trash.read_dir().unwrap().next().is_none());
}

#[test]
fn remove_deletes_what_git_leaves_of_a_deep_worktree() {
    let lab = lab("deep");
    // In two halves: macOS takes no path as long as the whole.
    let half: PathBuf = std::iter::repeat_n("d".repeat(50), 15).collect();
    for name in ["deep", "outer"] {
        airfield(&lab.root, &["add", "--detach", &format!("../{name}")]);
        let upper = lab.base.join(name).join("node_modules").join(&half);
        std::fs::create_dir_all(&upper).unwrap();
        std::fs::create_dir_all(lab.base.join("lower").join(&half)).unwrap();
        std::fs::rename(lab.base.join("lower"), upper.join("lower")).unwrap();
    }
    let (code, _, stderr) = run(&lab.root, BIN, &["remove", "../deep"], &[]);
    assert_eq!(code, 0, "{stderr}");
    assert!(!lab.base.join("deep").exists());

    // Linux takes longer paths: there git deletes all of it, as the user asked.
    if cfg!(target_os = "macos") {
        airfield(&lab.root, &["add", "--detach", "../outer/node_modules/inner"]);
        assert_ne!(run(&lab.root, BIN, &["remove", "../outer"], &[]).0, 0);
        assert!(lab.base.join("outer").exists(), "another worktree is in it");
    }

    git(&lab.root, &["worktree", "add", "-q", "--detach", "../dirty"]);
    write(&lab.base, "dirty/README.md", "changed\n");
    assert_ne!(run(&lab.root, BIN, &["remove", "../dirty"], &[]).0, 0);
    assert_eq!(read(lab.base.join("dirty/README.md")), "changed\n");
}

fn claude(lab: &Lab, hook: &str, input: Value) -> (i32, String, String) {
    let config = lab.base.join("claude");
    let mut hook = command(&lab.base, BIN, &["hook", hook], &[("CLAUDE_CONFIG_DIR", config.to_str().unwrap())])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
    let out = hook.wait_with_output().unwrap();
    (out.status.code().unwrap(), String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
}

#[test]
fn claude_code_gets_its_worktrees_from_the_hooks() {
    let lab = lab("claude");
    write(&lab.root, ".env", "secret");
    write(&lab.root, "node_modules/a.js", "a\n");
    write(&lab.root, ".worktreeinclude", ".env\n");
    // The `node_modules/` in .gitignore does not cover a link of that name.
    write(&lab.root, ".git/info/exclude", ".claude/\nnode_modules\n");
    let create = |name: &str| claude(&lab, "worktree-create", json!({ "name": name, "cwd": lab.root.join("src") }));
    let place = |name: &str| lab.root.join(".claude/worktrees").join(name);

    write(&lab.base, "claude/settings.json", r#"{"worktree":{"symlinkDirectories":["node_modules","missing","../out"]}}"#);
    let (code, stdout, stderr) = create("agent-1");
    assert_eq!((code, stdout), (0, format!("{}\n", place("agent-1").display())), "{stderr}");
    assert_eq!(git(&place("agent-1"), &["branch", "--show-current"]), "worktree-agent-1");
    assert_eq!(read(place("agent-1").join(".env")), "secret");
    assert_eq!(std::fs::read_link(place("agent-1").join("node_modules")).unwrap(), lab.root.join("node_modules"));
    assert_eq!(create("agent-1").0, 0, "the same name opens the same worktree");
    assert_ne!(create("../outside").0, 0);

    // The settings of the project win over those of the user.
    write(&lab.root, ".claude/settings.json", r#"{"worktree":{"sparsePaths":["src/deep"],"symlinkDirectories":[]}}"#);
    let (code, _, stderr) = create("sparse");
    assert_eq!(code, 0, "{stderr}");
    let sparse = place("sparse");
    assert!(sparse.join("src/deep/c.rs").exists() && sparse.join(".env").exists());
    assert!(!sparse.join("docs").exists() && !sparse.join("node_modules").exists());

    write(&sparse, "README.md", "changed\n");
    let (code, _, stderr) = claude(&lab, "worktree-remove", json!({ "worktree_path": sparse }));
    assert!(code != 0 && sparse.exists(), "{stderr}");
    let (code, stdout, _) = run(&lab.root, BIN, &["hook", "worktree-cleanup"], &[]);
    let reply: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!((code, reply["removed"][0]["worktree"].as_str()), (1, place("agent-1").to_str()), "{reply}");
    assert!(!place("agent-1").exists() && sparse.exists() && lab.root.join("node_modules/a.js").exists());
    assert_eq!(git(&lab.root, &["branch", "--list", "--format=%(refname:short)"]), "main\nworktree-sparse");

    // Deleted by hand: there is nothing to work in, and the next cleanup forgets it.
    std::fs::remove_dir_all(&sparse).unwrap();
    let (code, stdout, _) = create("sparse");
    assert!(code != 0 && stdout.is_empty(), "{stdout}");
    let (code, stdout, _) = run(&lab.base, BIN, &["hook", "worktree-cleanup"], &[("CLAUDE_PROJECT_DIR", lab.root.to_str().unwrap())]);
    assert_eq!((code, git(&lab.root, &["worktree", "list"]).lines().count()), (0, 1), "{stdout}");
}

#[test]
fn the_queue_makes_its_worktrees_the_same_way() {
    let lab = lab("queue");
    let clones = clones(&lab);
    let gate = "[[gate]]\nname = 'test'\nrun = 'test ! -e .env && test -e src/deep/c.rs'\n";
    write(&lab.root, ".runway.toml", gate);
    write(&lab.root, ".env", "secret");
    write(&lab.root, ".worktreeinclude", ".env\n");
    git(&lab.root, &["add", ".runway.toml"]);
    git(&lab.root, &["commit", "-q", "-m", "queue"]);

    let (reply, trace) = airfield(&lab.root, &["start", "job"]);
    assert!(!clones || trace.contains("files from"), "{trace}");
    let wt = PathBuf::from(reply["worktree"].as_str().unwrap());
    assert_eq!(read(wt.join(".env")), "secret");
    write(&wt, "job.txt", "done\n");
    git(&wt, &["add", "job.txt"]);
    git(&wt, &["commit", "-q", "-m", "job"]);
    // The gate fails when it can see a file that is not in the commit.
    let (reply, _) = airfield(&wt, &["submit", "--wait"]);
    assert_eq!(reply["state"], "landed", "{reply}");
    assert!(lab.root.join("job.txt").exists());
}
