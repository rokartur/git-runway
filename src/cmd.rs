use crate::config::{self, Config};
use crate::drain::{drain_pid, ensure_drain, log_event, queue_and_held, start_fixer, sync_target};
use crate::gate;
use crate::git::{self, short, Repo};
use crate::hook;
use crate::plan;
use crate::state::{del, meta, now, put, same, Claim, Entry, Failed, Item, Lease, Pause, Priority, Request, Snapshot, NS};
use crate::wt;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const GUIDE: &str = include_str!("../GUIDE.md");

/// Who is acting: $RUNWAY_AGENT, or the worktree's directory name.
pub fn agent(repo: &Repo) -> String {
    let named = std::env::var("RUNWAY_AGENT").ok().filter(|name| !name.is_empty());
    named.unwrap_or_else(|| repo.root.file_name().unwrap_or_default().to_string_lossy().into_owned())
}

/// The configured worktree directory; the default when the config does not load, so that
/// `init` and `uninstall` still work on a broken config.
pub fn worktrees_dir(repo: &Repo) -> String {
    config::load(repo).map_or_else(|_| config::default_worktrees(), |config| config.worktrees)
}

pub fn init(repo: &Repo) -> Result<Value> {
    let path = repo.main_root().join(config::FILE);
    let created = !path.exists();
    if created {
        std::fs::write(&path, config::starter(&repo.main_root()))?;
    }
    let exclude = repo.common.join("info").join("exclude");
    let excluded = std::fs::read_to_string(&exclude).unwrap_or_default();
    let ignored = format!("{}/", worktrees_dir(repo));
    if !excluded.lines().any(|line| line == ignored) {
        std::fs::create_dir_all(exclude.parent().unwrap())?;
        let mut file = std::fs::File::options().create(true).append(true).open(&exclude)?;
        writeln!(file, "{ignored}")?;
    }
    Ok(json!({
        "config": path,
        "created": created,
        "hooks": hook::install(repo)?,
        "next": [
            format!("edit {}: set the [[gate]] commands", path.display()),
            "git airfield doctor",
            "git airfield guide   # paste into AGENTS.md",
        ],
    }))
}

pub fn submit(repo: &Repo, urgent: bool, wait: bool) -> Result<Value> {
    let config = config::load(repo)?;
    let target = &config.target;
    let head = repo.head.clone().context("there is no commit yet")?;
    let branch = git::current_branch(&repo.root)?;
    if branch.as_ref() == Some(target) {
        bail!("this is {target}: commit on a task branch (git airfield start <task>), then submit there");
    }
    // With --wait nobody is told about untracked files, and git does not have to look for them.
    let status = repo.git(&["status", "--porcelain", if wait { "--untracked-files=no" } else { "--untracked-files=normal" }])?;
    let (untracked, changed): (Vec<&str>, Vec<&str>) = status.lines().partition(|line| line.starts_with("??"));
    if !changed.is_empty() {
        bail!("uncommitted changes would not be queued: commit them, then submit again");
    }
    if git::unlanded(repo, target, &head, &[])?.is_empty() {
        bail!("nothing to land: every commit here is already on {target}");
    }
    let id = branch.clone().unwrap_or_else(|| format!("detached-{}", short(&head)));
    let priority = if urgent { Priority::High } else { Priority::Normal };
    let queued = match repo.remote() {
        Some(remote) => {
            request(repo, &config, remote, "submit", &id, Some(&head), priority)?;
            None
        }
        None => {
            let item = enqueue(repo, target, &id, &head, branch, priority, &agent(repo))?;
            if !wait {
                ensure_drain(repo, &Snapshot::load(repo)?)?;
            }
            Some(item)
        }
    };
    if wait {
        return wait_for(repo, Some(id));
    }

    let mut reply = json!({
        "id": id,
        "state": "queued",
        "head": head,
        "after": queued.map(|item| item.after),
        "next": [format!("git airfield wait {id}")],
    });
    if !untracked.is_empty() {
        reply["warning"] = json!(format!("{} untracked files are not part of this submit", untracked.len()));
    }
    Ok(reply)
}

/// Puts `head` in the queue as `id`, in place of an earlier submit or failure of that id.
fn enqueue(repo: &Repo, target: &str, id: &str, head: &str, branch: Option<String>, priority: Priority, by: &str) -> Result<Item> {
    let unlanded = repo.git(&["rev-list", &format!("{target}..{head}")])?;
    let mine: HashSet<&str> = unlanded.lines().collect();
    loop {
        let snap = Snapshot::load(repo)?;
        let queued: Vec<Entry<Item>> = snap.list("q/")?;
        let failed: Vec<Entry<Failed>> = snap.list("failed/")?;
        let prior = failed.iter().find(|entry| entry.name == id);

        // A stack: this branch contains the head of another item that has not landed.
        let others: Vec<&Item> = queued.iter().map(|q| &q.value).chain(failed.iter().map(|f| &f.value.item)).collect();
        let (mut after, mut cut) = (vec![], vec![]);
        for other in &others {
            if other.id != id && other.head != head && mine.contains(other.head.as_str()) {
                after.push(other.id.clone());
                cut.push(other.head.clone());
            }
        }
        // The parent was amended since: this branch holds its old commits, below the lease's base.
        let lease = snap.list::<Lease>("wt/")?.into_iter().map(|lease| lease.value).find(|lease| Some(&lease.task) == branch.as_ref());
        if let Some(Lease { from: Some(parent), base, .. }) = lease {
            let waits = others.iter().any(|other| other.id == parent);
            if waits && !after.contains(&parent) && mine.contains(base.as_str()) {
                after.push(parent);
                cut.push(base);
            }
        }
        let item = Item {
            id: id.to_string(),
            head: head.to_string(),
            branch: branch.clone(),
            priority,
            submitted_at: now(),
            after,
            cut,
            by: by.to_string(),
            attempt: prior.map_or(1, |entry| entry.value.item.attempt + 1),
        };
        let commit = meta(repo, &item, Some(head))?;
        let mut lines = vec![put(&format!("q/{id}"), &commit, snap.sha(&format!("q/{id}")))];
        // Every ref of the item is named, also an absent one: formal/Runway.tla counts on it.
        for stale in [format!("failed/{id}"), format!("claim/{id}")] {
            lines.push(match snap.sha(&stale) {
                Some(sha) => del(&stale, sha),
                None => same(&stale, None),
            });
        }
        if git::tx(repo, &lines)? {
            return Ok(item);
        }
    }
}

/// In a clone that follows a runner: brings the runner's queue and target here.
fn mirror(repo: &Repo, config: &Config) -> Result<()> {
    let Some(remote) = repo.remote() else { return Ok(()) };
    // Worktree leases and kept work are this clone's own: they are neither fetched nor pruned.
    repo.git(&["fetch", "--quiet", "--prune", remote, "+refs/runway/*:refs/runway/*", "^refs/runway/wt/*", "^refs/runway/kept/*"])?;
    if sync_target(repo, config, Some(remote))?.is_none() {
        bail!("{} here and on {remote} diverged: reset it to {remote}/{}", config.target, config.target);
    }
    Ok(())
}

/// Asks the runner this clone follows to run `op` on `id`. Ok: its post-receive hook did it.
fn request(repo: &Repo, config: &Config, remote: &str, op: &str, id: &str, head: Option<&str>, priority: Priority) -> Result<()> {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
    let request = Request { op: op.into(), id: id.into(), by: agent(repo), head: head.unwrap_or_default().into(), priority, nonce };
    let commit = meta(repo, &request, head)?;
    repo.git(&["push", "--quiet", remote, &format!("+{commit}:{NS}in/{id}")])?;
    mirror(repo, config)?;
    if Snapshot::load(repo)?.sha(&format!("in/{id}")) == Some(commit.as_str()) {
        bail!("{remote} did not take the request: run `git airfield init` there, it installs the post-receive hook");
    }
    if let Some(event) = events(repo, Some(50))?.iter().find(|event| event["request"] == json!(nonce)) {
        bail!("{remote} refused: {}", event["why"].as_str().unwrap_or_default());
    }
    Ok(())
}

/// Runs what clones that follow this repository pushed to in/<id>. Returns how many it took.
pub fn intake(repo: &Repo, config: &Config) -> Result<usize> {
    let snap = Snapshot::load(repo)?;
    let mut taken = 0;
    for (name, sha, text) in snap.raw("in/") {
        // Taken first, so a request that two pushes see at once runs once.
        if !git::tx(repo, &[del(&format!("in/{name}"), sha)])? {
            continue;
        }
        taken += 1;
        // Anyone who can push writes these: text that is no request is refused as an unknown one.
        let request: Request = serde_json::from_str(text).unwrap_or_default();
        if let Err(error) = apply(repo, &config.target, name, &request) {
            log_event(repo, &json!({ "at": now(), "rejected": name, "request": request.nonce, "why": format!("{error:#}") }))?;
        }
    }
    Ok(taken)
}

fn apply(repo: &Repo, target: &str, name: &str, request: &Request) -> Result<()> {
    let id = request.id.as_str();
    if id != name || !repo.try_git(&["check-ref-format", "--branch", id])?.ok() {
        bail!("{id:?} is not a branch name, or not the one the request was pushed as");
    }
    match request.op.as_str() {
        "submit" => {
            let head = request.head.as_str();
            let sha = head.len() >= 40 && head.bytes().all(|byte| byte.is_ascii_hexdigit());
            if !sha || !repo.try_git(&["cat-file", "-e", &format!("{head}^{{commit}}")])?.ok() {
                bail!("head {head:?} is not a commit here");
            }
            if git::unlanded(repo, target, head, &[])?.is_empty() {
                bail!("nothing to land: every commit of {id} is already on {target}");
            }
            // No branch: the worktree and the branch are in the clone, not here.
            enqueue(repo, target, id, head, None, request.priority, &request.by)?;
        }
        "cancel" => drop(cancel(repo, id)?),
        "retry" => drop(retry(repo, id)?),
        "claim" => drop(claim_seen(repo, &Snapshot::load(repo)?, id, &request.by)?),
        other => bail!("unknown request {other:?}"),
    }
    Ok(())
}

/// Blocks until the item lands or cannot land without someone acting.
pub fn wait_for(repo: &Repo, id: Option<String>) -> Result<Value> {
    let config = config::load(repo)?;
    let id = match id {
        Some(id) => id,
        None => git::current_branch(&repo.root)?.context("detached HEAD: pass the item id")?,
    };
    let started = Instant::now();
    let mut drain_started: Option<Instant> = None;
    let mut seen: Option<Item> = None;
    let mut log_without_trace = None;
    let mut log_while_queued = None;
    loop {
        mirror(repo, &config)?;
        let snap = Snapshot::load(repo)?;
        if let Some(failed) = snap.get::<Failed>(&format!("failed/{id}"))? {
            return failed_reply(&snap, &failed.value);
        }
        let Some(item) = snap.get::<Item>(&format!("q/{id}"))? else {
            let log = snap.sha("log").map(String::from);
            let Some(reply) = gone_reply(repo, &config, &id, seen.as_ref())? else {
                // A batch is logged after its worktrees are recycled: a branch that is gone may have
                // landed in a batch not logged yet.
                // shortcut: an unrelated event logged in that window ends the wait, upgrade to a batch id in the drain lock.
                if drain_pid(&snap)?.is_some() && *log_without_trace.get_or_insert_with(|| log.clone()) == log {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                bail!("no item {id}: nothing is queued or failed under that id");
            };
            // The drain logs the batch after it recycled the landed worktrees: until then
            // an agent that got "landed" could write into a worktree about to be cleaned.
            let recycling = repo.remote().is_none() && seen.is_some() && snap.sha("log").map(String::from) == log_while_queued && drain_pid(&snap)?.is_some();
            if reply["state"] == "landed" && recycling {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            // The runner recycles its own worktrees, not the ones of a clone.
            let lease = snap.list::<Lease>("wt/")?.into_iter().find(|lease| lease.value.task == id);
            if let Some(lease) = lease.filter(|_| repo.remote().is_some() && reply["state"] == "landed") {
                let tip = repo.git(&["rev-parse", &format!("refs/heads/{id}")])?;
                if let Ok(tips) = wt::settled(repo, &config, &lease, Some(&tip))? {
                    wt::free(repo, &config, &lease, &tips)?;
                }
            }
            return Ok(reply);
        };
        seen = Some(item.value);
        log_while_queued = snap.sha("log").map(String::from);
        if let Some(pause) = snap.get::<Pause>("paused")? {
            return Ok(json!({ "id": id, "state": "paused", "reason": pause.value.reason, "next": ["git airfield resume"] }));
        }
        if let Some(on) = blocked_on_failed(&snap, &id)? {
            return Ok(json!({
                "id": id,
                "state": "blocked",
                "blocked_on": on,
                "next": [format!("git airfield status {on}"), format!("git airfield wait {id}   # after {on} is fixed")],
            }));
        }
        // It takes a moment until a drain has its lock. One started meanwhile would only find that taken.
        if drain_started.is_none_or(|at| at.elapsed() > Duration::from_secs(1)) {
            ensure_drain(repo, &snap)?;
            drain_started = Some(Instant::now());
        }
        // Every look starts a git process: often for a gate of a second, seldom for one of ten minutes.
        std::thread::sleep((started.elapsed() / 10).clamp(Duration::from_millis(20), Duration::from_secs(1)));
    }
}

/// The failed item this one waits for, directly or through its stack.
fn blocked_on_failed(snap: &Snapshot, id: &str) -> Result<Option<String>> {
    let (queue, held) = queue_and_held(snap)?;
    let items: Vec<Item> = queue.into_iter().map(|entry| entry.value).collect();
    let plan = plan::plan(&items, &held, usize::MAX, None);
    let blockers: HashMap<_, _> = plan.blocked.iter().map(|(id, on)| (id.as_str(), on.as_str())).collect();
    let mut waiting = id;
    while let Some(&on) = blockers.get(waiting) {
        waiting = on;
    }
    if held.iter().any(|failed| failed == waiting) {
        return Ok(Some(waiting.to_owned()));
    }
    Ok(None)
}

/// None when neither a branch nor a logged batch knows the id.
fn gone_reply(repo: &Repo, config: &Config, id: &str, seen: Option<&Item>) -> Result<Option<Value>> {
    let (head, cuts) = match seen {
        Some(item) => (item.head.clone(), item.cut.clone()),
        None => {
            let branch = repo.try_git(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{id}")])?;
            if !branch.ok() {
                // Landed earlier: its worktree was recycled and the branch deleted with it.
                let landed = |event: &Value| event["landed"].as_array().is_some_and(|ids| ids.iter().any(|landed| landed == id));
                let event = events(repo, None)?.into_iter().find(landed);
                return Ok(event.map(|event| json!({ "id": id, "state": "landed", "target": config.target, "tip": event["tip"] })));
            }
            // A stacked branch holds its parent's commits below the base its lease recorded.
            let leases: Vec<Entry<Lease>> = Snapshot::load(repo)?.list("wt/")?;
            let stacked = leases.into_iter().find(|lease| lease.value.task == id && lease.value.from.is_some());
            (branch.stdout.trim().to_string(), stacked.map(|lease| lease.value.base).into_iter().collect())
        }
    };
    if !git::unlanded(repo, &config.target, &head, &cuts)?.is_empty() {
        return Ok(Some(json!({ "id": id, "state": "not_queued", "next": ["git airfield submit --wait"] })));
    }
    let tip = repo.git(&["rev-parse", &config.target])?;
    Ok(Some(json!({ "id": id, "state": "landed", "target": config.target, "tip": tip })))
}

fn failed_reply(snap: &Snapshot, failed: &Failed) -> Result<Value> {
    let id = &failed.item.id;
    Ok(json!({
        "id": id,
        "state": "failed",
        "attempt": failed.item.attempt,
        "claimed_by": snap.claimed_by(id)?,
        "card": failed.card,
    }))
}

pub fn status(repo: &Repo, id: Option<String>) -> Result<Value> {
    read_status(repo, id, false)
}

/// Keep details in the same snapshot so moving the cursor needs no Git calls.
pub fn dashboard(repo: &Repo) -> Result<Value> {
    read_status(repo, None, true)
}

fn read_status(repo: &Repo, id: Option<String>, details: bool) -> Result<Value> {
    let config = config::load(repo)?;
    mirror(repo, &config)?;
    let snap = Snapshot::load(repo)?;
    if let Some(id) = id {
        if let Some(failed) = snap.get::<Failed>(&format!("failed/{id}"))? {
            return failed_reply(&snap, &failed.value);
        }
        let item = snap.get::<Item>(&format!("q/{id}"))?.with_context(|| format!("no item {id}"))?;
        return Ok(json!({ "id": id, "state": "queued", "blocked_on": blocked_on_failed(&snap, &id)?, "item": item.value }));
    }

    let (queue, held) = queue_and_held(&snap)?;
    let items: Vec<Item> = queue.into_iter().map(|entry| entry.value).collect();
    let plan = plan::plan(&items, &held, usize::MAX, config.urgent_window_secs);
    let by_id: HashMap<_, _> = items.iter().map(|item| (&item.id, item)).collect();
    let row = |id: &String, state: &str, on: Option<&String>| {
        let item = by_id[id];
        let mut row = json!({
            "id": id, "state": state, "after": item.after, "blocked_on": on,
            "by": item.by, "priority": item.priority, "age_s": now().saturating_sub(item.submitted_at),
        });
        if details {
            row["head"] = json!(item.head);
        }
        row
    };
    let mut rows: Vec<Value> = plan.batch.iter().map(|id| row(id, "queued", None)).collect();
    rows.extend(plan.blocked.iter().map(|(id, on)| row(id, "blocked", Some(on))));
    rows.extend(plan.cycles.iter().map(|id| row(id, "cycle", None)));

    let failed: Vec<Entry<Failed>> = snap.list("failed/")?;
    let mut failures = vec![];
    let mut next = vec![];
    for entry in &failed {
        let claimed_by = snap.claimed_by(&entry.name)?;
        if claimed_by.is_none() {
            next.push(format!("git airfield claim {}", entry.name));
        }
        let mut failure = json!({
            "id": entry.name,
            "reason": entry.value.card.reason,
            "summary": entry.value.card.summary,
            "claimed_by": claimed_by,
            "attempt": entry.value.item.attempt,
            "age_s": now().saturating_sub(entry.value.failed_at),
        });
        if details {
            failure["card"] = json!(entry.value.card);
            failure["state"] = json!("failed");
        }
        failures.push(failure);
    }
    let paused = snap.get::<Pause>("paused")?.map(|pause| pause.value.reason);
    // The pid in a runner's lock means nothing on this machine: there the lock itself counts.
    let draining = if repo.remote().is_some() { snap.sha("drain").is_some() } else { drain_pid(&snap)?.is_some() };
    if paused.is_some() {
        next.push("git airfield resume".into());
    }
    let mut states: HashMap<_, _> = held.iter().map(|id| (id, "failed")).collect();
    states.extend(plan.batch.iter().map(|id| (id, "queued")));
    states.extend(plan.blocked.iter().map(|(id, _)| (id, "blocked")));
    states.extend(plan.cycles.iter().map(|id| (id, "cycle")));
    let leases: Vec<Entry<Lease>> = snap.list("wt/")?;
    let worktrees: Vec<Value> = leases
        .iter()
        .map(|lease| {
            let task = &lease.value.task;
            // "working" with a large age is a task nobody submitted: `git airfield start <task>` takes it over.
            let state = states.get(task).copied().unwrap_or("working");
            json!({
                "task": task,
                "state": state,
                "from": lease.value.from,
                "goal": lease.value.goal,
                "by": lease.value.by,
                "age_s": now().saturating_sub(lease.value.at),
                "worktree": wt::slot_path(repo, &config, &lease.name),
            })
        })
        .collect();

    Ok(json!({
        "target": config.target,
        "tip": repo.git(&["rev-parse", &config.target])?,
        "paused": paused,
        "draining": draining,
        "queue": rows,
        "failed": failures,
        "worktrees": worktrees,
        "recent": events(repo, Some(5))?,
        "next": next,
    }))
}

/// Drain events, newest first; `count` limits how many.
pub fn events(repo: &Repo, count: Option<usize>) -> Result<Vec<Value>> {
    let limit = count.map(|count| format!("-{count}"));
    let name = format!("{NS}log");
    let mut args = vec!["log", "--format=%s"];
    args.extend(limit.as_deref());
    args.push(&name);
    let log = repo.try_git(&args)?;
    if !log.ok() {
        return Ok(vec![]);
    }
    log.stdout.lines().map(|line| Ok(serde_json::from_str(line)?)).collect()
}

/// Takes a failed item so that two agents do not fix the same failure. Replies with its card.
/// Without an id: the oldest failure nobody holds.
pub fn claim(repo: &Repo, id: Option<&str>) -> Result<Value> {
    let config = config::load(repo)?;
    mirror(repo, &config)?;
    let snap = Snapshot::load(repo)?;
    let mut free = vec![];
    for failed in snap.list::<Failed>("failed/")? {
        if snap.claimed_by(&failed.name)?.is_none() {
            free.push(failed);
        }
    }
    let oldest = free.iter().min_by_key(|failed| failed.value.failed_at);
    let id = match id {
        Some(id) => id,
        None => oldest.map(|failed| failed.name.as_str()).context("no failure is waiting for someone")?,
    };
    let Some(remote) = repo.remote() else { return claim_seen(repo, &snap, id, &agent(repo)) };
    request(repo, &config, remote, "claim", id, None, Priority::Normal)?;
    let mut reply = status(repo, Some(id.to_string()))?;
    reply["worktree"] = json!(checkout_of(repo, Some(id))?);
    Ok(reply)
}

fn checkout_of(repo: &Repo, branch: Option<&str>) -> Result<Option<std::path::PathBuf>> {
    let checkout = git::worktrees(repo)?.into_iter().find(|wt| wt.branch.is_some() && wt.branch.as_deref() == branch);
    Ok(checkout.map(|wt| wt.path))
}

fn claim_seen(repo: &Repo, snap: &Snapshot, id: &str, me: &str) -> Result<Value> {
    let failed = snap.get::<Failed>(&format!("failed/{id}"))?.with_context(|| format!("no failed item {id}"))?;
    if let Some(owner) = snap.claimed_by(id)?.filter(|owner| owner != me) {
        bail!("{id} is claimed by {owner}: pick another failure from git airfield status");
    }
    let name = format!("claim/{id}");
    let commit = meta(repo, &Claim { by: me.to_string(), at: now() }, None)?;
    // The failure read above must still be there: a resubmit in between deletes it.
    if !git::tx(repo, &[put(&name, &commit, snap.sha(&name)), same(&format!("failed/{id}"), Some(&failed.sha))])? {
        bail!("{id} was claimed by someone else just now: pick another failure from git airfield status");
    }
    let mut reply = failed_reply(snap, &failed.value)?;
    reply["claimed_by"] = json!(me);
    reply["worktree"] = json!(checkout_of(repo, failed.value.item.branch.as_deref())?);
    Ok(reply)
}

/// Removes an item and every item stacked on it: without it they would land half a stack.
pub fn cancel(repo: &Repo, id: &str) -> Result<Value> {
    if let Some(remote) = repo.remote() {
        request(repo, &config::load(repo)?, remote, "cancel", id, None, Priority::Normal)?;
        return Ok(json!({ "cancelled": id }));
    }
    loop {
        let snap = Snapshot::load(repo)?;
        let queued: Vec<Entry<Item>> = snap.list("q/")?;
        let failed: Vec<Entry<Failed>> = snap.list("failed/")?;
        let items: Vec<&Item> = queued.iter().map(|q| &q.value).chain(failed.iter().map(|f| &f.value.item)).collect();
        let mut gone = vec![id.to_string()];
        while let Some(child) = items.iter().find(|item| !gone.contains(&item.id) && item.after.iter().any(|dep| gone.contains(dep))) {
            gone.push(child.id.clone());
        }
        let mut lines = vec![];
        for id in &gone {
            for name in [format!("q/{id}"), format!("failed/{id}"), format!("claim/{id}")] {
                if let Some(sha) = snap.sha(&name) {
                    lines.push(del(&name, sha));
                }
            }
        }
        if lines.is_empty() {
            bail!("no item {id}");
        }
        if git::tx(repo, &lines)? {
            return Ok(json!({ "cancelled": id, "stacked_on_it": gone[1..] }));
        }
    }
}

/// Queues a failed item again with the same commits: for a failure that was not its fault.
pub fn retry(repo: &Repo, id: &str) -> Result<Value> {
    let queued = json!({ "id": id, "state": "queued", "next": [format!("git airfield wait {id}")] });
    if let Some(remote) = repo.remote() {
        request(repo, &config::load(repo)?, remote, "retry", id, None, Priority::Normal)?;
        return Ok(queued);
    }
    let (failed_ref, claim_ref) = (format!("failed/{id}"), format!("claim/{id}"));
    loop {
        let snap = Snapshot::load(repo)?;
        let failed = snap.get::<Failed>(&failed_ref)?.with_context(|| format!("no failed item {id}"))?;
        let item = Item { attempt: failed.value.item.attempt + 1, ..failed.value.item };
        let commit = meta(repo, &item, Some(&item.head))?;
        let claim = match snap.sha(&claim_ref) {
            Some(sha) => del(&claim_ref, sha),
            None => same(&claim_ref, None),
        };
        let lines = [put(&format!("q/{id}"), &commit, None), del(&failed_ref, &failed.sha), claim];
        if git::tx(repo, &lines)? {
            break;
        }
    }
    ensure_drain(repo, &Snapshot::load(repo)?)?;
    Ok(queued)
}

/// Starts the configured fixer on a failed item now, whatever its attempt count.
pub fn fix(repo: &Repo, id: &str) -> Result<Value> {
    on_the_runner(repo)?;
    let config = config::load(repo)?;
    let fixer = config.fixer.as_deref().with_context(|| format!("no `fixer` in {}", config::FILE))?;
    let snap = Snapshot::load(repo)?;
    let failed = snap.get::<Failed>(&format!("failed/{id}"))?.with_context(|| format!("no failed item {id}"))?;
    if let Some(owner) = snap.claimed_by(id)? {
        bail!("{id} is claimed by {owner}: it is being fixed");
    }
    let Some(log) = start_fixer(repo, fixer, &failed, snap.sha(&format!("claim/{id}")))? else {
        bail!("{id} was claimed just now, or no worktree has its branch checked out for the fixer to run in");
    };
    Ok(json!({ "id": id, "fixer": "started", "log": log, "next": [format!("git airfield status {id}")] }))
}

/// What the queue would run for this branch: its changed files, the impact targets, the gates.
/// With `other`: also what the two branches share, so two agents can see a clash before it queues.
pub fn impact(repo: &Repo, other: Option<&str>) -> Result<Value> {
    let config = config::load(repo)?;
    let logs = repo.runway_dir().join("logs");
    let files = git::changed(repo, &["--merge-base", &config.target, "HEAD"])?;
    let mut reply = gate::preview(&config, &repo.root, &files, &logs)?;
    let Some(other) = other else { return Ok(reply) };

    let theirs = gate::preview(&config, &repo.root, &git::changed(repo, &["--merge-base", &config.target, other])?, &logs)?;
    let list = |value: &Value| -> Vec<String> { serde_json::from_value(value.clone()).unwrap_or_default() };
    let shared_files: Vec<String> = files.iter().filter(|file| list(&theirs["files"]).contains(file)).cloned().collect();
    let their_targets = list(&theirs["targets"]);
    let shared_targets: Vec<String> = list(&reply["targets"])
        .into_iter()
        .filter(|mine| their_targets.iter().any(|their| gate::touches(mine, their) || gate::touches(their, mine)))
        .collect();
    reply["overlap"] = json!({
        "with": other,
        "independent": shared_files.is_empty() && shared_targets.is_empty(),
        "files": shared_files,
        "targets": shared_targets,
    });
    Ok(reply)
}

pub fn uninstall(repo: &Repo) -> Result<Value> {
    Ok(json!({
        "removed_hooks": hook::uninstall(repo)?,
        "kept": [config::FILE, "refs/runway/*", format!("{}/", worktrees_dir(repo))],
        "next": ["git airfield init   # installs the hooks again"],
    }))
}

/// Pausing, resuming and the fixer act on the repository the queue runs in.
fn on_the_runner(repo: &Repo) -> Result<()> {
    match repo.remote() {
        Some(remote) => bail!("this clone follows {remote}: run this there"),
        None => Ok(()),
    }
}

pub fn pause(repo: &Repo, reason: Option<String>) -> Result<Value> {
    on_the_runner(repo)?;
    let reason = reason.unwrap_or_else(|| format!("paused by {}", agent(repo)));
    crate::drain::pause(repo, &reason)?;
    Ok(json!({ "paused": reason, "next": ["git airfield resume"] }))
}

pub fn resume(repo: &Repo) -> Result<Value> {
    on_the_runner(repo)?;
    repo.git(&["update-ref", "-d", &format!("{NS}paused")])?;
    ensure_drain(repo, &Snapshot::load(repo)?)?;
    Ok(json!({ "paused": null }))
}

pub fn start(repo: &Repo, task: &str, from: Option<&str>, goal: Option<&str>) -> Result<Value> {
    let config = config::load(repo)?;
    mirror(repo, &config)?;
    wt::start(repo, &config, task, &agent(repo), from, goal)
}

pub fn sync(repo: &Repo) -> Result<Value> {
    let config = config::load(repo)?;
    mirror(repo, &config)?;
    wt::sync(repo, &config.target)
}

pub fn release(repo: &Repo, task: &str, force: bool) -> Result<Value> {
    let config = config::load(repo)?;
    mirror(repo, &config)?;
    wt::release(repo, &config, task, force)
}

pub fn stats(repo: &Repo) -> Result<Value> {
    mirror(repo, &config::load(repo)?)?;
    let (mut batches, mut landed, mut failed, mut runs) = (0u64, 0u64, 0u64, 0u64);
    let (mut gate_secs, mut overhead_ms) = (0.0, 0.0);
    let mut waits: Vec<u64> = vec![];
    let mut reasons = serde_json::Map::new();
    for event in events(repo, None)? {
        if let Some(reason) = event["reason"].as_str() {
            failed += 1;
            let count = reasons.get(reason).and_then(Value::as_u64).unwrap_or(0);
            reasons.insert(reason.to_string(), json!(count + 1));
        }
        if event["size"].is_null() {
            continue;
        }
        batches += 1;
        landed += event["landed"].as_array().map_or(0, |ids| ids.len() as u64);
        runs += event["runs"].as_u64().unwrap_or(0);
        gate_secs += event["gate_s"].as_f64().unwrap_or(0.0);
        overhead_ms += event["overhead_ms"].as_f64().unwrap_or(0.0);
        waits.extend(event["waits"].as_array().into_iter().flatten().filter_map(Value::as_u64));
    }
    waits.sort();
    Ok(json!({
        "batches": batches,
        "landed": landed,
        "failed": failed,
        "failed_by_reason": reasons,
        "gate_runs": runs,
        "gate_secs": gate_secs,
        "overhead_ms_per_batch": if batches == 0 { 0.0 } else { (overhead_ms / batches as f64).round() },
        "wait_secs_p50": waits.get(waits.len() / 2),
        "wait_secs_max": waits.last(),
    }))
}

pub fn doctor(repo: &Repo) -> Result<Value> {
    let mut checks = vec![];
    let mut check = |name: &str, ok: bool, fix: String| {
        checks.push(if ok { json!({ "check": name, "ok": true }) } else { json!({ "check": name, "ok": false, "fix": fix }) });
    };

    let version = repo.git(&["version"])?;
    let mut parts = version.split(|c: char| !c.is_ascii_digit()).filter(|part| !part.is_empty());
    let major: u32 = parts.next().unwrap_or("0").parse()?;
    let minor: u32 = parts.next().unwrap_or("0").parse()?;
    check("git >= 2.38", (major, minor) >= (2, 38), format!("{version} has no `merge-tree --write-tree`: upgrade git"));

    let hooks = hook::dir(repo)?;
    for name in hook::NAMES {
        check(&format!("{name} hook"), hook::installed(&hooks, name), "git airfield init".into());
    }
    let snap = Snapshot::load(repo)?;
    let paused = snap.get::<Pause>("paused")?.map(|pause| pause.value.reason);
    check("queue is running", paused.is_none(), format!("{}; then: git airfield resume", paused.unwrap_or_default()));

    match config::load(repo) {
        Err(error) => check("config", false, format!("{error:#}")),
        Ok(config) => {
            check("config", true, String::new());
            let target = repo.try_git(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{}", config.target)])?;
            check("target branch exists", target.ok(), format!("create branch {} or set `target` in {}", config.target, config::FILE));
            if let Some(remote) = &config.push {
                let url = repo.try_git(&["remote", "get-url", remote])?;
                check("push remote exists", url.ok(), format!("git remote add {remote} <url>, or fix `push` in {}", config::FILE));
            }
        }
    }
    let ok = checks.iter().all(|check| check["ok"] == true);
    Ok(json!({ "ok": ok, "checks": checks }))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The race formal/MutantNoClaimGuard.cfg finds: the failure is gone between read and write.
    #[test]
    fn a_claim_on_a_failure_that_is_gone_meanwhile_takes_nothing() {
        let dir = std::env::temp_dir().join(format!("runway-claim-race-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        git::run(&dir, &["init", "-q"], &[], None).unwrap();
        let repo = Repo::discover(&dir).unwrap();
        let failed = Failed { item: Item { id: "x".into(), ..Default::default() }, card: Default::default(), failed_at: now() };
        let commit = meta(&repo, &failed, None).unwrap();
        repo.git(&["update-ref", "refs/runway/failed/x", &commit]).unwrap();
        let seen = Snapshot::load(&repo).unwrap();
        cancel(&repo, "x").unwrap();

        assert!(claim_seen(&repo, &seen, "x", "me").is_err());
        assert_eq!(repo.git(&["for-each-ref", "refs/runway"]).unwrap(), "");
    }
}
