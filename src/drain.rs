use crate::card::{self, Card};
use crate::config::{self, Config};
use crate::gate::{self, Failure};
use crate::git::{self, short, Replay, Repo};
use crate::hook;
use crate::plan;
use crate::search::{self, Found};
use crate::share::parallel;
use crate::spare;
use crate::state::{del, meta, now, put, same, Claim, Entry, Failed, Item, Lease, Lock, Pause, Snapshot, NS};
use crate::wt;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::fs::File;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

const FIXER_ATTEMPTS: u32 = 3;
const LOG_DAYS: u64 = 7;

/// Verifies and lands queued items until nothing is ready. One drain runs per repository.
pub fn drain(repo: &Repo) -> Result<Value> {
    if let Some(remote) = repo.remote() {
        bail!("this clone follows {remote}: the queue runs there");
    }
    let config = config::load(repo)?;
    let logs = repo.runway_dir().join("logs");
    std::fs::create_dir_all(&logs)?;
    prune_logs(&logs)?;
    let mut batches = 0;
    while lock(repo)? {
        let result = run_batches(repo, &config, &logs, &mut batches);
        repo.git(&["update-ref", "-d", &format!("{NS}drain")])?;
        if let Err(error) = result {
            pause(repo, &format!("drain stopped: {error:#}"))?;
            return Err(error);
        }
        // A submit that saw our lock started no drain of its own: look again after unlocking.
        if !has_work(repo, &config)? {
            break;
        }
    }
    Ok(json!({ "batches": batches }))
}

/// Starts a background drain unless one is running or the queue is paused.
pub fn ensure_drain(repo: &Repo, snap: &Snapshot) -> Result<()> {
    if repo.remote().is_some() || snap.sha("paused").is_some() || drain_pid(snap)?.is_some() {
        return Ok(());
    }
    std::fs::create_dir_all(repo.runway_dir())?;
    let log = File::options().create(true).append(true).open(repo.runway_dir().join("drain.log"))?;
    in_background(
        Command::new(std::env::current_exe()?)
            .arg("drain")
            .current_dir(repo.main_root())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log),
    )
}

/// Starts `command` in a process group of its own and does not wait for it.
pub fn in_background(command: &mut Command) -> Result<()> {
    let mut child = command.process_group(0).spawn()?;
    // Until its parent asks for it a child that ended is there as a zombie, and `alive` takes a killed drain for a
    // running one. `submit --wait` and the MCP server are such parents.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// The pid of the live drain, if any.
pub fn drain_pid(snap: &Snapshot) -> Result<Option<u32>> {
    let Some(lock) = snap.get::<Lock>("drain")? else { return Ok(None) };
    Ok(alive(lock.value.pid).then_some(lock.value.pid))
}

pub fn pause(repo: &Repo, reason: &str) -> Result<()> {
    let commit = meta(repo, &Pause { reason: reason.to_string(), at: now() }, None)?;
    repo.git(&["update-ref", &format!("{NS}paused"), &commit])?;
    Ok(())
}

// shortcut: a stale lock whose pid was reused by another process looks live,
// upgrade to pid plus process start time if `doctor` ever reports it.
fn alive(pid: u32) -> bool {
    let probe = Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status();
    probe.is_ok_and(|status| status.success())
}

fn lock(repo: &Repo) -> Result<bool> {
    let snap = Snapshot::load(repo)?;
    if drain_pid(&snap)?.is_some() {
        return Ok(false);
    }
    let mine = meta(repo, &Lock { pid: std::process::id(), at: now() }, None)?;
    git::tx(repo, &[put("drain", &mine, snap.sha("drain"))])
}

fn has_work(repo: &Repo, config: &Config) -> Result<bool> {
    let snap = Snapshot::load(repo)?;
    if snap.sha("paused").is_some() {
        return Ok(false);
    }
    let (queue, held) = queue_and_held(&snap)?;
    let items: Vec<Item> = queue.into_iter().map(|entry| entry.value).collect();
    let plan = plan::plan(&items, &held, config.batch, config.urgent_window_secs);
    Ok(!plan.batch.is_empty() || !plan.cycles.is_empty())
}

pub fn queue_and_held(snap: &Snapshot) -> Result<(Vec<Entry<Item>>, Vec<String>)> {
    let failed: Vec<Entry<Failed>> = snap.list("failed/")?;
    Ok((snap.list("q/")?, failed.into_iter().map(|entry| entry.name).collect()))
}

fn run_batches(repo: &Repo, config: &Config, logs: &Path, batches: &mut u32) -> Result<()> {
    while cycle(repo, config, logs)? {
        *batches += 1;
    }
    Ok(())
}

struct Probe<'a> {
    repo: &'a Repo,
    config: &'a Config,
    logs: &'a Path,
    tips: &'a [String],
    files: &'a [String],
    stamp: u64,
}

#[derive(Default)]
struct Tally {
    runs: usize,
    rounds: usize,
    retries: u32,
    gate_secs: f64,
    gate_wall_secs: f64,
}

/// One batch. Ok(true) means the queue changed and another cycle may find work.
fn cycle(repo: &Repo, config: &Config, logs: &Path) -> Result<bool> {
    let wall = Instant::now();
    let snap = Snapshot::load(repo)?;
    if snap.sha("paused").is_some() {
        return Ok(false);
    }
    let (queue, held) = queue_and_held(&snap)?;
    let items: Vec<Item> = queue.iter().map(|entry| entry.value.clone()).collect();
    let plan = plan::plan(&items, &held, config.batch, config.urgent_window_secs);
    let entry = |id: &String| queue.iter().find(|entry| &entry.value.id == id).expect("planned item is queued");

    if let Some(id) = plan.cycles.first() {
        let card = Card {
            reason: "cycle".into(),
            summary: format!("{id} waits for an item that waits for {id}"),
            fix: format!("git airfield cancel {id}, land the other item, then submit {id} again"),
            ..Default::default()
        };
        quarantine(repo, config, entry(id), card)?;
        return Ok(true);
    }
    if plan.batch.is_empty() {
        return Ok(false);
    }
    let Some(base) = sync_target(repo, config, config.push.as_deref())? else { return Ok(false) };

    // A stacked item brings only the commits above its parent's head at submit: the parent
    // lands first, also when it was amended since, and a cancel takes the whole stack.
    let heads: Vec<(&str, Vec<&str>)> = plan
        .batch
        .iter()
        .map(|id| (entry(id).value.head.as_str(), entry(id).value.cut.iter().map(String::as_str).collect()))
        .collect();
    let pending = git::pending(repo, &base, &heads)?;
    let mut tree = repo.git(&["rev-parse", &format!("{base}^{{tree}}")])?;
    let mut tips = vec![base.clone()];
    let mut batch: Vec<&Entry<Item>> = vec![];
    for (id, commits) in plan.batch.iter().zip(&pending) {
        let item = entry(id);
        match git::replay(repo, tips.last().unwrap(), &tree, commits)? {
            Replay::Tip { sha, tree: replayed } => {
                tips.push(sha);
                tree = replayed;
                batch.push(item);
            }
            // It may still apply if the items ahead of it fail: decide in the next cycle.
            Replay::Conflict(_) if !batch.is_empty() => break,
            Replay::Conflict(files) => {
                let card = Card {
                    reason: "conflict".into(),
                    summary: format!("{id} does not apply on {}@{}", config.target, short(&base)),
                    files,
                    tested: base.clone(),
                    fix: format!("on branch {id}: git airfield sync, resolve, then: git airfield submit --wait"),
                    ..Default::default()
                };
                quarantine(repo, config, item, card)?;
                log_event(repo, &json!({ "at": now(), "failed": id, "reason": "conflict" }))?;
                return Ok(true);
            }
        }
    }

    let n = batch.len();
    let files = git::changed(repo, &[&base, &tips[n]])?;
    let probe = Probe { repo, config, logs, tips: &tips, files: &files, stamp: now() };
    let mut tally = Tally::default();

    let whole = run_probes(&probe, &[n], &mut tally)?.remove(0);
    let (good, culprit) = match whole {
        None => (n, None),
        Some(fail) => {
            let base_green = snap.sha("green") == Some(base.as_str());
            let hint = suspect(&probe, n, &fail)?;
            let found = search::search(n, fail, config.jobs, base_green, hint, |prefixes| {
                run_probes(&probe, prefixes, &mut tally)
            })?;
            match found {
                Found::Culprit { good, bad, fail } => (good, Some((bad - 1, fail))),
                Found::BaseBroken(fail) => {
                    let reason = format!(
                        "{} is red with no queued item applied: gate `{}` fails on {} (log: {}). Fix {}, then: git airfield resume",
                        config.target,
                        fail.gate,
                        short(&base),
                        fail.log.display(),
                        config.target,
                    );
                    pause(repo, &reason)?;
                    return Ok(false);
                }
            }
        }
    };

    let landed = &batch[..good];
    let mut warnings = vec![];
    if good > 0 {
        if !land(repo, config, &base, &tips[good], landed, &mut warnings)? {
            return Ok(true);
        }
        after_land(repo, config, &snap, landed, &tips[good])?;
    }
    let mut event = json!({
        "at": now(),
        "size": n,
        "landed": landed.iter().map(|item| item.value.id.as_str()).collect::<Vec<_>>(),
        "waits": landed.iter().map(|item| now().saturating_sub(item.value.submitted_at)).collect::<Vec<_>>(),
        "tip": tips[good],
        "runs": tally.runs,
        "rounds": tally.rounds,
        "retries": tally.retries,
        "gate_s": tally.gate_secs,
        "overhead_ms": ((wall.elapsed().as_secs_f64() - tally.gate_wall_secs) * 1000.0).round(),
    });
    if !warnings.is_empty() {
        event["warn"] = json!(warnings);
    }
    if let Some((index, fail)) = culprit {
        let item = batch[index];
        event["failed"] = json!(item.value.id);
        event["reason"] = json!(format!("gate:{}", fail.gate));
        let on_top_of: Vec<String> = landed.iter().map(|item| item.value.id.clone()).collect();
        quarantine(repo, config, item, gate_card(config, &item.value, fail, &tips[index + 1], on_top_of))?;
    }
    log_event(repo, &event)?;
    Ok(true)
}

/// The first item whose own changes reach a target the gate listed in $RUNWAY_FAILED, as the
/// prefix that ends with it. One impact run per item, so only for a failure that names targets.
fn suspect(probe: &Probe, n: usize, fail: &Failure) -> Result<Option<usize>> {
    if fail.failed.is_empty() {
        return Ok(None);
    }
    // The run of the whole batch left it checked out here.
    let wt = probe.repo.runway_dir().join("verify").join("0");
    for index in 0..n {
        let files = git::changed(probe.repo, &[&probe.tips[index], &probe.tips[index + 1]])?;
        let label = format!("{}-i{index}", probe.stamp);
        let Ok(names) = gate::names(probe.config, &wt, files, probe.logs, &label)? else { return Ok(None) };
        if names.iter().any(|name| fail.failed.iter().any(|failed| gate::touches(name, failed))) {
            return Ok(Some(index + 1));
        }
    }
    Ok(None)
}

/// Verifies the given prefixes at once, one worktree each. None is a pass.
fn run_probes(probe: &Probe, prefixes: &[usize], tally: &mut Tally) -> Result<Vec<Option<Failure>>> {
    let slot = |index: usize| probe.repo.runway_dir().join("verify").join(index.to_string());
    for (index, &prefix) in prefixes.iter().enumerate() {
        git::checkout_clean(probe.repo, &slot(index), &probe.tips[prefix], None, None, vec![])?;
    }
    let verdicts: Vec<Result<gate::Verdict>> = std::thread::scope(|scope| {
        let running: Vec<_> = prefixes
            .iter()
            .enumerate()
            .map(|(index, &prefix)| {
                let label = format!("{}-p{prefix}", probe.stamp);
                let wt = slot(index);
                scope.spawn(move || gate::verify(probe.config, &wt, probe.files, probe.logs, &label))
            })
            .collect();
        running.into_iter().map(|thread| thread.join().expect("gate thread panicked")).collect()
    });

    tally.rounds += 1;
    tally.runs += prefixes.len();
    let mut slowest: f64 = 0.0;
    let mut fails = vec![];
    for verdict in verdicts {
        let verdict = verdict?;
        tally.gate_secs += verdict.secs;
        tally.retries += verdict.retries;
        slowest = slowest.max(verdict.secs);
        fails.push(verdict.fail);
    }
    tally.gate_wall_secs += slowest;
    Ok(fails)
}

/// Moves the target to `tip` and dequeues `items` in one ref transaction.
/// Ok(false): the target or an item changed meanwhile, nothing landed, plan again.
fn land(
    repo: &Repo,
    config: &Config,
    base: &str,
    tip: &str,
    items: &[&Entry<Item>],
    warnings: &mut Vec<String>,
) -> Result<bool> {
    if let Some(remote) = &config.push {
        // A resubmit or cancel during the gates must stop the push: after it, nothing can.
        let mut unchanged = vec![format!("verify refs/heads/{} {base}", config.target)];
        unchanged.extend(items.iter().map(|item| format!("verify {NS}q/{} {}", item.name, item.sha)));
        if !git::tx(repo, &unchanged)? {
            return Ok(false);
        }
        let spec = format!("{tip}:refs/heads/{}", config.target);
        let out = git::run(&repo.root, &["push", "--quiet", remote, &spec], &[("RUNWAY_DRAIN", "1")], None)?;
        if !out.ok() {
            if out.stderr.contains("non-fast-forward") || out.stderr.contains("fetch first") {
                return Ok(false);
            }
            bail!("git push {remote} failed: {}", out.stderr.trim());
        }
    }
    let mut lines = vec![
        format!("update refs/heads/{} {tip} {base}", config.target),
        format!("update {NS}green {tip}"),
    ];
    for item in items {
        lines.push(del(&format!("q/{}", item.name), &item.sha));
    }
    if !git::tx(repo, &lines)? {
        return Ok(false);
    }
    sync_checkouts(repo, &config.target, base, tip, warnings)?;
    Ok(true)
}

/// Brings worktrees that have the target checked out to its new tip, keeping local edits.
fn sync_checkouts(repo: &Repo, target: &str, old: &str, new: &str, warnings: &mut Vec<String>) -> Result<()> {
    for wt in git::worktrees(repo)? {
        if wt.branch.as_deref() != Some(target) {
            continue;
        }
        let moved = git::run(&wt.path, &["read-tree", "-m", "-u", old, new], &[], None)?;
        if !moved.ok() {
            warnings.push(format!(
                "{} has local edits that clash with {}: git stash && git reset --hard && git stash pop",
                wt.path.display(),
                short(new),
            ));
        }
    }
    Ok(())
}

fn after_land(repo: &Repo, config: &Config, snap: &Snapshot, items: &[&Entry<Item>], tip: &str) -> Result<()> {
    if spare::path(repo).exists() {
        hook::in_background(repo, "refill")?;
    }
    let leases: Vec<Entry<Lease>> = snap.list("wt/")?;
    let leased: Vec<(&Entry<Item>, &Entry<Lease>)> =
        items.iter().filter_map(|item| Some((*item, leases.iter().find(|lease| Some(&lease.value.task) == item.value.branch.as_ref())?))).collect();
    // Git reads a whole worktree to answer this.
    let settled = parallel(leased.len(), |at| wt::settled(repo, config, leased[at].1, Some(&leased[at].0.value.head)));
    for ((_, lease), settled) in leased.iter().zip(settled) {
        if let Ok(tips) = settled? {
            wt::free(repo, config, lease, &tips)?;
        }
    }
    for item in items {
        if let Some(hook) = &config.hooks.landed {
            let input = json!({ "id": item.value.id, "head": item.value.head, "tip": tip }).to_string();
            let envs = [("RUNWAY_ITEM", item.value.id.as_str()), ("RUNWAY_TIP", tip)];
            spawn_detached(repo, hook, &repo.main_root(), &envs, &input, &format!("hook-landed-{}", item.value.id))?;
        }
    }
    Ok(())
}

fn quarantine(repo: &Repo, config: &Config, entry: &Entry<Item>, card: Card) -> Result<()> {
    let item = &entry.value;
    let failed = Failed { item: item.clone(), card: card::bounded(card), failed_at: now() };
    let commit = meta(repo, &failed, Some(&item.head))?;
    let lines = [del(&format!("q/{}", entry.name), &entry.sha), format!("update {NS}failed/{} {commit}", entry.name)];
    // Lost: the item was resubmitted or cancelled meanwhile, so this verdict is about old work.
    if !git::tx(repo, &lines)? {
        return Ok(());
    }

    if let Some(hook) = &config.hooks.failed {
        let input = serde_json::to_string(&failed)?;
        spawn_detached(repo, hook, &repo.main_root(), &failure_envs(&failed), &input, &format!("hook-failed-{}", item.id))?;
    }
    if let Some(fixer) = config.fixer.as_deref().filter(|_| item.attempt <= FIXER_ATTEMPTS) {
        start_fixer(repo, fixer, &Entry { name: entry.name.clone(), sha: commit, value: failed }, None)?;
    }
    Ok(())
}

fn failure_envs(failed: &Failed) -> [(&str, &str); 2] {
    [("RUNWAY_ITEM", failed.item.id.as_str()), ("RUNWAY_REASON", failed.card.reason.as_str())]
}

/// Runs `fixer` in the worktree that has the failed branch checked out, claimed as "fixer",
/// and returns its log. `claim` is the claim ref as the caller saw it, None for no claim.
/// Ok(None): no worktree has the branch, someone claimed the item first, or it was resubmitted.
pub fn start_fixer(repo: &Repo, fixer: &str, entry: &Entry<Failed>, claim: Option<&str>) -> Result<Option<PathBuf>> {
    let failed = &entry.value;
    let item = &failed.item;
    let checkout = git::worktrees(repo)?.into_iter().find(|wt| wt.branch.is_some() && wt.branch == item.branch);
    let Some(checkout) = checkout else { return Ok(None) };
    let mine = meta(repo, &Claim { by: "fixer".into(), at: now() }, None)?;
    let still_failed = same(&format!("failed/{}", item.id), Some(&entry.sha));
    if !git::tx(repo, &[put(&format!("claim/{}", item.id), &mine, claim), still_failed])? {
        return Ok(None);
    }
    let input = serde_json::to_string(failed)?;
    spawn_detached(repo, fixer, &checkout.path, &failure_envs(failed), &input, &format!("fixer-{}", item.id)).map(Some)
}

fn gate_card(config: &Config, item: &Item, fail: Failure, tested: &str, on_top_of: Vec<String>) -> Card {
    let how = match (fail.timed_out, fail.exit_code) {
        (true, _) => "timed out".to_string(),
        (false, Some(code)) => format!("exited with code {code}"),
        (false, None) => "was killed by a signal".to_string(),
    };
    let stack = if on_top_of.is_empty() { String::new() } else { format!(" plus {} queued items that pass without it", on_top_of.len()) };
    Card {
        reason: if fail.timed_out { "timeout".into() } else { "gate_failed".into() },
        summary: format!("gate `{}` {how} with {} applied on {}{stack}", fail.gate, item.id, config.target),
        gate: Some(fail.gate),
        exit_code: fail.exit_code,
        targets: fail.targets,
        failed: fail.failed,
        on_top_of,
        tail: fail.tail,
        log: fail.log.display().to_string(),
        tested: tested.to_string(),
        fix: format!("commit a fix on branch {}, then: git airfield submit --wait", item.id),
        ..Default::default()
    }
}

/// The target sha to build on. With a push remote, first takes what landed there.
/// None: local and remote diverged and the queue is now paused.
pub fn sync_target(repo: &Repo, config: &Config, remote: Option<&str>) -> Result<Option<String>> {
    let target_ref = format!("refs/heads/{}", config.target);
    let local = repo.git(&["rev-parse", "--verify", &target_ref])?;
    let Some(remote) = remote else { return Ok(Some(local)) };

    let tracking = format!("refs/remotes/{remote}/{}", config.target);
    let fetched = repo.try_git(&["fetch", "--quiet", remote, &format!("+{target_ref}:{tracking}")])?;
    if !fetched.ok() {
        // A remote without the target branch yet: the first push creates it.
        if fetched.stderr.contains("couldn't find remote ref") {
            return Ok(Some(local));
        }
        bail!("git fetch {remote} failed: {}", fetched.stderr.trim());
    }
    let theirs = repo.git(&["rev-parse", "--verify", &tracking])?;
    if git::is_ancestor(repo, &theirs, &local)? {
        return Ok(Some(local));
    }
    if !git::is_ancestor(repo, &local, &theirs)? {
        let reason = format!(
            "{} and {remote}/{} diverged. Rebase or reset {}, then: git airfield resume",
            config.target, config.target, config.target
        );
        pause(repo, &reason)?;
        return Ok(None);
    }
    let mut warnings = vec![];
    if git::tx(repo, &[format!("update {target_ref} {theirs} {local}")])? {
        sync_checkouts(repo, &config.target, &local, &theirs, &mut warnings)?;
    }
    Ok(Some(repo.git(&["rev-parse", "--verify", &target_ref])?))
}

/// Appends to the event chain at refs/runway/log. Only the drain writes it.
/// Appends to the event chain. The drain and the post-receive hook both write it.
pub fn log_event(repo: &Repo, event: &Value) -> Result<()> {
    loop {
        let last = repo.try_git(&["rev-parse", "--verify", "--quiet", &format!("{NS}log")])?;
        let parent = last.ok().then(|| last.stdout.trim().to_string());
        let commit = git::meta_commit(repo, &event.to_string(), parent.as_deref())?;
        if git::tx(repo, &[put("log", &commit, parent.as_deref())])? {
            return Ok(());
        }
    }
}

/// Starts `cmd` with `input` on stdin and returns the log it writes to.
fn spawn_detached(repo: &Repo, cmd: &str, cwd: &Path, envs: &[(&str, &str)], input: &str, label: &str) -> Result<PathBuf> {
    let logs = repo.runway_dir().join("logs");
    let label = label.replace('/', "_");
    let input_path = logs.join(format!("{label}.json"));
    std::fs::write(&input_path, input)?;
    let log_path = logs.join(format!("{label}.log"));
    let log = File::create(&log_path)?;
    in_background(
        Command::new("sh")
            .args(["-c", cmd])
            .current_dir(cwd)
            .envs(envs.iter().copied())
            .stdin(File::open(&input_path)?)
            .stdout(log.try_clone()?)
            .stderr(log),
    )?;
    Ok(log_path)
}

fn prune_logs(logs: &Path) -> Result<()> {
    let limit = Duration::from_secs(LOG_DAYS * 24 * 3600);
    for entry in std::fs::read_dir(logs)? {
        let entry = entry?;
        let age = SystemTime::now().duration_since(entry.metadata()?.modified()?).unwrap_or_default();
        if age > limit {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}
