mod common;

use common::{eventually, git, run, BIN};
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const GATE: &str = "[[gate]]\nname = 'test'\nrun = 'if [ -f BROKEN ]; then echo BROKEN is present; exit 1; fi'\n";

struct Lab {
    base: PathBuf,
    root: PathBuf,
}

/// A fresh repository with one commit on main that holds `config` as .runway.toml.
fn lab(name: &str, config: &str) -> Lab {
    let base = std::env::temp_dir().join(format!("runway-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("repo")).unwrap();
    let base = base.canonicalize().unwrap();
    let root = base.join("repo");
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Test"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    std::fs::write(root.join(".runway.toml"), config).unwrap();
    git(&root, &["add", ".runway.toml"]);
    git(&root, &["commit", "-q", "-m", "init"]);
    Lab { base, root }
}

fn runway_as(dir: &Path, agent: &str, args: &[&str]) -> (i32, Value) {
    let (code, stdout, stderr) = run(dir, BIN, args, &[("RUNWAY_AGENT", agent)]);
    let json = if code == 2 { &stderr } else { &stdout };
    let reply = serde_json::from_str(json).unwrap_or_else(|_| panic!("runway {args:?} exit {code}: {stdout} {stderr}"));
    (code, reply)
}

fn runway(dir: &Path, args: &[&str]) -> (i32, Value) {
    runway_as(dir, "tester", args)
}

fn commit_file(wt: &Path, file: &str, content: &str) {
    std::fs::write(wt.join(file), content).unwrap();
    git(wt, &["add", file]);
    git(wt, &["commit", "-q", "-m", &format!("add {file}")]);
}

/// A pooled worktree for `name` with one commit that adds `file`.
fn task(lab: &Lab, name: &str, file: &str, content: &str) -> PathBuf {
    let (code, reply) = runway(&lab.root, &["start", name]);
    assert_eq!(code, 0, "{reply}");
    let wt = PathBuf::from(reply["worktree"].as_str().unwrap());
    commit_file(&wt, file, content);
    wt
}

fn idle(lab: &Lab) {
    eventually("drain to exit", || git(&lab.root, &["for-each-ref", "refs/runway/drain"]).is_empty());
}

fn commits_on_main(lab: &Lab) -> usize {
    git(&lab.root, &["rev-list", "--count", "main"]).parse().unwrap()
}

#[test]
fn lands_a_branch_updates_the_checked_out_target_and_recycles_the_worktree() {
    let lab = lab("land", GATE);
    let wt = task(&lab, "feat-a", "a.txt", "a");

    let (code, reply) = runway(&wt, &["submit", "--wait"]);
    assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{reply}");

    assert!(lab.root.join("a.txt").exists(), "the main checkout did not follow the target");
    assert_eq!(git(&lab.root, &["status", "--porcelain", "--untracked-files=no"]), "");
    // When `submit --wait` returns, the worktree is already back in the pool.
    assert_eq!(git(&lab.root, &["for-each-ref", "refs/runway/q", "refs/runway/wt", "refs/heads/feat-a"]), "");
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]), git(&lab.root, &["rev-parse", "main"]));

    let (_, again) = runway(&lab.root, &["start", "feat-b"]);
    assert_eq!(again["worktree"].as_str(), wt.to_str(), "the freed slot was not reused");
}

#[test]
fn a_gate_starts_without_the_directories_and_files_of_the_run_before() {
    let lab = lab("leftovers", "[[gate]]\nname = 'test'\nrun = 'test ! -e file && mkdir out && echo x > file'\n");
    for name in ["one", "two"] {
        let wt = task(&lab, name, &format!("{name}.txt"), "x");
        let (code, reply) = runway(&wt, &["submit", "--wait"]);
        assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{name}: {reply}");
    }
    // Only the directory is left: git does not list it as untracked.
    std::fs::remove_file(lab.root.join(".git/runway/verify/0/file")).unwrap();
    let wt = task(&lab, "three", "three.txt", "x");
    let (code, reply) = runway(&wt, &["submit", "--wait"]);
    assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{reply}");
}

#[test]
fn isolates_the_culprit_in_parallel_and_lands_the_rest() {
    let lab = lab("culprit", &format!("jobs = 4\n{GATE}"));
    runway(&lab.root, &["pause"]);
    for name in ["t1", "t2", "t3", "t4", "t5"] {
        let file = if name == "t3" { "BROKEN".to_string() } else { format!("{name}.txt") };
        let wt = task(&lab, name, &file, "x");
        assert_eq!(runway(&wt, &["submit"]).0, 0);
    }
    runway(&lab.root, &["resume"]);

    for name in ["t1", "t2", "t4", "t5"] {
        let (code, reply) = runway(&lab.root, &["wait", name]);
        assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{name}: {reply}");
    }
    let (code, reply) = runway(&lab.root, &["wait", "t3"]);
    assert_eq!((code, reply["state"].as_str()), (1, Some("failed")), "{reply}");
    let card = &reply["card"];
    assert_eq!(card["gate"], "test");
    assert_eq!(card["exit_code"], 1);
    assert_eq!(card["tail"], "BROKEN is present");
    assert_eq!(card["on_top_of"], serde_json::json!(["t1", "t2"]));
    assert!(card.to_string().len() <= 2048);
    assert!(Path::new(card["log"].as_str().unwrap()).exists());
    assert!(!lab.root.join("BROKEN").exists());

    idle(&lab);
    let log = git(&lab.root, &["log", "--reverse", "--format=%s", "refs/runway/log"]);
    let first: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    // One run of the whole batch, then all four inner prefixes at once.
    assert_eq!((first["size"].as_u64(), first["rounds"].as_u64(), first["runs"].as_u64()), (Some(5), Some(2), Some(5)));
    let (_, stats) = runway(&lab.root, &["stats"]);
    assert_eq!((stats["landed"].as_u64(), stats["failed"].as_u64(), stats["gate_runs"].as_u64()), (Some(4), Some(1), Some(6)));
}

#[test]
fn a_conflict_gets_a_card_and_lands_after_a_fix() {
    let lab = lab("conflict", GATE);
    let first = task(&lab, "first", "shared.txt", "first\n");
    let second = task(&lab, "second", "shared.txt", "second\n");
    assert_eq!(runway(&first, &["submit", "--wait"]).0, 0);

    let (code, reply) = runway(&second, &["submit", "--wait"]);
    assert_eq!((code, reply["card"]["reason"].as_str()), (1, Some("conflict")), "{reply}");
    assert_eq!(reply["card"]["files"], serde_json::json!(["shared.txt"]));
    assert_eq!(reply["attempt"], 1);

    git(&second, &["reset", "-q", "--hard", "main"]);
    commit_file(&second, "shared.txt", "first\nsecond\n");
    let (code, reply) = runway(&second, &["submit", "--wait"]);
    assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{reply}");
    assert_eq!(std::fs::read_to_string(lab.root.join("shared.txt")).unwrap(), "first\nsecond\n");
    assert_eq!(runway(&lab.root, &["status"]).1["failed"], serde_json::json!([]));
}

#[test]
fn a_stacked_child_waits_for_its_failed_parent() {
    let lab = lab("stack", GATE);
    runway(&lab.root, &["pause"]);
    let parent = task(&lab, "parent", "BROKEN", "x");
    let child = lab.base.join("child");
    git(&lab.root, &["worktree", "add", "-q", "-b", "child", child.to_str().unwrap(), "parent"]);
    commit_file(&child, "child.txt", "c");
    runway(&parent, &["submit"]);
    let (_, queued) = runway(&child, &["submit"]);
    assert_eq!(queued["after"], serde_json::json!(["parent"]));
    let status = runway(&lab.root, &["status"]).1;
    assert_eq!((&status["queue"][1]["id"], &status["queue"][1]["after"]), (&serde_json::json!("child"), &serde_json::json!(["parent"])), "{status}");
    runway(&lab.root, &["resume"]);

    assert_eq!(runway(&lab.root, &["wait", "parent"]).1["state"], "failed");
    let (code, reply) = runway(&child, &["wait"]);
    assert_eq!((code, reply["state"].as_str(), reply["blocked_on"].as_str()), (1, Some("blocked"), Some("parent")));

    git(&parent, &["rm", "-q", "BROKEN"]);
    git(&parent, &["commit", "-q", "-m", "drop BROKEN"]);
    assert_eq!(runway(&parent, &["submit", "--wait"]).1["state"], "landed");
    let (code, reply) = runway(&child, &["wait"]);
    assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{reply}");
    assert!(lab.root.join("child.txt").exists() && !lab.root.join("BROKEN").exists());
}

/// A worktree for `name` stacked on the branch `parent`, with one commit that adds `file`.
fn stacked(lab: &Lab, name: &str, parent: &str, file: &str) -> PathBuf {
    let (code, reply) = runway(&lab.root, &["start", name, "--from", parent]);
    assert_eq!(code, 0, "{reply}");
    let wt = PathBuf::from(reply["worktree"].as_str().unwrap());
    commit_file(&wt, file, "c");
    wt
}

fn amend(wt: &Path, file: &str, content: &str) {
    std::fs::write(wt.join(file), content).unwrap();
    git(wt, &["commit", "-q", "-a", "--amend", "-m", "amended"]);
}

#[test]
fn an_amended_parent_lands_once_under_its_stacked_child() {
    let lab = lab("amend", GATE);
    runway(&lab.root, &["pause"]);

    // The child is queued, then the parent changes.
    let parent = task(&lab, "p1", "p1.txt", "old");
    let child = stacked(&lab, "c1", "p1", "c1.txt");
    assert_eq!(std::fs::read_to_string(child.join("p1.txt")).unwrap(), "old");
    runway(&parent, &["submit"]);
    assert_eq!(runway(&child, &["submit"]).1["after"], serde_json::json!(["p1"]));
    amend(&parent, "p1.txt", "new");
    assert_eq!(runway(&parent, &["submit"]).0, 0);

    // The parent changes, then the child is queued: only the lease knows they are a stack.
    let parent = task(&lab, "p2", "p2.txt", "old");
    let child = stacked(&lab, "c2", "p2", "c2.txt");
    runway(&parent, &["submit"]);
    amend(&parent, "p2.txt", "new");
    runway(&parent, &["submit"]);
    assert_eq!(runway(&child, &["submit"]).1["after"], serde_json::json!(["p2"]));

    runway(&lab.root, &["resume"]);
    for id in ["p1", "c1", "p2", "c2"] {
        let (code, reply) = runway(&lab.root, &["wait", id]);
        assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{id}: {reply}");
    }
    for file in ["p1.txt", "p2.txt"] {
        assert_eq!(std::fs::read_to_string(lab.root.join(file)).unwrap(), "new");
    }
    assert!(lab.root.join("c1.txt").exists() && lab.root.join("c2.txt").exists());
    assert_eq!(commits_on_main(&lab), 5);
    idle(&lab);
    assert_eq!(runway(&lab.root, &["status"]).1["worktrees"], serde_json::json!([]), "a landed child keeps no worktree");
}

#[test]
fn sync_moves_only_the_own_commits_and_cancel_takes_the_stack() {
    let lab = lab("sync", GATE);
    runway(&lab.root, &["pause"]);
    let parent = task(&lab, "base", "base.txt", "old");
    let child = stacked(&lab, "top", "base", "top.txt");
    amend(&parent, "base.txt", "new");

    let (code, reply) = runway(&child, &["sync"]);
    assert_eq!((code, reply["state"].as_str(), reply["onto"].as_str()), (0, Some("synced"), Some("base")), "{reply}");
    assert_eq!(std::fs::read_to_string(child.join("base.txt")).unwrap(), "new");
    assert_eq!(git(&child, &["rev-list", "--count", "main..top"]), "2");
    // A second parent change is found from the base the first sync recorded.
    amend(&parent, "base.txt", "newer");
    assert_eq!(runway(&child, &["sync"]).1["state"], "synced");
    assert_eq!(git(&child, &["rev-list", "--count", "main..top"]), "2");

    std::fs::write(parent.join("top.txt"), "clash").unwrap();
    git(&parent, &["add", "top.txt"]);
    git(&parent, &["commit", "-q", "-m", "clash"]);
    let (code, reply) = runway(&child, &["sync"]);
    assert_eq!((code, reply["state"].as_str(), &reply["files"]), (1, Some("conflict"), &serde_json::json!(["top.txt"])), "{reply}");
    git(&child, &["rebase", "--abort"]);

    git(&parent, &["reset", "-q", "--hard", "HEAD^"]);
    runway(&parent, &["submit"]);
    runway(&child, &["submit"]);
    let (code, reply) = runway(&lab.root, &["cancel", "base"]);
    assert_eq!((code, &reply["stacked_on_it"]), (0, &serde_json::json!(["top"])), "{reply}");
    assert_eq!(git(&lab.root, &["for-each-ref", "refs/runway/q"]), "");
}

#[test]
fn a_gate_that_names_what_failed_gets_its_culprit_in_one_more_run() {
    let gate = "[[gate]]\nname = 'test'\nrun = 'if [ -f BROKEN ]; then echo BROKEN > \"$RUNWAY_FAILED\"; exit 1; fi'\n";
    let lab = lab("suspect", &format!("jobs = 3\n{gate}"));
    runway(&lab.root, &["pause"]);
    for name in ["t1", "t2", "t3", "t4", "t5", "t6", "t7", "t8"] {
        let file = if name == "t6" { "BROKEN".to_string() } else { format!("{name}.txt") };
        let wt = task(&lab, name, &file, "x");
        assert_eq!(runway(&wt, &["submit"]).0, 0);
    }
    runway(&lab.root, &["resume"]);

    let (code, reply) = runway(&lab.root, &["wait", "t6"]);
    assert_eq!((code, &reply["card"]["failed"]), (1, &serde_json::json!(["BROKEN"])), "{reply}");
    assert_eq!(runway(&lab.root, &["wait", "t8"]).1["state"], "landed");
    idle(&lab);
    let log = git(&lab.root, &["log", "--reverse", "--format=%s", "refs/runway/log"]);
    let first: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    // The whole batch, then at once: main, t6's prefix and the one before it.
    // Without the guess the third job halves instead, and a third round is needed.
    assert_eq!((first["size"].as_u64(), first["rounds"].as_u64(), first["runs"].as_u64()), (Some(8), Some(2), Some(4)), "{first}");
}

#[test]
fn a_red_target_pauses_the_queue_instead_of_blaming_an_item() {
    let lab = lab("red", GATE);
    commit_file(&lab.root, "BROKEN", "x");
    let wt = task(&lab, "good", "good.txt", "g");

    let (code, reply) = runway(&wt, &["submit", "--wait"]);
    assert_eq!((code, reply["state"].as_str()), (1, Some("paused")), "{reply}");
    assert!(reply["reason"].as_str().unwrap().contains("is red"), "{reply}");
    let (_, status) = runway(&lab.root, &["status"]);
    assert_eq!((status["queue"][0]["id"].as_str(), status["failed"].as_array().unwrap().len()), (Some("good"), 0));

    idle(&lab);
    git(&lab.root, &["rm", "-q", "BROKEN"]);
    git(&lab.root, &["commit", "-q", "-m", "fix main"]);
    runway(&lab.root, &["resume"]);
    assert_eq!(runway(&wt, &["wait"]).1["state"], "landed");
}

#[test]
fn pushes_verified_work_and_follows_the_remote() {
    let lab = lab("push", &format!("push = 'origin'\n{GATE}"));
    let remote = lab.base.join("remote.git");
    git(&lab.base, &["init", "-q", "--bare", "-b", "main", remote.to_str().unwrap()]);
    git(&lab.root, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&lab.root, &["push", "-q", "origin", "main"]);
    assert_eq!(runway(&lab.root, &["init"]).0, 0);
    assert_eq!(runway(&lab.root, &["doctor"]).1["ok"], true);

    let wt = task(&lab, "feat", "feat.txt", "f");
    assert_eq!(runway(&wt, &["submit", "--wait"]).0, 0);
    assert_eq!(git(&remote, &["rev-parse", "main"]), git(&lab.root, &["rev-parse", "main"]));

    let other = lab.base.join("other");
    git(&lab.base, &["clone", "-q", remote.to_str().unwrap(), other.to_str().unwrap()]);
    git(&other, &["config", "user.name", "Other"]);
    git(&other, &["config", "user.email", "other@example.com"]);
    commit_file(&other, "other.txt", "o");
    git(&other, &["push", "-q", "origin", "main"]);

    let wt = task(&lab, "feat2", "feat2.txt", "f");
    assert_eq!(runway(&wt, &["submit", "--wait"]).0, 0);
    assert_eq!(git(&remote, &["rev-parse", "main"]), git(&lab.root, &["rev-parse", "main"]));
    assert!(lab.root.join("other.txt").exists() && lab.root.join("feat2.txt").exists());
}

#[test]
fn a_clone_files_its_work_with_the_runner_it_follows() {
    let lab = lab("follow", GATE);
    assert_eq!(runway(&lab.root, &["init"]).0, 0);
    let client = lab.base.join("client");
    git(&lab.base, &["clone", "-q", lab.root.to_str().unwrap(), client.to_str().unwrap()]);
    git(&client, &["config", "user.name", "Client"]);
    git(&client, &["config", "user.email", "client@example.com"]);
    git(&client, &["config", "runway.remote", "origin"]);
    let there = Lab { base: lab.base.clone(), root: client.clone() };
    let runway_refs = |dir: &Path| git(dir, &["for-each-ref", "--format=%(refname)", "refs/runway/q", "refs/runway/failed", "refs/runway/in", "refs/runway/claim"]);

    let wt = task(&there, "feat", "feat.txt", "f");
    let (code, reply) = runway(&wt, &["submit", "--wait"]);
    assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{reply}");
    assert!(lab.root.join("feat.txt").exists() && client.join("feat.txt").exists());
    assert_eq!(git(&client, &["rev-parse", "main"]), git(&lab.root, &["rev-parse", "main"]));
    assert_eq!(runway(&client, &["status"]).1["worktrees"], serde_json::json!([]), "the landed worktree is back in the pool");
    assert_eq!(runway(&lab.root, &["status"]).1["worktrees"], serde_json::json!([]), "the runner holds no lease of a clone");

    let wt = task(&there, "bad", "BROKEN", "x");
    let (code, reply) = runway(&wt, &["submit", "--wait"]);
    assert_eq!((code, reply["card"]["gate"].as_str()), (1, Some("test")), "{reply}");
    let (code, mine) = runway_as(&client, "alice", &["claim"]);
    assert_eq!((code, mine["claimed_by"].as_str(), mine["worktree"].as_str()), (0, Some("alice"), wt.to_str()), "{mine}");
    let theirs = runway_as(&client, "bob", &["claim", "bad"]).1;
    assert!(theirs["error"].as_str().unwrap().contains("claimed by alice"), "{theirs}");
    assert_eq!(runway_as(&lab.root, "bob", &["status", "bad"]).1["claimed_by"], "alice");
    assert_eq!(runway(&client, &["retry", "bad"]).0, 0);
    assert_eq!(runway(&client, &["wait", "bad"]).0, 1);
    assert_eq!(runway(&client, &["cancel", "bad"]).0, 0);
    idle(&lab);
    assert_eq!((runway_refs(&lab.root), runway_refs(&client)), (String::new(), String::new()));

    // Anyone who can push can write in/: what is no request is dropped, and queues nothing.
    git(&client, &["push", "-q", "origin", "main:refs/runway/in/junk"]);
    assert_eq!(runway_refs(&lab.root), "");
    let (code, reply) = runway(&client, &["drain"]);
    assert!(code == 2 && reply["error"].as_str().unwrap().contains("follows origin"), "{reply}");
    assert!(runway(&client, &["pause"]).1["error"].as_str().unwrap().contains("run this there"));
}

#[test]
fn hooks_keep_direct_commits_and_pushes_off_the_target() {
    let lab = lab("hooks", &format!("push = 'origin'\n{GATE}"));
    let remote = lab.base.join("remote.git");
    git(&lab.base, &["init", "-q", "--bare", "-b", "main", remote.to_str().unwrap()]);
    git(&lab.root, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&lab.root, &["push", "-q", "origin", "main"]);
    runway(&lab.root, &["init"]);

    let (code, _, stderr) = run(&lab.root, "git", &["commit", "--allow-empty", "-m", "direct"], &[]);
    assert!(code != 0 && stderr.contains("git airfield start"), "{stderr}");
    git(&lab.root, &["commit", "-q", "--allow-empty", "--no-verify", "-m", "direct"]);
    let (code, _, stderr) = run(&lab.root, "git", &["push", "origin", "main"], &[]);
    assert!(code != 0 && stderr.contains("git airfield submit"), "{stderr}");
    assert_ne!(git(&remote, &["rev-parse", "main"]), git(&lab.root, &["rev-parse", "main"]));

    git(&lab.root, &["checkout", "-q", "-b", "side"]);
    git(&lab.root, &["commit", "-q", "--allow-empty", "-m", "on a branch"]);
    git(&lab.root, &["push", "-q", "origin", "side"]);
}

#[test]
fn a_killed_drain_leaves_nothing_to_repair() {
    let lab = lab("kill", "[[gate]]\nname = 'slow'\nrun = 'sleep 2'\n");
    let wt = task(&lab, "survivor", "s.txt", "s");
    runway(&wt, &["submit"]);
    kill_the_drain(&lab);
    eventually("the drain to die", || runway(&lab.root, &["status"]).1["draining"] == false);

    let (code, reply) = runway(&wt, &["wait"]);
    assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{reply}");
    assert_eq!(commits_on_main(&lab), 2);
}

fn kill_the_drain(lab: &Lab) {
    eventually("the drain to start", || runway(&lab.root, &["status"]).1["draining"] == true);
    let lock: Value = serde_json::from_str(&git(&lab.root, &["show", "-s", "--format=%s", "refs/runway/drain"])).unwrap();
    run(&lab.root, "kill", &["-KILL", &lock["pid"].to_string()], &[]);
}

#[test]
fn whoever_started_a_drain_notices_that_it_was_killed() {
    let lab = lab("zombie", "[[gate]]\nname = 'slow'\nrun = 'sleep 2'\n");
    let wt = task(&lab, "survivor", "s.txt", "s");
    // This process is the parent of the drain, and a killed child is there until its parent asks for it.
    let waiting = std::thread::spawn(move || runway(&wt, &["submit", "--wait"]));
    kill_the_drain(&lab);
    eventually("the next drain to land it", || commits_on_main(&lab) == 2);
    let (code, reply) = waiting.join().unwrap();
    assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{reply}");
}

#[test]
fn resubmit_and_cancel_during_verification_never_land_stale_work() {
    let lab = lab("race", "[[gate]]\nname = 'slow'\nrun = 'sleep 1'\n");
    let wt = task(&lab, "moving", "v1.txt", "1");
    runway(&wt, &["submit"]);
    eventually("the drain to start", || runway(&lab.root, &["status"]).1["draining"] == true);
    commit_file(&wt, "v2.txt", "2");
    let (code, reply) = runway(&wt, &["submit", "--wait"]);
    assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{reply}");
    assert!(lab.root.join("v2.txt").exists());
    assert_eq!(commits_on_main(&lab), 3);

    let wt = task(&lab, "dropped", "dropped.txt", "d");
    runway(&wt, &["submit"]);
    eventually("the drain to start", || runway(&lab.root, &["status"]).1["draining"] == true);
    assert_eq!(runway(&lab.root, &["cancel", "dropped"]).0, 0);
    idle(&lab);
    assert_eq!(commits_on_main(&lab), 3);
    assert_eq!(runway(&wt, &["wait"]).1["state"], "not_queued");
}

#[test]
fn a_cancel_during_verification_never_reaches_the_remote() {
    let lab = lab("push-race", "push = 'origin'\n[[gate]]\nname = 'slow'\nrun = 'sleep 1'\n");
    let remote = lab.base.join("remote.git");
    git(&lab.base, &["init", "-q", "--bare", "-b", "main", remote.to_str().unwrap()]);
    git(&lab.root, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&lab.root, &["push", "-q", "origin", "main"]);
    let before = git(&remote, &["rev-parse", "main"]);

    let wt = task(&lab, "dropped", "dropped.txt", "d");
    runway(&wt, &["submit"]);
    let logs = lab.root.join(".git/runway/logs");
    let gate_runs = || std::fs::read_dir(&logs).is_ok_and(|dir| dir.flatten().any(|log| log.file_name().to_string_lossy().ends_with("-slow.log")));
    eventually("the gate to start", gate_runs);
    assert_eq!(runway(&lab.root, &["cancel", "dropped"]).0, 0);
    idle(&lab);
    assert_eq!(git(&remote, &["rev-parse", "main"]), before, "cancelled work was pushed");
    assert_eq!(commits_on_main(&lab), 1);
}

#[test]
fn retry_lands_a_failed_item_without_a_new_commit() {
    let ok = "$(git rev-parse --git-common-dir)/../../ok";
    let lab = lab("retry", &format!("[[gate]]\nname = 'flaky'\nrun = 'test ! -f u.txt || test -f \"{ok}\"'\n"));
    let wt = task(&lab, "unlucky", "u.txt", "u");
    assert_eq!(runway(&wt, &["submit", "--wait"]).1["state"], "failed");
    assert_eq!(runway_as(&lab.root, "alice", &["claim", "unlucky"]).0, 0);

    std::fs::write(lab.base.join("ok"), "").unwrap();
    let (code, reply) = runway(&lab.root, &["retry", "unlucky"]);
    assert_eq!((code, reply["state"].as_str()), (0, Some("queued")), "{reply}");
    let (code, reply) = runway(&lab.root, &["wait", "unlucky"]);
    assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{reply}");
    assert!(lab.root.join("u.txt").exists());
    assert_eq!(git(&lab.root, &["for-each-ref", "refs/runway/claim", "refs/runway/failed", "refs/runway/q"]), "");
    let (code, reply) = runway(&lab.root, &["retry", "unlucky"]);
    assert!(code == 2 && reply["error"].as_str().unwrap().contains("no failed item"), "{reply}");
}

#[test]
fn fix_starts_the_fixer_on_demand_and_only_once() {
    let lab = lab("fix", GATE);
    let wt = task(&lab, "broken", "BROKEN", "x");
    assert_eq!(runway(&wt, &["submit", "--wait"]).0, 1);
    let (code, reply) = runway(&lab.root, &["fix", "broken"]);
    assert!(code == 2 && reply["error"].as_str().unwrap().contains("no `fixer`"), "{reply}");

    let fixer = "sleep 1 && git rm -q BROKEN && echo ok > fixed.txt && git add fixed.txt && git commit -qm fix && git airfield submit";
    std::fs::write(lab.root.join(".runway.toml"), format!("fixer = '{fixer}'\n{GATE}")).unwrap();
    let (code, reply) = runway(&lab.root, &["fix", "broken"]);
    assert_eq!((code, reply["fixer"].as_str()), (0, Some("started")), "{reply}");
    let (code, reply) = runway(&lab.root, &["fix", "broken"]);
    assert!(code == 2 && reply["error"].as_str().unwrap().contains("claimed by fixer"), "{reply}");
    eventually("the fixer's commit to land", || lab.root.join("fixed.txt").exists());
}

#[test]
fn impact_previews_the_targets_and_the_gates_for_a_branch() {
    let config = "impact = 'while read -r file; do echo \"//$file\"; done'\n\
        [[gate]]\nname = 'targets'\nrun = 'test -n \"$RUNWAY_TARGETS\"'\n\
        [[gate]]\nname = 'docs'\nrun = 'false'\npaths = ['docs/**']\n";
    let lab = lab("impact", config);
    let wt = task(&lab, "two", "a.txt", "a");
    commit_file(&wt, "b.txt", "b");

    let (code, reply) = runway(&wt, &["impact"]);
    assert_eq!(code, 0, "{reply}");
    assert_eq!(reply["files"], serde_json::json!(["a.txt", "b.txt"]));
    assert_eq!(reply["targets"], serde_json::json!(["//a.txt", "//b.txt"]));
    assert_eq!(reply["gates"], serde_json::json!([{ "gate": "targets", "runs": true }, { "gate": "docs", "runs": false }]));

    task(&lab, "clash", "a.txt", "other");
    task(&lab, "apart", "c.txt", "c");
    let overlap = runway(&wt, &["impact", "clash"]).1["overlap"].clone();
    assert_eq!(overlap, serde_json::json!({ "with": "clash", "independent": false, "files": ["a.txt"], "targets": ["//a.txt"] }));
    assert_eq!(runway(&wt, &["impact", "apart"]).1["overlap"]["independent"], true);
    assert_eq!(runway(&wt, &["submit", "--wait"]).0, 0);
}

#[test]
fn uninstall_removes_only_the_hooks_init_wrote() {
    let lab = lab("uninstall", GATE);
    runway(&lab.root, &["init"]);
    let foreign = lab.root.join(".git/hooks/pre-push");
    std::fs::write(&foreign, "#!/bin/sh\nexit 0\n").unwrap();

    let (code, reply) = runway(&lab.root, &["uninstall"]);
    assert_eq!((code, &reply["removed_hooks"]), (0, &serde_json::json!(["pre-commit", "post-receive"])), "{reply}");
    assert!(foreign.exists());
    git(&lab.root, &["commit", "-q", "--allow-empty", "-m", "direct, no hook left"]);
}

#[test]
fn init_replaces_the_hooks_from_before_the_tool_was_renamed() {
    let lab = lab("oldhooks", GATE);
    let hook = lab.root.join(".git/hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\n# git-runway managed hook\ngit runway hook pre-commit \"$@\"\n").unwrap();
    let (code, reply) = runway(&lab.root, &["init"]);
    assert_eq!((code, &reply["hooks"][1]), (0, &serde_json::json!({ "hook": "pre-commit", "installed": true })), "{reply}");
    assert!(std::fs::read_to_string(&hook).unwrap().contains("git airfield hook pre-commit"));
}

/// Runs only where `bazel` is on PATH: it starts real Bazel servers.
#[test]
fn the_bazel_starter_builds_only_what_a_change_affects() {
    if Command::new("bazel").arg("--version").output().is_err() {
        eprintln!("skipped: bazel is not on PATH");
        return;
    }
    let lab = lab("bazel", GATE);
    git(&lab.root, &["rm", "-q", ".runway.toml"]);
    let write = |path: &str, content: &str| {
        std::fs::create_dir_all(lab.root.join(path).parent().unwrap()).unwrap();
        std::fs::write(lab.root.join(path), content).unwrap();
    };
    write("MODULE.bazel", "module(name = \"lab\")\n");
    write(".bazelrc", &format!("startup --output_user_root={}/bazel --max_idle_secs=15\n", lab.base.display()));
    write(".gitignore", "bazel-*\n");
    write("lib/BUILD.bazel", "genrule(name = \"lib\", srcs = glob([\"*.txt\"]), outs = [\"lib.out\"], cmd = \"cat $(SRCS) > $@\", visibility = [\"//visibility:public\"])\n");
    write("lib/lib.txt", "lib\n");
    write("lib/extra.txt", "extra\n");
    write("app/BUILD.bazel", "genrule(name = \"app\", srcs = [\"//lib\", \"app.txt\"], outs = [\"app.out\"], cmd = \"cat $(SRCS) > $@\")\n");
    write("app/app.txt", "app\n");
    write("red/BUILD.bazel", "genrule(name = \"red\", srcs = [\"red.txt\"], outs = [\"red.out\"], cmd = \"echo red always fails; false\")\n");
    write("red/red.txt", "red\n");
    git(&lab.root, &["add", "-A"]);
    git(&lab.root, &["commit", "-q", "-m", "a bazel workspace"]);
    let (_, init) = runway(&lab.root, &["init"]);
    assert_eq!(init["created"], true, "{init}");
    assert!(std::fs::read_to_string(lab.root.join(".runway.toml")).unwrap().contains("bazel query"));

    let targets = |wt: &Path| {
        let (code, reply) = runway(wt, &["impact"]);
        assert_eq!(code, 0, "{reply}");
        let mut targets: Vec<String> = reply["targets"].as_array().unwrap().iter().map(|t| t.as_str().unwrap().to_string()).collect();
        targets.sort();
        targets
    };

    // //red:red never builds, so each landing below proves that it was left out.
    let lib = task(&lab, "lib-change", "lib/lib.txt", "lib 2\n");
    assert_eq!(targets(&lib), ["//app:app", "//lib:lib"]);
    let (code, reply) = runway(&lib, &["submit", "--wait"]);
    assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{reply}");

    let app = task(&lab, "app-change", "app/app.txt", "app 2\n");
    assert_eq!(targets(&app), ["//app:app"]);
    assert_eq!(runway(&app, &["submit", "--wait"]).0, 0);

    let red = task(&lab, "red-change", "red/red.txt", "red 2\n");
    assert_eq!(targets(&red), ["//red:red"]);
    let (code, reply) = runway(&red, &["submit", "--wait"]);
    assert_eq!((code, reply["card"]["gate"].as_str()), (1, Some("bazel")), "{reply}");
    assert_eq!(reply["card"]["targets"], serde_json::json!(["//red:red"]));
    assert_eq!(reply["card"]["failed"], serde_json::json!(["//red:red"]), "{reply}");
    assert!(reply["card"]["tail"].as_str().unwrap().contains("red always fails"), "{reply}");

    let (_, reply) = runway(&lab.root, &["start", "deletion"]);
    let deletion = PathBuf::from(reply["worktree"].as_str().unwrap());
    git(&deletion, &["rm", "-q", "lib/extra.txt"]);
    git(&deletion, &["commit", "-q", "-m", "drop a file that a glob picked up"]);
    assert_eq!(targets(&deletion), ["//..."], "a deleted file must select everything");

    let build = task(&lab, "build-change", "app/BUILD.bazel", "genrule(name = \"app\", srcs = [\"app.txt\"], outs = [\"app.out\"], cmd = \"cat $(SRCS) > $@\")\n");
    assert_eq!(targets(&build), ["//..."], "a build file change must select everything");
}

#[test]
fn concurrent_submits_all_land_exactly_once() {
    let lab = lab("concurrent", GATE);
    let worktrees: Vec<PathBuf> = (0..8).map(|n| task(&lab, &format!("c{n}"), &format!("c{n}.txt"), "c")).collect();
    std::thread::scope(|scope| {
        for wt in &worktrees {
            scope.spawn(move || {
                let (code, reply) = runway(wt, &["submit", "--wait"]);
                assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{reply}");
            });
        }
    });
    assert_eq!(commits_on_main(&lab), 9);
    assert_eq!(git(&lab.root, &["for-each-ref", "refs/runway/q", "refs/runway/failed"]), "");
}

#[test]
fn a_claim_belongs_to_one_agent_until_resubmit() {
    let lab = lab("claim", GATE);
    let wt = task(&lab, "bad", "BROKEN", "x");
    assert_eq!(runway(&wt, &["submit", "--wait"]).0, 1);
    let status = runway(&lab.root, &["status"]).1;
    assert_eq!(status["next"], serde_json::json!(["git airfield claim bad"]));
    assert_eq!((&status["worktrees"][0]["task"], &status["worktrees"][0]["state"]), (&serde_json::json!("bad"), &serde_json::json!("failed")));

    let (code, mine) = runway_as(&lab.root, "alice", &["claim"]);
    assert_eq!((code, mine["claimed_by"].as_str(), mine["worktree"].as_str()), (0, Some("alice"), wt.to_str()));
    assert_eq!(mine["card"]["gate"], "test");
    let (code, theirs) = runway_as(&lab.root, "bob", &["claim", "bad"]);
    assert!(code == 2 && theirs["error"].as_str().unwrap().contains("claimed by alice"), "{theirs}");
    assert!(runway_as(&lab.root, "bob", &["claim"]).1["error"].as_str().unwrap().contains("no failure is waiting"));
    assert_eq!(runway_as(&lab.root, "alice", &["claim", "bad"]).0, 0);

    git(&wt, &["rm", "-q", "BROKEN"]);
    git(&wt, &["commit", "-q", "-m", "fix"]);
    assert_eq!(runway(&wt, &["submit", "--wait"]).0, 0);
    assert_eq!(git(&lab.root, &["for-each-ref", "refs/runway/claim", "refs/runway/failed"]), "");
}

#[test]
fn the_fixer_repairs_a_failed_item_in_its_worktree() {
    let fixer = "git rm -q BROKEN && echo ok > fixed.txt && git add fixed.txt && git commit -qm fix && git airfield submit";
    let lab = lab("fixer", &format!("fixer = '{fixer}'\n{GATE}"));
    let wt = task(&lab, "needs-fix", "BROKEN", "x");
    // The fixer can land its repair before the wait looks: the wait's own answer proves nothing here.
    runway(&wt, &["submit", "--wait"]);
    eventually("the fixer's commit to land", || lab.root.join("fixed.txt").exists());
    assert!(!lab.root.join("BROKEN").exists());
    idle(&lab);
    let (_, stats) = runway(&lab.root, &["stats"]);
    assert_eq!((stats["failed"].as_u64(), stats["landed"].as_u64()), (Some(1), Some(1)), "{stats}");
}

#[test]
fn of_several_starts_of_one_task_the_first_keeps_its_branch() {
    let lab = lab("same-task", GATE);
    for round in 1..=5 {
        let name = format!("same-{round}");
        let replies: Vec<(i32, Value)> = std::thread::scope(|scope| {
            let starts: Vec<_> = (0..4).map(|_| scope.spawn(|| runway(&lab.root, &["start", &name]))).collect();
            starts.into_iter().map(|start| start.join().unwrap()).collect()
        });
        let wt = replies.iter().find(|(code, _)| *code == 0).unwrap_or_else(|| panic!("{replies:?}")).1["worktree"].as_str().unwrap();
        for (code, reply) in &replies {
            let taken = *code == 2 && reply["error"].as_str().unwrap().contains("already exists");
            assert!(taken || reply["worktree"] == wt, "{reply}");
        }
        assert_eq!(git(Path::new(wt), &["branch", "--show-current"]), name);
        assert_eq!(git(&lab.root, &["rev-parse", &name]), git(&lab.root, &["rev-parse", "main"]));
        assert_eq!(git(&lab.root, &["for-each-ref", "refs/runway/wt"]).lines().count(), round);
    }
}

#[test]
fn start_is_idempotent_and_release_keeps_unlanded_work() {
    let lab = lab("pool", GATE);
    let (_, first) = runway(&lab.root, &["start", "job"]);
    let (_, again) = runway(&lab.root, &["start", "job"]);
    assert_eq!((first["created"].as_bool(), again["created"].as_bool()), (Some(true), Some(false)));
    assert_eq!(first["worktree"], again["worktree"]);
    let wt = PathBuf::from(first["worktree"].as_str().unwrap());
    commit_file(&wt, "work.txt", "w");
    assert_eq!(runway(&lab.root, &["status"]).1["worktrees"][0]["state"], "working");

    let (code, kept) = runway(&lab.root, &["release", "job"]);
    assert!(code == 2 && kept["error"].as_str().unwrap().contains("1 commits of job"), "{kept}");
    assert!(wt.join("work.txt").exists());
    std::fs::write(wt.join("draft.txt"), "d").unwrap();
    let (code, released) = runway(&lab.root, &["release", "job", "--force"]);
    assert_eq!((code, released["kept"].as_str()), (0, Some("refs/runway/kept/job")), "{released}");
    assert!(!wt.join("work.txt").exists());
    assert_eq!(git(&lab.root, &["show", "refs/runway/kept/job:work.txt"]), "w");
    assert_eq!(git(&lab.root, &["show", "refs/runway/kept/job:draft.txt"]), "d");

    assert_eq!(runway(&lab.root, &["start", "--", "-evil"]).0, 2);
    std::fs::write(wt.join(".runway.toml"), "edited").unwrap();
    let (_, other) = runway(&lab.root, &["start", "other"]);
    assert_eq!(other["worktree"].as_str(), wt.to_str());
    assert_eq!(std::fs::read_to_string(wt.join(".runway.toml")).unwrap(), GATE);
}

#[test]
fn task_worktrees_use_the_configured_directory_and_command() {
    let config = format!("worktrees = '.agents/worktrees'\nworktree_cmd = 'tracewt'\n{GATE}");
    let lab = lab("wtconfig", &config);
    let bin = lab.base.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let shim = bin.join("git-tracewt");
    std::fs::write(&shim, "#!/bin/sh\necho \"$@\" >> \"$TRACE\"\nexec git worktree \"$@\"\n").unwrap();
    std::fs::set_permissions(&shim, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let trace = lab.base.join("trace");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let envs = [("PATH", path.as_str()), ("TRACE", trace.to_str().unwrap())];

    let (code, stdout, stderr) = run(&lab.root, BIN, &["start", "job"], &envs);
    assert_eq!(code, 0, "{stdout} {stderr}");
    let wt = lab.root.join(".agents/worktrees/slot-1");
    assert!(wt.join(".git").exists(), "{stdout}");
    assert!(std::fs::read_to_string(&trace).unwrap().starts_with("add "), "the task worktree was not made by worktree_cmd");

    commit_file(&wt, "a.txt", "a");
    let (code, reply) = runway(&wt, &["submit", "--wait"]);
    assert_eq!((code, reply["state"].as_str()), (0, Some("landed")), "{reply}");
    // The gate's own worktree is made by plain git worktree: one traced call, from start.
    assert_eq!(std::fs::read_to_string(&trace).unwrap().lines().count(), 1);
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]), git(&lab.root, &["rev-parse", "main"]));
}

#[test]
fn submit_refuses_work_that_would_not_be_queued() {
    let lab = lab("refuse", GATE);
    let (code, reply) = runway(&lab.root, &["submit"]);
    assert!(code == 2 && reply["error"].as_str().unwrap().contains("this is main"), "{reply}");

    let wt = task(&lab, "half", "done.txt", "d");
    std::fs::write(wt.join("done.txt"), "edited, not committed").unwrap();
    let (code, reply) = runway(&wt, &["submit"]);
    assert!(code == 2 && reply["error"].as_str().unwrap().contains("uncommitted"), "{reply}");
    assert_eq!(git(&lab.root, &["for-each-ref", "refs/runway/q"]), "");
}

#[test]
fn a_paths_gate_also_runs_for_non_ascii_file_names() {
    let lab = lab("paths", "[[gate]]\nname = 'src'\nrun = 'false'\npaths = ['src/**']\n");
    let docs = task(&lab, "docs", "notes.txt", "n");
    assert_eq!(runway(&docs, &["submit", "--wait"]).0, 0);

    let (_, reply) = runway(&lab.root, &["start", "unicode"]);
    let wt = PathBuf::from(reply["worktree"].as_str().unwrap());
    std::fs::create_dir(wt.join("src")).unwrap();
    commit_file(&wt, "src/żółw.txt", "z");
    let (code, reply) = runway(&wt, &["submit", "--wait"]);
    assert_eq!((code, reply["card"]["gate"].as_str()), (1, Some("src")), "{reply}");
}

#[test]
fn config_hooks_fire_on_landing_and_failure() {
    let hooks = "[hooks]\nlanded = 'echo $RUNWAY_ITEM >> ../landed.txt'\nfailed = 'cat > ../failed.json'\n";
    let lab = lab("cfg-hooks", &format!("{hooks}{GATE}"));
    let good = task(&lab, "good", "good.txt", "g");
    let bad = task(&lab, "bad", "BROKEN", "x");
    assert_eq!(runway(&good, &["submit", "--wait"]).0, 0);
    assert_eq!(runway(&bad, &["submit", "--wait"]).0, 1);

    let read = |name: &str| std::fs::read_to_string(lab.base.join(name)).unwrap_or_default();
    eventually("the landed hook", || read("landed.txt") == "good\n");
    eventually("the failed hook", || serde_json::from_str::<Value>(&read("failed.json")).is_ok());
    let failed: Value = serde_json::from_str(&read("failed.json")).unwrap();
    assert_eq!((failed["item"]["id"].as_str(), failed["card"]["gate"].as_str()), (Some("bad"), Some("test")));
}

#[test]
fn mcp_serves_the_same_commands() {
    let lab = lab("mcp", GATE);
    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"runway_status","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"runway_claim","arguments":{"id":"nope"}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"no/such"}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"runway_start","arguments":{"task":"login","goal":"Fix login"}}}"#,
    ];
    let mut server = Command::new(BIN)
        .arg("mcp")
        .current_dir(&lab.root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    server.stdin.take().unwrap().write_all(requests.join("\n").as_bytes()).unwrap();
    let out = server.wait_with_output().unwrap();
    let replies: Vec<Value> = String::from_utf8(out.stdout).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();

    assert_eq!(replies.len(), 6, "a notification must get no reply");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 10);
    let status: Value = serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!((status["target"].as_str(), replies[2]["result"]["isError"].as_bool()), (Some("main"), Some(false)));
    assert_eq!(replies[3]["result"]["isError"], true);
    assert_eq!(replies[4]["error"]["code"], -32601);
    let started: Value = serde_json::from_str(replies[5]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(started["goal"], "Fix login");
}

#[test]
fn task_goal_and_owner_survive_reopening_and_sync_but_not_slot_reuse() {
    let lab = lab("goal", GATE);
    let goal = "Fix login on mobile";
    let (code, first) = runway_as(&lab.root, "alice", &["start", "login", "--goal", goal]);
    assert_eq!(code, 0, "{first}");
    let wt = Path::new(first["worktree"].as_str().unwrap());
    let (_, reopened) = runway_as(&lab.root, "bob", &["start", "login", "--goal", "other"]);
    assert_eq!(reopened["created"], false);
    assert_eq!(reopened["goal"], goal);
    assert_eq!(reopened["by"], "alice");
    assert_eq!(runway(wt, &["sync"]).0, 0);
    let status = runway(&lab.root, &["status"]).1;
    assert_eq!(status["worktrees"][0]["goal"], goal);
    assert_eq!(status["worktrees"][0]["by"], "alice");
    assert_eq!(runway(&lab.root, &["release", "login"]).0, 0);
    let (_, next) = runway(&lab.root, &["start", "next"]);
    assert_eq!(next["worktree"], first["worktree"]);
    assert!(next["goal"].is_null());
}

#[test]
fn status_and_drain_agree_when_urgent_overtaking_is_disabled() {
    let lab = lab("urgent-window", &format!("batch = 1\nurgent_window_secs = 0\n{GATE}"));
    assert_eq!(runway(&lab.root, &["pause"]).0, 0);
    let first = task(&lab, "a", "ordinary", "a");
    let second = task(&lab, "b", "urgent", "b");
    assert_eq!(runway(&first, &["submit"]).0, 0);
    assert_eq!(runway(&second, &["submit", "--urgent"]).0, 0);
    let status = runway(&lab.root, &["status"]).1;
    assert_eq!(status["queue"][0]["id"], "a");
    assert_eq!(status["queue"][1]["priority"], "high");
    assert_eq!(runway(&lab.root, &["resume"]).0, 0);
    assert_eq!(runway(&lab.root, &["wait", "b"]).0, 0);
    idle(&lab);
    assert_eq!(git(&lab.root, &["log", "-2", "--format=%s", "main"]), "add urgent\nadd ordinary");
}
