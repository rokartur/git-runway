use crate::card::Card;
use crate::git::{self, Repo};
use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// Everything git-airfield knows lives under this ref namespace:
/// q/<id> queued, failed/<id> quarantined, claim/<id>, wt/<slot> worktree lease,
/// kept/<task> work a forced release took out, in/<id> a request from a clone,
/// drain lock, paused, green (last verified target sha), log (event chain).
pub const NS: &str = "refs/runway/";
pub const CLAIM_TTL_SECS: u64 = 30 * 60;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    #[default]
    Normal,
    High,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Item {
    pub id: String,
    pub head: String,
    pub branch: Option<String>,
    pub priority: Priority,
    pub submitted_at: u64,
    pub after: Vec<String>,
    /// The head each `after` item had at submit: this item's own commits start above it.
    pub cut: Vec<String>,
    pub by: String,
    pub attempt: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Failed {
    pub item: Item,
    pub card: Card,
    pub failed_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Claim {
    pub by: String,
    pub at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Lease {
    #[serde(default)]
    pub goal: Option<String>,
    pub task: String,
    pub by: String,
    pub at: u64,
    /// The branch this task is stacked on, and the commit its own work starts above.
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub base: String,
}

/// What a clone that follows this repository asks for: pushed to in/<id>, run by the
/// post-receive hook here.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Request {
    pub op: String,
    pub id: String,
    pub by: String,
    pub head: String,
    pub priority: Priority,
    /// Echoed in the event that says why a request was refused.
    pub nonce: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Lock {
    pub pid: u32,
    pub at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Pause {
    pub reason: String,
    pub at: u64,
}

pub struct Entry<T> {
    pub name: String,
    pub sha: String,
    pub value: T,
}

/// All runway refs read in one `git for-each-ref`, so a command decides on one consistent view.
pub struct Snapshot {
    refs: BTreeMap<String, (String, String)>,
}

impl Snapshot {
    pub fn load(repo: &Repo) -> Result<Snapshot> {
        let format = "--format=%(refname)%00%(objectname)%00%(contents:subject)";
        let out = repo.git(&["for-each-ref", format, NS])?;
        let mut refs = BTreeMap::new();
        for line in out.lines() {
            let mut field = line.splitn(3, '\0');
            let name = field.next().unwrap_or_default();
            let sha = field.next().unwrap_or_default();
            let json = field.next().unwrap_or_default();
            refs.insert(name[NS.len()..].to_string(), (sha.to_string(), json.to_string()));
        }
        Ok(Snapshot { refs })
    }

    /// Entries under `kind`, for example "q/".
    pub fn list<T: DeserializeOwned>(&self, kind: &str) -> Result<Vec<Entry<T>>> {
        let mut list = vec![];
        for (name, (sha, json)) in self.refs.range(kind.to_string()..) {
            let Some(id) = name.strip_prefix(kind) else { break };
            let value = serde_json::from_str(json).with_context(|| format!("corrupt ref {NS}{name}"))?;
            list.push(Entry { name: id.to_string(), sha: sha.clone(), value });
        }
        Ok(list)
    }

    pub fn get<T: DeserializeOwned>(&self, name: &str) -> Result<Option<Entry<T>>> {
        let Some((sha, json)) = self.refs.get(name) else { return Ok(None) };
        let value = serde_json::from_str(json).with_context(|| format!("corrupt ref {NS}{name}"))?;
        Ok(Some(Entry { name: name.to_string(), sha: sha.clone(), value }))
    }

    /// (id, sha, text) under `kind`, unparsed: for refs that someone else's push wrote.
    pub fn raw<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = (&'a str, &'a str, &'a str)> {
        self.refs.range(kind.to_string()..).map_while(move |(name, (sha, text))| Some((name.strip_prefix(kind)?, sha.as_str(), text.as_str())))
    }

    pub fn sha(&self, name: &str) -> Option<&str> {
        self.refs.get(name).map(|(sha, _)| sha.as_str())
    }

    /// The live claim on a failed item, if any.
    pub fn claimed_by(&self, id: &str) -> Result<Option<String>> {
        let claim = self.get::<Claim>(&format!("claim/{id}"))?;
        Ok(claim.filter(|c| c.value.at + CLAIM_TTL_SECS > now()).map(|c| c.value.by))
    }
}

/// Transaction line: point `name` at `new`, only if it is still at `old` (None: must not exist).
pub fn put(name: &str, new: &str, old: Option<&str>) -> String {
    match old {
        Some(old) => format!("update {NS}{name} {new} {old}"),
        None => format!("create {NS}{name} {new}"),
    }
}

/// Transaction line: change nothing, but only if `name` is still at `old` (None: must not exist).
pub fn same(name: &str, old: Option<&str>) -> String {
    format!("verify {NS}{name} {}", old.unwrap_or("0000000000000000000000000000000000000000"))
}

/// Transaction line: delete `name`, only if it is still at `old`.
pub fn del(name: &str, old: &str) -> String {
    format!("delete {NS}{name} {old}")
}

pub fn meta<T: Serialize>(repo: &Repo, value: &T, pin: Option<&str>) -> Result<String> {
    git::meta_commit(repo, &serde_json::to_string(value)?, pin)
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
