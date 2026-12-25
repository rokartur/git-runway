use crate::git::Repo;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Component, Path};

pub const FILE: &str = ".runway.toml";

pub const STARTER: &str = r#"# git-airfield reads this file from the main checkout, never from a submitted branch.
target = "main"
# push = "origin"     # push every verified batch to this remote
# batch = 8           # most items verified together
# urgent_window_secs = 300  # limit how far --urgent can jump ahead
# jobs = 4            # worktrees used at once to isolate a failing item
# worktrees = ".worktrees"   # where the task worktrees are, below the main checkout
# worktree_cmd = "worktree"  # git subcommand whose `add` makes a task worktree
# impact = "cmd"      # changed files on stdin, affected targets on stdout, see README
# fixer = "cmd"       # runs in the failed item's worktree, failure card on stdin

[[gate]]
name = "test"
run = "echo 'replace me with your build and test command'"
# paths = ["src/**"]  # run only when a changed file matches
# timeout = 600       # seconds
# retries = 2         # run again after a failure that is not the change's fault:
# retry_exit = [75]   #   one of these exit codes,
# retry_output = ["connection reset"]  # or one of these texts in the output
# A gate that writes the failed targets or files to "$RUNWAY_FAILED", one per line,
# lets the queue name the culprit of a batch in one more run.
"#;

/// For a Bazel workspace: only the targets a batch can affect are built and tested.
pub const BAZEL_STARTER: &str = r#"# git-airfield reads this file from the main checkout, never from a submitted branch.
target = "main"
# push = "origin"     # push every verified batch to this remote
# batch = 8           # most items verified together
jobs = 2              # each worktree used to isolate a failing item runs its own Bazel server
# fixer = "cmd"       # runs in the failed item's worktree, failure card on stdin

# Changed files on stdin, the rules that depend on them on stdout. A changed build file,
# a deleted file, a name Bazel could misread or a failed query selects everything: the
# list may be too long, never too short.
impact = '''
all() { echo //...; exit 0; }
files=
while IFS= read -r file; do
  case "$file" in
    BUILD|*/BUILD|*.bazel|*.bzl|WORKSPACE|MODULE.bazel.lock|.bazelrc|.bazelversion|.bazelignore) all ;;
    -*|@*|*[[:space:]]*|*\"*|*\'*) all ;;
  esac
  [ -e "$file" ] || all
  files="$files '$file'"
done
[ -n "$files" ] || exit 0
bazel query --keep_going "kind(rule, rdeps(//..., set($files))) except attr(tags, '\bmanual\b', //...)" 2>/dev/null
code=$?
[ "$code" -eq 0 ] || [ "$code" -eq 3 ] || all
'''

[[gate]]
name = "bazel"
# What failed to build or test goes to $RUNWAY_FAILED: the queue then checks the item that
# affects it first. Exit 4: everything built and none of the affected rules is a test.
run = '''
{ bazel test $RUNWAY_TARGETS 2>&1; echo $? > "$RUNWAY_FAILED.code"; } | tee "$RUNWAY_FAILED.out"
sed -n -e 's|^\(//[^ ]*\) .*FAILED.*|\1|p' -e 's|^Target \(//[^ ]*\) failed to build.*|\1|p' "$RUNWAY_FAILED.out" > "$RUNWAY_FAILED"
code=$(cat "$RUNWAY_FAILED.code")
[ "$code" -eq 0 ] || [ "$code" -eq 4 ]
'''
timeout = 3600
"#;

/// The starter config for the repository at `root`.
pub fn starter(root: &std::path::Path) -> &'static str {
    let bazel = ["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"].iter().any(|file| root.join(file).exists());
    if bazel {
        BAZEL_STARTER
    } else {
        STARTER
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_target")]
    pub target: String,
    pub push: Option<String>,
    #[serde(default = "default_batch")]
    pub batch: usize,
    pub urgent_window_secs: Option<u64>,
    #[serde(default = "default_jobs")]
    pub jobs: usize,
    #[serde(default = "default_worktrees")]
    pub worktrees: String,
    #[serde(default = "default_worktree_cmd")]
    pub worktree_cmd: String,
    pub impact: Option<String>,
    pub fixer: Option<String>,
    #[serde(default)]
    pub hooks: Hooks,
    #[serde(default, rename = "gate")]
    pub gates: Vec<Gate>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct Hooks {
    pub landed: Option<String>,
    pub failed: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Gate {
    pub name: String,
    pub run: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    /// Runs again, at most this often, after a failure with one of the exit codes or texts below.
    #[serde(default)]
    pub retries: u32,
    #[serde(default)]
    pub retry_exit: Vec<i32>,
    #[serde(default)]
    pub retry_output: Vec<String>,
}

fn default_target() -> String {
    "main".into()
}

fn default_batch() -> usize {
    8
}

fn default_jobs() -> usize {
    4
}

pub fn default_worktrees() -> String {
    ".worktrees".into()
}

fn default_worktree_cmd() -> String {
    "worktree".into()
}

fn default_timeout() -> u64 {
    600
}

pub fn load(repo: &Repo) -> Result<Config> {
    let path = repo.main_root().join(FILE);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("no {}; run: git airfield init", path.display()))?;
    parse(&text).with_context(|| format!("invalid {}", path.display()))
}

pub fn parse(text: &str) -> Result<Config> {
    let config: Config = toml::from_str(text)?;
    if config.batch == 0 || config.jobs == 0 {
        bail!("batch and jobs must be at least 1");
    }
    let inside = Path::new(&config.worktrees).components().all(|part| matches!(part, Component::Normal(_)));
    if config.worktrees.is_empty() || !inside {
        bail!("worktrees {:?} must be a path below the main checkout", config.worktrees);
    }
    let word = config.worktree_cmd.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if config.worktree_cmd.is_empty() || config.worktree_cmd.starts_with('-') || !word {
        bail!("worktree_cmd {:?} must be the name of a git subcommand", config.worktree_cmd);
    }
    if config.gates.is_empty() {
        bail!("no [[gate]]: without a gate every submit would land unverified");
    }
    for (index, gate) in config.gates.iter().enumerate() {
        let plain = gate.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if gate.name.is_empty() || !plain {
            bail!("gate name {:?} must be letters, digits, '-' or '_'", gate.name);
        }
        if (gate.retries > 0) == (gate.retry_exit.is_empty() && gate.retry_output.is_empty()) {
            bail!("gate {:?}: retries needs retry_exit or retry_output, and they need retries. Retrying every failure would hide real ones", gate.name);
        }
        if config.gates[..index].iter().any(|other| other.name == gate.name) {
            bail!("gate name {:?} is used twice", gate.name);
        }
        for pattern in &gate.paths {
            globset::Glob::new(pattern).with_context(|| format!("gate {}: bad glob", gate.name))?;
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_config_is_valid() {
        let config = parse(STARTER).unwrap();
        assert_eq!((config.target.as_str(), config.batch, config.jobs), ("main", 8, 4));
        assert_eq!(config.gates[0].timeout, 600);
    }

    #[test]
    fn bazel_starter_config_is_valid() {
        let config = parse(BAZEL_STARTER).unwrap();
        assert!(config.impact.unwrap().contains("bazel query") && config.gates[0].run.contains("$RUNWAY_TARGETS"));
    }

    #[test]
    fn a_typo_is_an_error_not_a_silent_default() {
        let error = parse("bacth = 2\n[[gate]]\nname='t'\nrun='true'").unwrap_err();
        assert!(format!("{error:#}").contains("bacth"));
    }

    #[test]
    fn worktrees_stay_below_the_main_checkout_and_the_command_is_a_plain_name() {
        let gate = "\n[[gate]]\nname='t'\nrun='true'";
        let config = parse(&format!("worktrees = '.agents/worktrees'\nworktree_cmd = 'coworktree'{gate}")).unwrap();
        assert_eq!((config.worktrees.as_str(), config.worktree_cmd.as_str()), (".agents/worktrees", "coworktree"));
        for bad in ["worktrees = '../out'", "worktrees = '/tmp/out'", "worktrees = ''", "worktree_cmd = '--exec=x'", "worktree_cmd = 'a b'"] {
            assert!(parse(&format!("{bad}{gate}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_config_without_gates_is_rejected() {
        assert!(parse("target = 'main'").is_err());
    }

    #[test]
    fn gate_names_are_unique_and_file_safe() {
        assert!(parse("[[gate]]\nname='a/b'\nrun='true'").is_err());
        assert!(parse("[[gate]]\nname='a'\nrun='true'\n[[gate]]\nname='a'\nrun='true'").is_err());
    }
}
